//! Prepared statements: SQL `PREPARE` / `EXECUTE` / `DEALLOCATE` and the
//! extended protocol's Parse / Bind / Close share one namespace per
//! connection, as in PostgreSQL. A fixed pool per connection.

use crate::config::Config;
use crate::mem::arena::Arena;
use crate::mem::budget::{Budget, BudgetError};
use crate::mem::buffer::FixedBuf;
use crate::sql::eval::sqlstate;
use crate::sql_err;
use crate::storage::SqlName;

use super::eval::SqlError;
use super::type_inputs::{BoundInputs, InputImage};
use core::cell::Cell;

/// PostgreSQL's unsigned 16-bit prepared-parameter boundary.
pub const MAX_PREP_PARAMS: usize = u16::MAX as usize;
const MAX_PREP_RESULTS: usize = super::exec::MAX_PROJ;

/// Who created a prepared statement: SQL `PREPARE` or the extended
/// protocol's Parse message (`pg_prepared_statements.from_sql`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PreparedOrigin {
    Sql,
    Protocol,
}

/// A statement to store in the pool.
pub(crate) struct NewPrepared<'a> {
    /// The statement's name; empty for the protocol's unnamed statement.
    pub(crate) name: &'a str,
    pub(crate) origin: PreparedOrigin,
    /// The query string the statement was prepared from, which
    /// `pg_prepared_statements.statement` lists: the whole client string of
    /// a SQL `PREPARE`, the Parse message's text for the protocol.
    pub(crate) source: &'a str,
    /// The statement that executions parse.
    pub(crate) text: &'a str,
    pub(crate) parameter_types: &'a [i32],
    /// `None` when the statement returns no rows: PostgreSQL's statement
    /// without a result descriptor, listed with null `result_types`.
    pub(crate) result_types: Option<&'a [i32]>,
    pub(crate) inputs: BoundInputs<'a>,
    pub(crate) kind: super::ProtocolStatement,
}

pub struct SqlPreparedPool {
    slots: Vec<Slot>,
    /// Named statements the pool admits (`max_prepared`); the remaining
    /// slots hold the unnamed statement and statements portals still run.
    named_capacity: usize,
    request: FixedBuf,
    request_owner: Option<RequestInputOwner>,
    /// The running simple-query request's parse notices reached its output.
    /// A rerun of its first statement keeps that output, so it must not
    /// report them again.
    request_notices: bool,
    /// Some statement's plan counts include the running attempt's.
    plan_attempt: bool,
    pub(crate) routine_inputs: super::type_input_plans::RoutineInputPlans,
    pub(crate) plan_invalidations:
        std::sync::Arc<super::plan_invalidations::LocalPlanInvalidations>,
    transient_plan: Option<u64>,
    next_plan: u64,
}

struct RequestInputOwner {
    source: super::type_inputs::Source,
    text_len: usize,
    progress: RequestInputProgress,
}

#[derive(Clone, Copy)]
pub(crate) struct RequestInputProgress {
    pub next: usize,
    pub waiting: Option<PendingTypeInput>,
    pub complete: bool,
    pub mark: super::txn::StatementMark,
    pub deadline: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct PendingTypeInput {
    pub start: usize,
    pub end: usize,
    pub kind: super::type_inputs::InputKind,
    pub target: i32,
}

struct Slot {
    /// The statement holds its name in the namespace.
    active: bool,
    /// A bound portal still runs the statement; its bytes stay until the
    /// portal goes, even after the name is closed.
    retained: bool,
    name: SqlName,
    origin: PreparedOrigin,
    kind: super::ProtocolStatement,
    image: InputImage,
    /// Source text when it differs from the statement, statement text unless
    /// the source holds it, parameter type OIDs, result type OIDs, then bound
    /// type inputs. All share the slot's configured `prepared_bytes`
    /// reservation.
    data: FixedBuf,
    source_len: usize,
    /// Where the statement text starts: inside the source when the source
    /// holds it, else just after the source.
    text_start: usize,
    text_len: usize,
    /// Where the parameter type OIDs start, after the stored texts.
    parameters_start: usize,
    n_params: usize,
    n_results: Option<usize>,
    input_bytes: usize,
    prepared_at: i64,
    generic_plans: i64,
    custom_plans: i64,
    /// The plans of those the running statement attempt counted.
    attempt_generic_plans: i64,
    attempt_custom_plans: i64,
    plan: u64,
    /// A Bind without parameters planned the statement's routine inputs.
    planner_ready: bool,
}

impl Slot {
    fn text_start(&self) -> usize {
        self.text_start
    }

    fn parameters_start(&self) -> usize {
        self.parameters_start
    }

    fn results_start(&self) -> usize {
        self.parameters_start() + self.n_params * 4
    }

    fn inputs_start(&self) -> usize {
        self.results_start() + self.n_results.unwrap_or(0) * 4
    }

    fn text(&self) -> &str {
        core::str::from_utf8(
            &self.data.readable()[self.text_start()..self.text_start() + self.text_len],
        )
        .expect("prepared text was stored from valid UTF-8")
    }

    fn source(&self) -> &str {
        if self.source_len == 0 {
            return self.text();
        }
        core::str::from_utf8(&self.data.readable()[..self.source_len])
            .expect("prepared source was stored from valid UTF-8")
    }

    fn owner(&self) -> super::type_input_plans::Owner {
        match self.origin {
            PreparedOrigin::Sql => super::type_input_plans::Owner::SqlPrepared(self.plan),
            PreparedOrigin::Protocol => super::type_input_plans::Owner::ProtocolPrepared(self.plan),
        }
    }

    fn view(&self) -> PreparedStatement<'_> {
        let parameters = self.parameters_start();
        let results = self.results_start();
        let inputs = self.inputs_start();
        let bytes = self.data.readable();
        PreparedStatement {
            name: self.name.as_str(),
            origin: self.origin,
            kind: self.kind,
            source: self.source(),
            text: self.text(),
            parameter_types: PreparedTypeOids {
                bytes: &bytes[parameters..results],
            },
            result_types: self.n_results.map(|_| PreparedTypeOids {
                bytes: &bytes[results..inputs],
            }),
            inputs: match self.image {
                InputImage::Admitted => {
                    BoundInputs::Admitted(&bytes[inputs..inputs + self.input_bytes])
                }
                InputImage::Prepared => {
                    BoundInputs::Prepared(&bytes[inputs..inputs + self.input_bytes])
                }
            },
            prepared_at: self.prepared_at,
            generic_plans: self.generic_plans,
            custom_plans: self.custom_plans,
            owner: self.owner(),
            planner_ready: self.planner_ready,
        }
    }
}

thread_local! {
    static ACTIVE_PREPARED: Cell<*const SqlPreparedPool> = const { Cell::new(core::ptr::null()) };
}

pub(crate) struct ActivePreparedGuard(*const SqlPreparedPool);

impl Drop for ActivePreparedGuard {
    fn drop(&mut self) {
        ACTIVE_PREPARED.with(|active| active.set(self.0));
    }
}

pub(crate) fn enter_active(pool: *const SqlPreparedPool) -> ActivePreparedGuard {
    let prior = ACTIVE_PREPARED.with(|active| active.replace(pool));
    ActivePreparedGuard(prior)
}

pub(crate) fn with_active<R>(f: impl FnOnce(Option<&SqlPreparedPool>) -> R) -> R {
    ACTIVE_PREPARED.with(|active| {
        let pool = active.get();
        // SAFETY: statement execution owns the pool until the guard restores
        // the prior pointer, and catalog inspection only takes shared access.
        f((!pool.is_null()).then(|| unsafe { &*pool }))
    })
}

/// One stored statement, borrowed from the pool.
#[derive(Clone, Copy)]
pub(crate) struct PreparedStatement<'a> {
    pub(crate) name: &'a str,
    pub(crate) origin: PreparedOrigin,
    pub(crate) kind: super::ProtocolStatement,
    pub(crate) source: &'a str,
    pub(crate) text: &'a str,
    pub(crate) parameter_types: PreparedTypeOids<'a>,
    pub(crate) result_types: Option<PreparedTypeOids<'a>>,
    pub(crate) inputs: BoundInputs<'a>,
    pub(crate) prepared_at: i64,
    pub(crate) generic_plans: i64,
    pub(crate) custom_plans: i64,
    pub(crate) owner: super::type_input_plans::Owner,
    pub(crate) planner_ready: bool,
}

impl PreparedStatement<'_> {
    /// The big-endian parameter type OIDs, as the protocol stores them.
    pub(crate) fn parameter_oid_bytes(&self) -> &[u8] {
        self.parameter_types.bytes
    }

    pub(crate) fn parameter_count(&self) -> usize {
        self.parameter_types.len()
    }
}

/// Type OIDs stored big-endian in a prepared statement's slot. Parameters
/// keep their exact type, including domains, enums and composites, as
/// PostgreSQL records them.
#[derive(Clone, Copy)]
pub(crate) struct PreparedTypeOids<'a> {
    bytes: &'a [u8],
}

impl PreparedTypeOids<'_> {
    pub(crate) fn len(self) -> usize {
        self.bytes.len() / 4
    }

    pub(crate) fn iter(self) -> impl Iterator<Item = i32> {
        self.bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| i32::from_be_bytes(*bytes))
    }

    /// Copies the OIDs into the statement arena, ending the pool borrow.
    pub(crate) fn copy_into(self, arena: &Arena) -> Result<&[i32], SqlError> {
        let mut oids = self.iter();
        let copied = arena
            .alloc_slice_with(self.len(), |_| oids.next().expect("counted prepared OIDs"))
            .map_err(|_| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "prepared parameter types exceed the statement arena"
                )
            })?;
        Ok(copied)
    }
}

/// PostgreSQL's error for a prepared statement name that is not defined.
pub(crate) fn missing(name: &str) -> SqlError {
    if name.is_empty() {
        sql_err!(
            sqlstate::INVALID_SQL_STATEMENT_NAME,
            "unnamed prepared statement does not exist"
        )
    } else {
        sql_err!(
            sqlstate::INVALID_SQL_STATEMENT_NAME,
            "prepared statement \"{}\" does not exist",
            name
        )
    }
}

impl SqlPreparedPool {
    /// Slots: `max_prepared` named statements, the unnamed statement, and
    /// one closed statement per portal that may still run it.
    const fn slot_count(config: &Config) -> usize {
        config
            .max_prepared
            .saturating_add(config.max_portals)
            .saturating_add(1)
    }

    pub const fn budget_bytes(config: &Config) -> usize {
        Self::slot_count(config)
            .saturating_add(1)
            .saturating_mul(config.prepared_bytes)
            .saturating_add(super::type_input_plans::RoutineInputPlans::budget_bytes(
                config,
            ))
            .saturating_add(
                super::plan_invalidations::LocalPlanInvalidations::budget_bytes(
                    config.routine_input_slots,
                ),
            )
    }

    pub fn new(config: &Config, budget: &mut Budget) -> Result<Self, BudgetError> {
        let count = Self::slot_count(config);
        let mut slots = Vec::with_capacity(count);
        for _ in 0..count {
            slots.push(Slot {
                active: false,
                retained: false,
                name: SqlName::EMPTY,
                origin: PreparedOrigin::Sql,
                kind: super::ProtocolStatement::Utility,
                image: InputImage::Prepared,
                data: FixedBuf::new(budget, "prepared_data", config.prepared_bytes)?,
                source_len: 0,
                text_start: 0,
                text_len: 0,
                parameters_start: 0,
                n_params: 0,
                n_results: None,
                input_bytes: 0,
                prepared_at: 0,
                generic_plans: 0,
                custom_plans: 0,
                attempt_generic_plans: 0,
                attempt_custom_plans: 0,
                plan: 0,
                planner_ready: false,
            });
        }
        let request = FixedBuf::new(budget, "sql_request_type_inputs", config.prepared_bytes)?;
        let routine_inputs = super::type_input_plans::RoutineInputPlans::new(config, budget)?;
        Ok(Self {
            slots,
            named_capacity: config.max_prepared,
            request,
            request_owner: None,
            request_notices: false,
            plan_attempt: false,
            routine_inputs,
            plan_invalidations: super::plan_invalidations::LocalPlanInvalidations::new(
                config.routine_input_slots,
                budget,
            )?,
            transient_plan: None,
            next_plan: 1,
        })
    }

    /// Stores a statement under its name, failing on a name already in use
    /// by either SQL or the protocol. An unnamed statement replaces the
    /// previous one, which is gone even when this one fails. Returns the
    /// statement's slot.
    pub(crate) fn store(&mut self, new: NewPrepared<'_>) -> Result<usize, SqlError> {
        if !new.name.is_empty() && self.find(new.name).is_some() {
            return Err(sql_err!(
                sqlstate::DUPLICATE_PREPARED_STATEMENT,
                "prepared statement \"{}\" already exists",
                new.name
            ));
        }
        if new.parameter_types.len() > MAX_PREP_PARAMS {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "too many declared parameters (max {})",
                MAX_PREP_PARAMS
            ));
        }
        if new
            .result_types
            .is_some_and(|types| types.len() > MAX_PREP_RESULTS)
        {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "too many prepared-statement result columns"
            ));
        }
        let name = SqlName::parse(new.name)?;
        if !new.name.is_empty()
            && self
                .slots
                .iter()
                .filter(|slot| slot.active && !slot.name.as_str().is_empty())
                .count()
                >= self.named_capacity
        {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "too many prepared statements (max_prepared)"
            ));
        }
        let source = if new.source == new.text {
            ""
        } else {
            new.source
        };
        let (image, inputs) = match new.inputs {
            BoundInputs::Admitted(bytes) => (InputImage::Admitted, bytes),
            BoundInputs::Prepared(bytes) => (InputImage::Prepared, bytes),
        };
        let results = new.result_types.unwrap_or(&[]);
        // Parse replaces the unnamed statement before preparing its new one,
        // so the slots always hold it: `max_prepared` named statements, the
        // unnamed one and one closed statement per portal.
        if new.name.is_empty()
            && let Some(prior) = self.find("")
        {
            self.close_slot(prior);
        }
        let Some(index) = self
            .slots
            .iter()
            .position(|slot| !slot.active && !slot.retained)
        else {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "too many prepared statements (max_prepared)"
            ));
        };
        // PostgreSQL keeps the whole query string a SQL PREPARE came from;
        // the statement's own text is a slice of it, stored once.
        let text_in_source = (!source.is_empty())
            .then(|| {
                let start = (new.text.as_ptr() as usize).checked_sub(source.as_ptr() as usize)?;
                (start + new.text.len() <= source.len()).then_some(start)
            })
            .flatten();
        let stored_text = if text_in_source.is_some() {
            ""
        } else {
            new.text
        };
        if source
            .len()
            .saturating_add(stored_text.len())
            .saturating_add(new.parameter_types.len().saturating_mul(4))
            .saturating_add(results.len().saturating_mul(4))
            .saturating_add(inputs.len())
            > self.slots[index].data.capacity()
        {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "prepared statement text and type metadata exceed prepared_bytes"
            ));
        }
        let plan = self.reserve_plan_ids(1)?;
        let slot = &mut self.slots[index];
        slot.data.clear();
        assert!(
            slot.data.append(source.as_bytes()),
            "capacity checked above"
        );
        assert!(
            slot.data.append(stored_text.as_bytes()),
            "capacity checked above"
        );
        for type_oid in new.parameter_types.iter().chain(results) {
            assert!(
                slot.data.append(&type_oid.to_be_bytes()),
                "capacity checked above"
            );
        }
        assert!(slot.data.append(inputs), "capacity checked above");
        slot.active = true;
        slot.retained = false;
        slot.name = name;
        slot.origin = new.origin;
        slot.kind = new.kind;
        slot.image = image;
        slot.source_len = source.len();
        slot.text_start = text_in_source.unwrap_or(source.len());
        slot.text_len = new.text.len();
        slot.parameters_start = source.len() + stored_text.len();
        slot.n_params = new.parameter_types.len();
        slot.n_results = new.result_types.map(<[i32]>::len);
        slot.input_bytes = inputs.len();
        slot.prepared_at = crate::sql::datetime::now_micros();
        slot.generic_plans = 0;
        slot.custom_plans = 0;
        slot.attempt_generic_plans = 0;
        slot.attempt_custom_plans = 0;
        slot.plan = plan;
        slot.planner_ready = false;
        Ok(index)
    }

    /// The slot of the statement named `name` (the unnamed one for "").
    pub(crate) fn find(&self, name: &str) -> Option<usize> {
        self.slots
            .iter()
            .position(|slot| slot.active && slot.name.as_str() == name)
    }

    /// The statement in `slot`, live or still run by a portal.
    pub(crate) fn statement(&self, slot: usize) -> PreparedStatement<'_> {
        let stored = &self.slots[slot];
        assert!(
            stored.active || stored.retained,
            "a prepared statement slot is read only while named or bound"
        );
        stored.view()
    }

    /// The statement named `name`.
    pub(crate) fn named(&self, name: &str) -> Option<PreparedStatement<'_>> {
        self.find(name).map(|slot| self.slots[slot].view())
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.named(name).map(|statement| statement.text)
    }

    /// Every `$n` parameter type a prepared statement recorded when it was
    /// prepared, or None if the statement does not exist.
    pub(crate) fn parameter_types(&self, name: &str) -> Option<PreparedTypeOids<'_>> {
        self.named(name).map(|statement| statement.parameter_types)
    }

    pub(crate) fn type_inputs(&self, name: &str) -> Option<BoundInputs<'_>> {
        self.named(name).map(|statement| statement.inputs)
    }

    pub(crate) fn plan_owner(&self, name: &str) -> Option<super::type_input_plans::Owner> {
        self.named(name).map(|statement| statement.owner)
    }

    /// Records that a Bind without parameters planned the statement.
    pub(crate) fn set_planner_ready(&mut self, slot: usize) {
        self.slots[slot].planner_ready = true;
    }

    /// Marks the slots bound portals still run, so a new statement never
    /// reuses their bytes. The connection calls this before any statement
    /// can store or close prepared statements.
    pub(crate) fn set_portal_references(&mut self, referenced: impl Fn(usize) -> bool) {
        for (index, slot) in self.slots.iter_mut().enumerate() {
            slot.retained = referenced(index);
        }
    }

    /// Retires the routine input plans of prepared statements and portals
    /// nothing runs any more: a statement's plans stay while it is named or
    /// a portal runs it, and a portal's while `portal_owned` says so.
    pub(crate) fn retire_unreferenced_plans(
        &mut self,
        portal_owned: impl Fn(super::type_input_plans::Owner) -> bool,
    ) {
        let slots = &self.slots;
        self.routine_inputs
            .retire_unreferenced_statement_owners(|owner| {
                slots
                    .iter()
                    .any(|slot| (slot.active || slot.retained) && slot.owner() == owner)
                    || portal_owned(owner)
            });
    }

    /// Ends a statement's name. Its routine input plans go with it unless a
    /// portal still runs it; the connection retires those once the portal
    /// goes.
    fn close_slot(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        slot.active = false;
        if !slot.retained {
            let owner = slot.owner();
            self.routine_inputs.retire(owner);
        }
    }

    /// Returns whether the statement existed.
    pub fn remove(&mut self, name: &str) -> bool {
        match self.find(name) {
            Some(index) => {
                self.close_slot(index);
                true
            }
            None => false,
        }
    }

    /// Closes every statement, named and unnamed (`DEALLOCATE ALL`).
    pub fn clear(&mut self) {
        for index in 0..self.slots.len() {
            if self.slots[index].active {
                self.close_slot(index);
            }
        }
    }

    /// Forgets every statement, including those portals ran, for a new
    /// session.
    pub(crate) fn reset(&mut self) {
        for slot in &mut self.slots {
            slot.active = false;
            slot.retained = false;
        }
    }

    /// Gives every live statement a new plan identity (`DISCARD PLANS`):
    /// plans cached under the old ones are no longer found and are retired
    /// once nothing runs them.
    pub(crate) fn renumber_plans(&mut self) -> Result<(), SqlError> {
        let first = self.reserve_plan_ids(self.slots.len())?;
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if slot.active {
                slot.plan = first + index as u64;
                slot.planner_ready = false;
            }
        }
        Ok(())
    }

    pub(crate) fn request_type_inputs(
        &self,
        source: super::type_inputs::Source,
        text: &str,
    ) -> Result<Option<(&[u8], RequestInputProgress)>, SqlError> {
        let Some(owner) = &self.request_owner else {
            return Ok(None);
        };
        if owner.source != source {
            return Ok(None);
        }
        if self.request.readable().get(..owner.text_len) != Some(text.as_bytes()) {
            return Err(sql_err!(
                sqlstate::SERIALIZATION_FAILURE,
                "active type-input source was replaced"
            ));
        }
        Ok(Some((
            &self.request.readable()[owner.text_len..],
            owner.progress,
        )))
    }

    pub(crate) fn request_input_progress(&self) -> Option<RequestInputProgress> {
        self.request_owner.as_ref().map(|owner| owner.progress)
    }

    pub(crate) fn request_input_waiting(&self) -> bool {
        self.request_owner
            .as_ref()
            .is_some_and(|owner| owner.progress.waiting.is_some())
    }

    pub(crate) fn save_request_input_progress(
        &mut self,
        source: super::type_inputs::Source,
        text: &str,
        bindings: &[super::type_inputs::Binding<'_>],
        progress: RequestInputProgress,
    ) -> Result<(), SqlError> {
        let bytes = super::type_inputs::encoded_len(bindings)?;
        if text
            .len()
            .checked_add(bytes)
            .is_none_or(|bytes| bytes > self.request.capacity())
        {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "active SQL source and bound inputs exceed prepared_bytes"
            ));
        }
        self.request.clear();
        assert!(
            self.request.append(text.as_bytes()),
            "capacity checked above"
        );
        super::type_inputs::encode(bindings, &mut self.request)?;
        self.request_owner = Some(RequestInputOwner {
            source,
            text_len: text.len(),
            progress,
        });
        Ok(())
    }

    /// Records that the running request reported its parse notices, and
    /// whether an earlier attempt already had.
    pub(crate) fn note_request_notices(&mut self) -> bool {
        core::mem::replace(&mut self.request_notices, true)
    }

    /// Ends the running request's notice record without its other state.
    pub(crate) fn end_request_notices(&mut self) {
        self.request_notices = false;
    }

    pub(crate) fn clear_request_type_inputs(&mut self) {
        self.keep_plan_attempt();
        self.request_notices = false;
        self.request_owner = None;
        self.request.clear();
        if let Some(generation) = self.transient_plan.take() {
            self.routine_inputs.retire_transient(generation);
        }
    }

    pub(crate) fn reserve_plan_ids(&mut self, count: usize) -> Result<u64, SqlError> {
        let id = self.next_plan;
        let count = u64::try_from(count).map_err(|_| {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "SQL plan identities exhausted"
            )
        })?;
        self.next_plan = id.checked_add(count).ok_or_else(|| {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "SQL plan identities exhausted"
            )
        })?;
        Ok(id)
    }

    pub(crate) fn transient_owner(
        &mut self,
        statement: usize,
    ) -> Result<super::type_input_plans::Owner, SqlError> {
        let generation = self.execution_epoch()?;
        Ok(super::type_input_plans::Owner::Transient {
            generation,
            statement,
        })
    }

    pub(crate) fn execution_epoch(&mut self) -> Result<u64, SqlError> {
        let generation = match self.transient_plan {
            Some(generation) => generation,
            None => {
                let generation = self.reserve_plan_ids(1)?;
                self.transient_plan = Some(generation);
                generation
            }
        };
        Ok(generation)
    }

    pub(crate) fn dynamic_owner(
        &mut self,
        kind: super::type_input_plans::DynamicCommandKind,
        source: &str,
        parameter_types: &[i32],
        arguments: &[super::types::Datum<'_>],
        arena: &Arena,
    ) -> Result<super::type_input_plans::Owner, SqlError> {
        use super::types::Datum;
        let epoch = self.execution_epoch()?;
        let length = parameter_types
            .len()
            .checked_mul(4)
            .ok_or_else(super::eval::arena_full)?;
        let types = arena
            .alloc_slice_with(length, |_| 0u8)
            .map_err(|_| super::eval::arena_full())?;
        for (out, oid) in types.as_chunks_mut::<4>().0.iter_mut().zip(parameter_types) {
            out.copy_from_slice(&oid.to_le_bytes());
        }
        let key = arena
            .alloc_slice_with(
                arguments
                    .len()
                    .checked_add(3)
                    .ok_or_else(super::eval::arena_full)?,
                |_| Datum::Null,
            )
            .map_err(|_| super::eval::arena_full())?;
        key[0] = Datum::Text(source);
        key[1] = Datum::Int4(match kind {
            super::type_input_plans::DynamicCommandKind::Statement => 0,
            super::type_input_plans::DynamicCommandKind::Cursor => 1,
        });
        key[2] = Datum::Bytea(types);
        key[3..].copy_from_slice(arguments);
        let values = super::sequence::statement_effect(
            super::sequence::StatementEffectKind::PlanAllocation,
            key,
            super::sequence::StatementEffectRetry::Restart,
            arena,
            || {
                let result = (|| {
                    let generation = self.reserve_plan_ids(1)?;
                    let bytes = arena
                        .alloc_slice_copy(&generation.to_le_bytes())
                        .map_err(|_| super::eval::arena_full())?;
                    arena
                        .alloc_slice_copy(&[Datum::Bytea(bytes)])
                        .map(|values| &*values)
                        .map_err(|_| super::eval::arena_full())
                })();
                super::sequence::StatementEffectAttempt {
                    result,
                    rewound_state: false,
                }
            },
        )?;
        let [Datum::Bytea(bytes)] = values else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "dynamic SQL plan identity has an invalid shape"
            ));
        };
        let generation = u64::from_le_bytes((*bytes).try_into().map_err(|_| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "dynamic SQL plan identity has an invalid length"
            )
        })?);
        Ok(super::type_input_plans::Owner::Dynamic { epoch, generation })
    }

    /// The named statements `pg_prepared_statements` lists.
    pub(crate) fn len(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| slot.active && !slot.name.as_str().is_empty())
            .count()
    }

    pub(crate) fn visit(&self, mut visitor: impl FnMut(PreparedStatement<'_>)) {
        for slot in &self.slots {
            if slot.active && !slot.name.as_str().is_empty() {
                visitor(slot.view());
            }
        }
    }

    /// PostgreSQL's `choose_custom_plan` for one execution of `name`, which
    /// `GetCachedPlan` counts: a statement without parameters runs its
    /// generic plan; `plan_cache_mode` forces one kind; otherwise the first
    /// five executions get custom plans, then the generic plan.
    /// PostgreSQL then keeps the generic plan only while its estimated cost
    /// is below the custom plans' average; pos3ql does not compare the two.
    ///
    /// The running statement attempt owns the count: an attempt a wait ends
    /// takes it back when the statement runs again (see
    /// [`Self::restart_plan_attempt`]), so each execution counts once and
    /// the choices after it are not skewed.
    pub(crate) fn choose_plan(
        &mut self,
        name: &str,
        mode: crate::sql::guc::PlanCacheMode,
    ) -> PlanChoice {
        let index = self
            .find(name)
            .expect("prepared statement was resolved before execution");
        let choice = self.choose_plan_at(index, mode);
        let slot = &mut self.slots[index];
        match choice {
            PlanChoice::Custom => slot.attempt_custom_plans += 1,
            PlanChoice::Generic => slot.attempt_generic_plans += 1,
        }
        self.plan_attempt = true;
        choice
    }

    /// Takes back the plans an attempt of the statement about to run counted
    /// before it waited: the statement runs again from its start and chooses
    /// them again.
    pub(crate) fn restart_plan_attempt(&mut self) {
        if !core::mem::take(&mut self.plan_attempt) {
            return;
        }
        for slot in &mut self.slots {
            slot.generic_plans -= core::mem::take(&mut slot.attempt_generic_plans);
            slot.custom_plans -= core::mem::take(&mut slot.attempt_custom_plans);
        }
    }

    /// Keeps the plans a finished statement counted.
    pub(crate) fn keep_plan_attempt(&mut self) {
        if !core::mem::take(&mut self.plan_attempt) {
            return;
        }
        for slot in &mut self.slots {
            slot.attempt_generic_plans = 0;
            slot.attempt_custom_plans = 0;
        }
    }

    /// [`Self::choose_plan`] for the statement a Bind runs, which counts
    /// once: a Bind that waits does not choose again.
    pub(crate) fn choose_plan_at(
        &mut self,
        slot: usize,
        mode: crate::sql::guc::PlanCacheMode,
    ) -> PlanChoice {
        let slot = &mut self.slots[slot];
        let custom = slot.n_params > 0
            && match mode {
                crate::sql::guc::PlanCacheMode::ForceGenericPlan => false,
                crate::sql::guc::PlanCacheMode::ForceCustomPlan => true,
                crate::sql::guc::PlanCacheMode::Auto => slot.custom_plans < 5,
            };
        if custom {
            slot.custom_plans = slot.custom_plans.saturating_add(1);
            PlanChoice::Custom
        } else {
            slot.generic_plans = slot.generic_plans.saturating_add(1);
            PlanChoice::Generic
        }
    }
}

/// The plan an execution of a prepared statement uses: one planned for its
/// parameter values, or one planned once for any values.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PlanChoice {
    Custom,
    Generic,
}

/// PostgreSQL's assignment coercion test for an `EXECUTE` argument
/// (`coerce_to_target_type` with `COERCION_ASSIGNMENT`): unknown literals and
/// equal types always pass; otherwise domains compare by base type, a `pg_cast`
/// entry must permit assignment, any type converts to a string type by I/O,
/// arrays coerce element-wise and an anonymous record becomes a composite.
fn assignment_coercible(
    storage: &crate::storage::Storage,
    txid: u32,
    source: i32,
    target: i32,
) -> bool {
    use super::types::{ColType, oid};
    if source == target || source == oid::UNKNOWN {
        return true;
    }
    let base = |type_oid| {
        storage
            .domain_base_type_for_oid(type_oid, txid)
            .and_then(ColType::try_oid)
            .unwrap_or(type_oid)
    };
    let (source, target) = (base(source), base(target));
    if source == target {
        return true;
    }
    let declared = super::catalog::builtin_cast_context(source, target).or_else(|| {
        storage
            .cast_for_oids(source, target, txid)
            .map(|(_, cast)| cast.context)
    });
    if declared.is_some_and(crate::storage::CastContext::permits_assignment) {
        return true;
    }
    let target_type = storage
        .routine_result_for_oid(target, txid)
        .map(|result| result.ctype);
    if matches!(
        target_type,
        Some(ColType::Text | ColType::Varchar | ColType::Bpchar | ColType::Name)
    ) {
        return true;
    }
    if source == oid::RECORD && matches!(target_type, Some(ColType::Composite(_))) {
        return true;
    }
    let source_type = storage
        .routine_result_for_oid(source, txid)
        .map(|result| result.ctype);
    match (source_type, target_type) {
        (Some(ColType::Array(source)), Some(ColType::Array(target))) => {
            assignment_coercible(storage, txid, source.element_oid(), target.element_oid())
        }
        _ => false,
    }
}

/// Converts one `EXECUTE` argument to the type its parameter recorded at
/// PREPARE. Unknown literals use the target's input function, so domains,
/// enums and composites receive their own checks.
#[expect(
    clippy::too_many_arguments,
    reason = "argument coercion names the prepared position, value, both types and its catalog context"
)]
pub(crate) fn coerce_argument<'a>(
    storage: &crate::storage::Storage,
    txid: u32,
    position: usize,
    value: super::types::Datum<'a>,
    source: i32,
    target: i32,
    arena: &'a Arena,
    sequences: Option<&dyn super::eval::SequenceAccess>,
) -> Result<super::types::Datum<'a>, SqlError> {
    use super::types::{Datum, oid};
    if !assignment_coercible(storage, txid, source, target) {
        let name = |type_oid| {
            super::catalog::user_type_name_fixed(storage, txid, type_oid).map(|name| {
                name.or_else(|| super::exec::builtin_type_name_fixed(type_oid))
                    .unwrap_or_else(|| crate::util::StackStr::from_str("unknown"))
            })
        };
        super::eval::stash_diagnostic(
            None,
            Some(crate::sql::eval::DiagnosticText::copy(
                "You will need to rewrite or cast the expression.",
            )),
        );
        return Err(sql_err!(
            sqlstate::DATATYPE_MISMATCH,
            "parameter ${} of type {} cannot be coerced to the expected type {}",
            position + 1,
            name(source)?.as_str(),
            name(target)?.as_str()
        ));
    }
    if value.is_null() {
        return super::exec::coerce_binary_input_null(storage, target, arena, txid, sequences);
    }
    if source == oid::UNKNOWN
        && let Datum::Text(text) = value
    {
        // `EXECUTE` converts an untyped literal as a query does: a domain's
        // base type modifier applies as an assignment, after the input.
        return super::exec::decode_text_input(
            storage,
            target,
            text.as_bytes(),
            super::eval::DomainCoercion::Assignment,
            arena,
            txid,
            sequences,
        );
    }
    if source == target {
        return Ok(value);
    }
    let declared = storage
        .routine_result_for_oid(target, txid)
        .ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "prepared parameter type {} is unavailable",
                target
            )
        })?;
    if declared.user_type.is_none() {
        return super::eval::cast(value, declared.ctype.internal_name(), arena);
    }
    super::exec::coerce_routine_argument(
        value,
        crate::storage::RoutineArgumentDef {
            name: crate::storage::SqlName::EMPTY,
            ctype: declared.ctype,
            user_type: declared.user_type,
        },
        storage,
        txid,
        arena,
        sequences,
    )
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::*;

    fn pool(max_prepared: usize, max_portals: usize) -> SqlPreparedPool {
        let mut config = Config::default_dev();
        config.max_prepared = max_prepared;
        config.max_portals = max_portals;
        let mut budget = Budget::new(SqlPreparedPool::budget_bytes(&config));
        SqlPreparedPool::new(&config, &mut budget).unwrap()
    }

    fn statement<'a>(name: &'a str, origin: PreparedOrigin, text: &'a str) -> NewPrepared<'a> {
        NewPrepared {
            name,
            origin,
            source: text,
            text,
            parameter_types: &[23],
            result_types: Some(&[23]),
            inputs: BoundInputs::Prepared(&[]),
            kind: super::super::ProtocolStatement::Query,
        }
    }

    #[test]
    fn sql_and_protocol_statements_share_one_namespace() {
        let mut pool = pool(2, 1);
        pool.store(statement("a", PreparedOrigin::Sql, "SELECT $1"))
            .unwrap();
        let duplicate = pool
            .store(statement("a", PreparedOrigin::Protocol, "SELECT 2"))
            .unwrap_err();
        assert_eq!(duplicate.sqlstate, sqlstate::DUPLICATE_PREPARED_STATEMENT);
        assert_eq!(
            duplicate.message.as_str(),
            "prepared statement \"a\" already exists"
        );
        pool.store(statement("b", PreparedOrigin::Protocol, "SELECT $1 + 1"))
            .unwrap();
        let full = pool
            .store(statement("c", PreparedOrigin::Sql, "SELECT 3"))
            .unwrap_err();
        assert_eq!(full.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
        // The unnamed statement does not count against `max_prepared`.
        pool.store(statement("", PreparedOrigin::Protocol, "SELECT 4"))
            .unwrap();
        let mut listed = Vec::new();
        pool.visit(|prepared| listed.push((prepared.name.to_string(), prepared.origin)));
        listed.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(
            listed,
            [
                ("a".to_string(), PreparedOrigin::Sql),
                ("b".to_string(), PreparedOrigin::Protocol)
            ]
        );
        assert_eq!(pool.named("b").unwrap().text, "SELECT $1 + 1");
        assert!(pool.remove("a"));
        assert!(!pool.remove("a"));
        assert_eq!(missing("a").sqlstate, sqlstate::INVALID_SQL_STATEMENT_NAME);
        assert_eq!(
            missing("").message.as_str(),
            "unnamed prepared statement does not exist"
        );
    }

    #[test]
    fn unnamed_statement_is_replaced_even_when_its_successor_fails() {
        let mut pool = pool(1, 1);
        let first = pool
            .store(statement("", PreparedOrigin::Protocol, "SELECT 1"))
            .unwrap();
        let second = pool
            .store(statement("", PreparedOrigin::Protocol, "SELECT 2"))
            .unwrap();
        assert_eq!(pool.statement(second).text, "SELECT 2");
        assert!(first == second || pool.find("") == Some(second));
        let oversized = "x".repeat(Config::default_dev().prepared_bytes + 1);
        let failed = pool
            .store(statement("", PreparedOrigin::Protocol, &oversized))
            .unwrap_err();
        assert_eq!(failed.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
        assert!(
            pool.find("").is_none(),
            "PostgreSQL drops it before parsing"
        );
    }

    #[test]
    fn a_portal_keeps_its_closed_statement_until_it_goes() {
        let mut pool = pool(1, 1);
        let slot = pool
            .store(statement("kept", PreparedOrigin::Protocol, "SELECT $1"))
            .unwrap();
        pool.set_portal_references(|index| index == slot);
        assert!(pool.remove("kept"));
        assert!(pool.find("kept").is_none());
        // The name is free again, but the running statement's bytes are not
        // reused while its portal is open.
        let other = pool
            .store(statement("kept", PreparedOrigin::Sql, "SELECT 9"))
            .unwrap();
        assert_ne!(other, slot);
        assert_eq!(pool.statement(slot).text, "SELECT $1");
        pool.set_portal_references(|_| false);
        assert!(pool.remove("kept"));
        assert_eq!(pool.len(), 0);
    }

    #[test]
    fn a_statement_inside_its_query_string_is_stored_once() {
        let mut pool = pool(1, 1);
        let capacity = pool.slots[0].data.capacity();
        // The query string fills the slot but for the type OIDs; its
        // statement, a slice of it, takes no further room.
        let mut source = "SELECT $1; ".to_string();
        source.push_str(&"-".repeat(capacity - source.len() - 8));
        let text = &source[..9];
        let stored = pool
            .store(NewPrepared {
                source: &source,
                ..statement("whole", PreparedOrigin::Sql, text)
            })
            .unwrap();
        let prepared = pool.statement(stored);
        assert_eq!(prepared.source, source);
        assert_eq!(prepared.text, "SELECT $1");
        assert_eq!(prepared.parameter_types.iter().collect::<Vec<_>>(), [23]);
        assert!(pool.remove("whole"));
        // A query string one byte longer exceeds `prepared_bytes`, loudly.
        source.push('-');
        let refused = pool
            .store(NewPrepared {
                source: &source,
                ..statement("whole", PreparedOrigin::Sql, &source[..9])
            })
            .unwrap_err();
        assert_eq!(refused.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
    }
}
