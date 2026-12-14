//! SQL bodies own their statement position, child calls and unfinished writes.

use super::call_environment::{CallEnvironment, SavedCallEnvironment};
use super::function_execution::FunctionOwner;
use super::*;
use crate::mem::lease_pool::SharedSlice;
use crate::sql::{query, sequence, type_input_plans, type_inputs};

struct StoredSource {
    path: crate::storage::PathContext,
    dependencies: SharedSlice<crate::storage::StoredQueryDependency>,
    inputs: crate::storage::StoredTypeInputs,
}

impl StoredSource {
    fn view(&self) -> crate::storage::StoredQueryDependencyView<'_> {
        crate::storage::StoredQueryDependencyView::new(&self.dependencies)
            .with_type_inputs(&self.inputs)
    }
}

struct SqlSource {
    text: SharedSlice<u8>,
    checked_inputs: SharedSlice<u8>,
    parameters: SharedSlice<RoutineArgumentDef>,
    columns: SharedSlice<RoutineArgumentDef>,
    kind: crate::storage::RoutineKind,
    return_type: RoutineArgumentDef,
    body_kind: crate::storage::RoutineBodyKind,
    name: SqlName,
    oid: i32,
    collation: crate::sql::ast::Collation,
    owner: type_input_plans::Owner,
    input_source: type_inputs::Source,
    stored: Option<StoredSource>,
    /// Whether the routine's declaration lets PostgreSQL inline a body that
    /// is a single plain `SELECT` of one expression into its caller, which
    /// then reports no context line for it.
    inlinable: bool,
    /// Whether PostgreSQL's `inline_function` gets as far as checking the
    /// body's result, which it reports `during inlining`.
    inline_attempted: bool,
    /// PostgreSQL's planner runs an IMMUTABLE function called with constant
    /// arguments instead of inlining it.
    planned_with_constants: bool,
    /// The planner tries to inline the call as the function of a FROM item
    /// (`inline_set_returning_function`): it parses the body and analyses a
    /// single statement `during inlining`, and a single `SELECT` then runs
    /// as part of the calling query.
    from_item_inlining: bool,
    /// The type a polymorphic scalar result resolves to for this call.
    polymorphic_result: Option<i32>,
    /// A volatile function's statements read the catalog as it is when they
    /// run; others read it under the calling statement's snapshot.
    catalog_reads: query::CatalogReads,
    /// The calling statement's read and commit snapshots, which a
    /// non-volatile function's statements read under, as PostgreSQL runs a
    /// read-only function under its caller's active snapshot. A volatile
    /// function's statements each take a new snapshot.
    caller_snapshot: Option<(u32, u64)>,
}

impl SqlSource {
    fn inlining(
        &self,
        program: &query::RoutineFunctionProgram<'_>,
    ) -> crate::sql::error_context::SqlFunctionInlining {
        if self.from_item_inlining
            && program.preceding.is_empty()
            && matches!(program.result, query::RoutineFunctionResult::Query(_))
        {
            return crate::sql::error_context::SqlFunctionInlining::Inlined;
        }
        choose_inlining(self.planned_with_constants, self.inlinable, program)
    }

    /// How the planner treats the call while it parses the body and
    /// prepares a single statement.
    fn preparation(&self) -> crate::sql::error_context::SqlFunctionInlining {
        if self.from_item_inlining {
            crate::sql::error_context::SqlFunctionInlining::Inlining
        } else {
            crate::sql::error_context::SqlFunctionInlining::Executed
        }
    }
}

struct ParsedSource<'a> {
    text: &'a str,
    inputs: &'a [type_inputs::Binding<'a>],
    program: query::RoutineFunctionProgram<'a>,
}

impl SqlSource {
    /// Only functions run here; their kind carries any output record.
    fn result_contract<'a>(
        &self,
        storage: &Storage,
        transaction: u32,
        arena: &'a Arena,
    ) -> Result<query::RoutineResultContract<'a>, SqlError> {
        query::RoutineResultContract::declared(
            storage,
            transaction,
            self.kind,
            &self.columns,
            false,
            arena,
        )
    }

    fn declared_result<'a>(
        &self,
        storage: &Storage,
        transaction: u32,
        arena: &'a Arena,
    ) -> Result<&'a str, SqlError> {
        self.result_contract(storage, transaction, arena)
            .map(query::RoutineResultContract::name)
    }

    fn parse<'a>(
        &self,
        storage: &Storage,
        transaction: u32,
        arena: &'a Arena,
    ) -> Result<ParsedSource<'a>, SqlError> {
        let text = arena
            .alloc_str(core::str::from_utf8(&self.text).expect("SQL sources copy UTF-8"))
            .map_err(|_| query::arena_full_pub())?;
        let bytes = arena
            .alloc_slice_copy(&self.checked_inputs)
            .map_err(|_| query::arena_full_pub())?;
        let inputs = type_inputs::decode(bytes, arena)?;
        let name = arena
            .alloc_str(self.name.as_str())
            .map_err(|_| query::arena_full_pub())?;
        // PostgreSQL parses the whole body `during startup`, then prepares
        // each statement as the call reaches it.
        let startup = crate::sql::error_context::SqlFunctionFrame {
            name,
            body: text,
            statement: core::cell::Cell::new(0),
            inlining: self.preparation(),
        };
        let program = startup.run(|| {
            query::parse_stored_routine_function_program(
                self.body_kind,
                text,
                arena,
                self.result_contract(storage, transaction, arena)?,
                name,
                &self.parameters,
                inputs,
                |parser| match &self.stored {
                    Some(stored) => query::validate_stored_type_inputs(
                        parser,
                        storage,
                        transaction,
                        stored.view(),
                    ),
                    None => type_inputs::validate_restored(parser, storage, transaction),
                },
                |statement| query::expand_outer_table_stars(statement, storage, transaction, arena),
            )
        })?;
        // A single statement is prepared before anything runs, possibly by
        // the planner's attempt to inline the call; a later final statement
        // once the statements before it ran.
        if program.preceding.is_empty() {
            if !self.from_item_inlining
                && analysed_while_inlining(
                    self.planned_with_constants,
                    self.inline_attempted,
                    self.body_kind,
                    &program,
                )
            {
                let analysing = crate::sql::error_context::SqlFunctionFrame {
                    name,
                    body: text,
                    statement: core::cell::Cell::new(1),
                    inlining: crate::sql::error_context::SqlFunctionInlining::Inlining,
                };
                analysing.run_program(&program, || {
                    super::analyse_sql_function_result(storage, transaction, program.result, arena)
                })?;
            }
            let checking = crate::sql::error_context::SqlFunctionFrame {
                name,
                body: text,
                statement: core::cell::Cell::new(1),
                inlining: if self.from_item_inlining {
                    self.preparation()
                } else {
                    result_check_inlining(
                        self.planned_with_constants,
                        self.inline_attempted,
                        &program,
                    )
                },
            };
            checking.run_program(&program, || {
                self.check_final_statement(storage, transaction, &program, arena)
            })?;
        }
        Ok(ParsedSource {
            text,
            inputs,
            program,
        })
    }

    /// The final statement's preparation: its analysis and the check of its
    /// result against the declaration (`check_sql_fn_retval`).
    fn check_final_statement(
        &self,
        storage: &Storage,
        transaction: u32,
        program: &query::RoutineFunctionProgram<'_>,
        arena: &Arena,
    ) -> Result<(), SqlError> {
        super::check_called_sql_routine_result(
            storage,
            transaction,
            program,
            self.kind,
            &self.columns,
            &self.parameters,
            self.result_contract(storage, transaction, arena)?,
            self.stored
                .as_ref()
                .map(|stored| (stored.path, stored.view())),
            arena,
        )?;
        match self.polymorphic_result {
            Some(resolved) => {
                check_polymorphic_result(storage, transaction, resolved, program, arena)
            }
            None => Ok(()),
        }
    }

    fn bind_statement<'a>(
        &self,
        statement: &'a Stmt<'a>,
        storage: &Storage,
        transaction: u32,
        arguments: &[Datum<'a>],
        arena: &'a Arena,
    ) -> Result<&'a Stmt<'a>, SqlError> {
        match &self.stored {
            Some(stored) => query::bind_routine_statement_source(
                statement,
                storage,
                transaction,
                stored.path,
                stored.view(),
                arena,
                arguments,
            ),
            None => Ok(statement),
        }
    }
}

enum SqlResult {
    Scalar {
        value: local_values::SavedValues,
        present: bool,
        checked: bool,
    },
    Rows(set_rows::SavedRows),
}

impl SqlResult {
    fn clear(&mut self) {
        match self {
            Self::Scalar {
                value,
                present,
                checked,
            } => {
                value.clear();
                *present = false;
                *checked = false;
            }
            Self::Rows(rows) => rows.clear(),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "return conversion uses its explicit row, selected contract and evaluation context"
    )]
    fn capture(
        &mut self,
        source: &SqlSource,
        shape: query::RoutineResultShape<'_>,
        values: &[Datum<'_>],
        storage: &Storage,
        txid: u32,
        sequences: &dyn crate::sql::eval::SequenceAccess,
        write: bool,
        arena: &Arena,
    ) -> Result<(), SqlError> {
        match self {
            Self::Scalar {
                value,
                present,
                checked,
            } => {
                if !*present {
                    let captured = shape.capture(
                        values,
                        || source.declared_result(storage, txid, arena),
                        arena,
                    )?;
                    let captured = if write {
                        coerce_sql_result(captured, source, storage, txid, arena, Some(sequences))?
                    } else {
                        captured
                    };
                    value.replace(&[captured])?;
                    *present = true;
                    *checked = write;
                }
                Ok(())
            }
            Self::Rows(rows) => {
                let set_function =
                    matches!(source.kind, crate::storage::RoutineKind::SetFunction { .. });
                // A set of composite values takes each row's columns as the
                // fields unless the row is one value of that composite type.
                if set_function
                    && let ColType::Composite(Some(creation)) = source.return_type.ctype
                    && !matches!(values, [Datum::Composite { slot, .. } | Datum::CompositeText { slot, .. }] if *slot == creation)
                    && !matches!(values, [Datum::Null])
                {
                    let width = storage
                        .require_row_type_definition(creation, txid)?
                        .active_field_count();
                    if values.len() != width {
                        return Err(query::routine_result_width_mismatch(
                            source.declared_result(storage, txid, arena)?,
                            false,
                            values.len(),
                            width,
                        ));
                    }
                    let fields = arena
                        .alloc_slice_with(values.len(), |index| crate::sql::types::RecordField {
                            name: "",
                            type_oid: values[index].type_oid(),
                            type_mod: -1,
                            value: values[index],
                        })
                        .map_err(|_| query::arena_full_pub())?;
                    for field in fields.iter_mut() {
                        field.value = detach_routine_datum(field.value, arena)?;
                    }
                    let converted = arena
                        .alloc_slice_with(1, |_| Datum::Null)
                        .map_err(|_| query::arena_full_pub())?;
                    converted[0] = coerce_routine_argument(
                        Datum::Record(fields),
                        source.return_type,
                        storage,
                        txid,
                        arena,
                        Some(sequences),
                    )?;
                    return rows.append(converted);
                }
                let width = if set_function {
                    1
                } else {
                    source.columns.len()
                };
                if values.len() != width {
                    return Err(query::routine_result_width_mismatch(
                        source.declared_result(storage, txid, arena)?,
                        !matches!(
                            source.kind.function_result(),
                            Some(ColType::Record | ColType::Composite(_))
                        ),
                        values.len(),
                        width,
                    ));
                }
                let converted = arena
                    .alloc_slice_with(width, |_| Datum::Null)
                    .map_err(|_| query::arena_full_pub())?;
                for (index, value) in values.iter().copied().enumerate() {
                    let target =
                        if matches!(source.kind, crate::storage::RoutineKind::SetFunction { .. }) {
                            source.return_type
                        } else {
                            source.columns[index]
                        };
                    converted[index] = coerce_routine_argument(
                        detach_routine_datum(value, arena)?,
                        target,
                        storage,
                        txid,
                        arena,
                        Some(sequences),
                    )?;
                }
                rows.append(converted)
            }
        }
    }
}

/// Whether PostgreSQL's planner may inline a call of `routine`, by its
/// declaration alone.
fn inlinable_declaration(routine: &crate::storage::RoutineDef) -> bool {
    inline_attempted(routine) && !routine.attributes.strict
}

/// Whether `inline_function` passes its declaration showstoppers and goes on
/// to parse the body and check its result; strictness is weighed later.
fn inline_attempted(routine: &crate::storage::RoutineDef) -> bool {
    !routine.attributes.security_definer
        && routine.config_count == 0
        && !routine.kind.is_set_returning()
        && routine.kind.function_result() != Some(ColType::Record)
}

/// How PostgreSQL's planner treats a call of a SQL-language function, which
/// decides its error context: an IMMUTABLE function called with constant
/// arguments runs at plan time, a body of one plain expression is inlined,
/// and any other body runs as its own statements. A folded body's errors are
/// raised in planning, so a call that runs is never `during inlining`.
pub(crate) fn sql_function_inlining(
    routine: &crate::storage::RoutineDef,
    program: &query::RoutineFunctionProgram<'_>,
    constant_arguments: bool,
) -> crate::sql::error_context::SqlFunctionInlining {
    choose_inlining(
        planned_with_constants(routine, constant_arguments),
        inlinable_declaration(routine),
        program,
    )
}

fn planned_with_constants(routine: &crate::storage::RoutineDef, constant_arguments: bool) -> bool {
    constant_arguments
        && routine.attributes.volatility == crate::storage::RoutineVolatility::Immutable
}

fn choose_inlining(
    planned_with_constants: bool,
    inlinable: bool,
    program: &query::RoutineFunctionProgram<'_>,
) -> crate::sql::error_context::SqlFunctionInlining {
    use crate::sql::error_context::SqlFunctionInlining;
    // A body that fails while folded with constants fails in planning; one
    // that runs here was inlined and its errors carry no frame.
    if planned_with_constants || !inlinable || !inlined_by_postgresql(program) {
        SqlFunctionInlining::Executed
    } else {
        SqlFunctionInlining::Inlined
    }
}

/// Whether PostgreSQL's `inline_function` would replace a call of this body
/// by its expression: one `SELECT` of one expression with no other clause,
/// subquery or set-returning call.
fn inlined_by_postgresql(program: &query::RoutineFunctionProgram<'_>) -> bool {
    let query::RoutineFunctionResult::Query(query::RoutineQuery::Select(select)) = program.result
    else {
        return false;
    };
    let [crate::sql::ast::SelectItem::Expr { expression, .. }] = select.items else {
        return false;
    };
    program.preceding.is_empty()
        && !select.distinct
        && select.distinct_on.is_empty()
        && select.from.is_none()
        && select.where_clause.is_none()
        && select.group_by.is_empty()
        && select.grouping_sets.is_empty()
        && select.having.is_none()
        && select.order_by.is_empty()
        && select.limit.is_none()
        && select.offset.is_none()
        && select.with.is_empty()
        && select.set_body.is_none()
        && select.locking.is_empty()
        && !expression.contains_subquery()
}

pub(crate) struct SuspendedSqlFunction {
    state: MutableSlice<SqlExecution>,
}

struct SqlExecution {
    source: SqlSource,
    arguments: local_values::SavedValues,
    result: SqlResult,
    types: Option<crate::storage::StatementFileLease>,
    environment: SavedCallEnvironment,
    owner: FunctionOwner,
    boundary: super::super::txn::StatementMark,
    policy: query::RoutineExecution,
    step: usize,
    finished_body: bool,
    pending_query: Option<query::RoutineInvocationState>,
    /// The rows a retained call's waiting write changed: its next run
    /// continues at the unfinished row.
    pending_progress: Option<super::RowProgress>,
    pending_write: Option<write_completion::PendingNestedWrite>,
    command: Option<crate::sql::txn::SuspendedTriggerSql>,
    step_position: Option<sequence::SavedStatementPosition>,
    suspended_position: Option<sequence::SavedStatementPosition>,
}

impl SuspendedSqlFunction {
    pub(crate) fn oid(&self) -> i32 {
        self.state[0].source.oid
    }
    pub(crate) fn is_set_returning(&self) -> bool {
        self.state[0].source.kind.is_set_returning()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "saved SQL calls attach to their original execution services"
    )]
    pub(crate) fn poll<'a>(
        &mut self,
        engine: &mut super::super::Engine,
        transaction: &mut TxnState,
        prepared: &mut super::super::prep::SqlPreparedPool,
        cursors: &mut super::super::cursor::CursorPool,
        settings: &super::super::guc::GucState,
        arena: &'a Arena,
        responder: &mut Responder<'_>,
    ) -> Result<FunctionOutput<'a>, SqlError> {
        if !std::sync::Arc::ptr_eq(self.state.pool(), &engine.storage.execution_control)
            || !std::sync::Arc::ptr_eq(self.state[0].arguments.pool(), &engine.storage.row_work)
        {
            return Err(changed());
        }
        let state = &mut self.state[0];
        let mut context = TriggerExecContext {
            host: PlpgsqlExecHost::Routine {
                engine,
                guc: settings,
                sqlprep: prepared,
                cursors,
                transaction_context: PlpgsqlTransactionContext::Atomic,
            },
            txn: transaction,
            arena,
            params: crate::sql::eval::NO_PARAMS,
            responder,
        };
        if state.owner != FunctionOwner::capture(&context) {
            return Err(changed());
        }
        let position = state.suspended_position.take().ok_or_else(changed)?;
        let mut attached = false;
        let outcome = position.with_resume(
            (),
            super::super::lock::AdvisoryPositionTail::Unchanged,
            |(), admission| {
                let _types = state
                    .types
                    .as_ref()
                    .map(|types| types.enter())
                    .transpose()?;
                let environment = state.environment.enter(context.txn)?;
                let parsed = state
                    .source
                    .parse(context.storage(), context.txn.txid, arena)?;
                let arguments = state.arguments.decode(arena)?;
                let _formal = enter_routine_parameter_types(
                    &state.source.parameters,
                    Some(&query::storage_catalog(
                        context.storage(),
                        arena,
                        context.txn.txid,
                    )),
                    state.source.collation,
                )?;
                if let Some(query) = &state.pending_query {
                    query.require_arena(arena.retention_owner())?;
                }
                admission.commit();
                attached = true;
                let result = state.execute(&parsed, arguments, &mut context);
                admission.preserve_caller_inputs()?;
                if result.as_ref().is_err_and(control_flow::is_execution_wait) {
                    state.environment = SavedCallEnvironment::capture(
                        &environment,
                        &context.storage().execution_control,
                    )?;
                    state.suspended_position = Some(sequence::SavedStatementPosition::capture()?);
                } else if result.is_ok() {
                    state.environment.complete();
                }
                result
            },
        );
        match outcome {
            Ok(result) => {
                if !attached
                    || state.suspended_position.is_none()
                        && result.as_ref().is_err_and(control_flow::is_execution_wait)
                {
                    state.suspended_position = Some(position);
                }
                result
            }
            Err(((), error)) => {
                state.suspended_position = Some(position);
                Err(error)
            }
        }
    }
}

impl SqlExecution {
    fn enter_step(&mut self) -> Result<(), SqlError> {
        if let Some(position) = self.step_position.take() {
            if let Err(((), error)) = position.with_resume(
                (),
                super::super::lock::AdvisoryPositionTail::Appended,
                |(), admission| admission.commit(),
            ) {
                self.step_position = Some(position);
                return Err(error);
            }
            self.step_position = Some(position);
        } else {
            self.step_position = Some(sequence::SavedStatementPosition::capture()?);
        }
        Ok(())
    }

    fn execute<'a>(
        &mut self,
        parsed: &ParsedSource<'a>,
        arguments: &'a [Datum<'a>],
        context: &mut TriggerExecContext<'_, 'a, '_>,
    ) -> Result<FunctionOutput<'a>, SqlError> {
        // The body's writes hand it their AFTER work, so those triggers run
        // on the engine whether or not this call is kept across a wait.
        let prior = context.txn.write_completion_boundary;
        context.txn.write_completion_boundary = Some(super::super::txn::WriteCompletionBoundary {
            mark: self.boundary,
            command: context.txn.command_id(),
            depth: context.txn.trigger_depth(),
            retained: self.policy == query::RoutineExecution::Retained,
            statement_end: false,
            step: false,
        });
        let name = self.source.name;
        let inlining = self.source.inlining(&parsed.program);
        let frame = crate::sql::error_context::SqlFunctionFrame {
            name: name.as_str(),
            body: parsed.text,
            statement: core::cell::Cell::new(0),
            inlining,
        };
        let result = frame.run_program(&parsed.program, || {
            type_input_plans::with_owner(self.source.owner, || {
                type_inputs::with_source(
                    self.source.input_source,
                    parsed.text,
                    parsed.inputs,
                    || self.execute_body(parsed, arguments, context, &frame),
                )
            })
        });
        context.txn.write_completion_boundary = prior;
        result
    }

    fn execute_body<'a>(
        &mut self,
        parsed: &ParsedSource<'a>,
        arguments: &'a [Datum<'a>],
        context: &mut TriggerExecContext<'_, 'a, '_>,
        frame: &crate::sql::error_context::SqlFunctionFrame<'_>,
    ) -> Result<FunctionOutput<'a>, SqlError> {
        while !self.finished_body {
            frame.statement.set(self.step + 1);
            self.enter_step()?;
            let final_step = self.step == parsed.program.preceding.len();
            // A later final statement is prepared once the statements before
            // it ran (a single one was prepared before the call started).
            if final_step
                && !parsed.program.preceding.is_empty()
                && self.command.is_none()
                && self.pending_query.is_none()
            {
                self.source.check_final_statement(
                    context.storage(),
                    context.txn.txid,
                    &parsed.program,
                    context.arena,
                )?;
            }
            let mut command = if let Some(command) = self.command.take() {
                match command.resume(context.txn) {
                    Ok(command) => command,
                    Err((command, error)) => {
                        self.command = Some(command);
                        return Err(error);
                    }
                }
            } else {
                context.txn.enter_trigger_sql(context.host.storage())?
            };
            let caller_snapshot = self
                .source
                .caller_snapshot
                .map(|(read, commit)| context.host.storage().cursor_snapshot(read, commit));
            let result = {
                let mut statement_context = TriggerExecContext {
                    host: context.host.reborrow(),
                    txn: &mut command,
                    arena: context.arena,
                    params: context.params,
                    responder: context.responder,
                };
                if final_step {
                    match parsed.program.result {
                        query::RoutineFunctionResult::Query(query) => {
                            self.query(query, arguments, &mut statement_context, true)
                        }
                        query::RoutineFunctionResult::DataModification(statement) => {
                            self.statement(statement, arguments, &mut statement_context, true)
                        }
                        query::RoutineFunctionResult::Void(statement) => {
                            self.statement(statement, arguments, &mut statement_context, false)
                        }
                        query::RoutineFunctionResult::Forbidden(statement) => {
                            Err(query::routine_forbidden_statement_error(statement))
                        }
                        query::RoutineFunctionResult::Empty => Ok(()),
                    }
                } else {
                    match parsed
                        .program
                        .preceding
                        .get(self.step)
                        .ok_or_else(changed)?
                    {
                        query::RoutinePrelude::Statement(statement) => {
                            self.statement(statement, arguments, &mut statement_context, false)
                        }
                        query::RoutinePrelude::Forbidden(statement) => {
                            Err(query::routine_forbidden_statement_error(statement))
                        }
                    }
                }
            };
            drop(caller_snapshot);
            match result {
                Err(error) if control_flow::is_execution_wait(&error) => {
                    self.command = Some(command.suspend());
                    return Err(error);
                }
                result => {
                    drop(command);
                    result?;
                }
            }
            self.pending_query = None;
            self.step_position = None;
            if final_step {
                self.finished_body = true;
            } else {
                self.step += 1;
            }
        }
        self.enter_step()?;
        let output = match &mut self.result {
            SqlResult::Rows(rows) => Ok(FunctionOutput::Rows(rows.rows(context.arena)?)),
            SqlResult::Scalar {
                value,
                present,
                checked,
            } => {
                let arena = context.arena;
                if !*present {
                    return Ok(FunctionOutput::Scalar(Datum::Null));
                }
                let value = value.read(0, arena)?;
                if *checked {
                    return Ok(FunctionOutput::Scalar(value));
                }
                let txid = context.txn.txid;
                execute_procedural_query(
                    context,
                    false,
                    (self.policy == query::RoutineExecution::Retained)
                        .then_some(&mut self.pending_query),
                    |storage, sequences| {
                        coerce_sql_result(
                            value,
                            &self.source,
                            storage,
                            txid,
                            arena,
                            Some(sequences),
                        )
                    },
                )
                .map(FunctionOutput::Scalar)
            }
        };
        if output.is_ok() {
            self.step_position = None;
        }
        output
    }

    fn query<'a>(
        &mut self,
        query: &query::RoutineQuery<'a>,
        arguments: &'a [Datum<'a>],
        context: &mut TriggerExecContext<'_, 'a, '_>,
        capture: bool,
    ) -> Result<(), SqlError> {
        // Data-modifying WITH queries run before the query that reads them,
        // under the statement's snapshot, as in a top-level query. A query
        // resuming after a wait continues from its saved state; its WITH
        // writes already ran and must not run again.
        if let query::RoutineQuery::Select(select) = query
            && select.with.iter().any(|cte| cte.dml.is_some())
            && self.pending_query.is_none()
        {
            let params = core::mem::replace(&mut context.params, arguments);
            let bound = super::bind_plpgsql_dml_ctes(context, select, &super::NoColumns);
            context.params = params;
            let (bound, written) = bound?;
            self.query(
                &query::RoutineQuery::Select(bound),
                arguments,
                context,
                capture,
            )?;
            let params = core::mem::replace(&mut context.params, arguments);
            let finished = super::finish_plpgsql_dml_ctes(context, select, written);
            context.params = params;
            return finished;
        }
        let arena = context.arena;
        let txid = context.txn.txid;
        let PlpgsqlExecHost::Routine {
            engine,
            guc,
            sqlprep,
            cursors,
            ..
        } = &mut context.host
        else {
            return Err(changed());
        };
        let snapshot = engine.storage.read_snapshot();
        engine
            .execute_retained_expression(
                arena,
                (self.policy == query::RoutineExecution::Retained)
                    .then_some(&mut self.pending_query),
                None,
                snapshot,
                self.source.catalog_reads,
                context.txn,
                sqlprep,
                cursors,
                guc,
                context.responder,
                |storage, work, sequences, _calls, _cursors| {
                    if capture {
                        self.result.clear();
                    }
                    let shape = query::RoutineResultShape::from_contract(
                        self.source.kind,
                        &self.source.columns,
                        storage,
                        txid,
                        arena,
                    )?;
                    let stored = self
                        .source
                        .stored
                        .as_ref()
                        .map(|saved| (saved.path, saved.view()));
                    let scalar = capture && !self.source.kind.is_set_returning();
                    let mut emit = |values: &[Datum]| {
                        if capture {
                            self.result.capture(
                                &self.source,
                                shape,
                                values,
                                storage,
                                txid,
                                sequences,
                                false,
                                arena,
                            )
                        } else {
                            Ok(())
                        }
                    };
                    let evaluate = |emit: &mut crate::sql::query::RowSink<'_>| {
                        query::execute_routine_query_under(
                            query,
                            storage,
                            txid,
                            work,
                            arguments,
                            true,
                            Some(sequences),
                            stored,
                            emit,
                        )
                    };
                    if scalar {
                        query::consume_query_rows(core::num::NonZeroU64::MIN, evaluate, &mut emit)
                    } else {
                        evaluate(&mut emit)
                    }
                },
            )
            .map_err(response_full)?
    }

    fn statement<'a>(
        &mut self,
        statement: &'a Stmt<'a>,
        arguments: &'a [Datum<'a>],
        context: &mut TriggerExecContext<'_, 'a, '_>,
        capture: bool,
    ) -> Result<(), SqlError> {
        match statement {
            Stmt::Select(select) => {
                return self.query(
                    &query::RoutineQuery::Select(select),
                    arguments,
                    context,
                    capture,
                );
            }
            Stmt::SetQuery(query) => {
                return self.query(
                    &query::RoutineQuery::Set(query),
                    arguments,
                    context,
                    capture,
                );
            }
            _ => {}
        }
        if let Some(pending) = &mut self.pending_write {
            pending.poll(context)?;
            self.pending_write = None;
            context.responder.take_affected_rows();
            return Ok(());
        }
        let statement = self.source.bind_statement(
            statement,
            context.storage(),
            context.txn.txid,
            arguments,
            context.arena,
        )?;
        self.write(statement, arguments, context, capture)
    }

    fn write<'a>(
        &mut self,
        statement: &'a Stmt<'a>,
        arguments: &'a [Datum<'a>],
        context: &mut TriggerExecContext<'_, 'a, '_>,
        capture: bool,
    ) -> Result<(), SqlError> {
        let arena = context.arena;
        let owner = arena.retention_owner();
        let mut calls = self
            .pending_query
            .take()
            .unwrap_or_else(|| query::RoutineInvocationState::new(owner, self.policy));
        calls.require_arena(owner)?;
        let replay = sequence::begin_replay_cursor()?;
        let retained = self.policy == query::RoutineExecution::Retained;
        let mut progress = match self.pending_progress.take() {
            Some(progress) => progress,
            None if retained => super::RowProgress::retained(context.storage())?,
            None => super::RowProgress::new(context.storage())?,
        };
        let mut kept = false;
        let result = loop {
            sequence::rewind_replay_cursor(replay)?;
            calls.begin_attempt();
            let unfinished = calls.suspended.borrow().is_some();
            if unfinished {
                let PlpgsqlExecHost::Routine {
                    engine,
                    guc,
                    sqlprep,
                    cursors,
                    ..
                } = &mut context.host
                else {
                    return Err(changed());
                };
                if let Err(error) = engine
                    .resume_pending_function(
                        &calls,
                        owner,
                        arena,
                        context.txn,
                        sqlprep,
                        cursors,
                        guc,
                        context.responder,
                    )
                    .map_err(response_full)?
                {
                    break Err(error);
                }
            }
            // Rows a resumed write keeps also keep their returned values.
            if capture && !progress.resuming() {
                self.result.clear();
            }
            let shape = query::RoutineResultShape::from_contract(
                self.source.kind,
                &self.source.columns,
                context.storage(),
                context.txn.txid,
                arena,
            )?;
            let mark = {
                let PlpgsqlExecHost::Routine { engine, .. } = &context.host else {
                    return Err(changed());
                };
                let (wal, lock) = (
                    engine.wal.stage_mark(context.txn.txid),
                    engine.storage.lock_mark(),
                );
                progress.begin_attempt(wal, lock);
                context.txn.statement_mark(wal, lock)
            };
            let effects = super::write_attempts::WriteAttemptEffects::capture(context)?
                .ok_or_else(changed)?;
            let outcome = query::with_routine_invocation_scope(
                Some(query::RoutineInvocationContext::new(&calls, owner)),
                || {
                    let mut capture_rows =
                        |storage: &Storage,
                         txid: u32,
                         sequences: &dyn crate::sql::eval::SequenceAccess,
                         values: &[Datum]| {
                            if capture {
                                self.result.capture(
                                    &self.source,
                                    shape,
                                    values,
                                    storage,
                                    txid,
                                    sequences,
                                    true,
                                    arena,
                                )
                            } else {
                                Ok(())
                            }
                        };
                    // An insert reading a data-modifying `WITH` query runs
                    // row by row with the query's steps, as a top-level one.
                    let driven = match statement {
                        Stmt::With { ctes, statement } => {
                            crate::sql::insert_reads_write_query(ctes, statement)
                        }
                        _ => false,
                    };
                    if driven
                        || matches!(
                            statement,
                            Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_) | Stmt::Merge(_)
                        )
                    {
                        execute_nested_data_modification(
                            context,
                            statement,
                            arguments,
                            None,
                            Some(&mut capture_rows),
                            &mut self.pending_write,
                            Some(&mut progress),
                        )
                    } else {
                        let PlpgsqlExecHost::Routine {
                            engine,
                            guc,
                            sqlprep,
                            cursors,
                            ..
                        } = &mut context.host
                        else {
                            return Err(changed());
                        };
                        let result = context
                            .responder
                            .without_query_output(|responder| {
                                engine.execute_routine_stmt(
                                    statement,
                                    arena,
                                    arguments,
                                    context.txn,
                                    sqlprep,
                                    cursors,
                                    guc,
                                    responder,
                                    if capture {
                                        Some(&mut capture_rows)
                                    } else {
                                        None
                                    },
                                )
                            })
                            .map_err(response_full)?;
                        // The statement's notices stay: PostgreSQL sends them
                        // as its SQL function statements raise them.
                        result.map(|()| 0)
                    }
                },
            );
            let changed_effects = effects.changed(context);
            match outcome {
                Ok(_) => break Ok(()),
                Err(error) if error.sqlstate == sqlstate::INTERNAL_ROUTINE_INVOCATION => {
                    if let Some(write) = &mut self.pending_write {
                        let result = write.poll(context).map(|_| ());
                        if result.is_ok() {
                            self.pending_write = None;
                            context.responder.take_affected_rows();
                        }
                        break result;
                    }
                    let unfinished = match progress.unfinished_row(context.txn) {
                        Ok(unfinished) => unfinished,
                        Err(error) => break Err(error),
                    };
                    let moved = (unfinished.is_some() || !progress.changed_rows())
                        && calls.move_inline_firing_to_engine();
                    if !moved
                        && unfinished.is_none()
                        && changed_effects
                        && !calls.pending_firing_started_at(effects.transaction)
                    {
                        break Err(progress.progress_required(
                            super::write_attempts::UnkeptProgress::OutsideRows,
                        ));
                    }
                    let PlpgsqlExecHost::Routine {
                        engine,
                        guc,
                        sqlprep,
                        cursors,
                        ..
                    } = &mut context.host
                    else {
                        return Err(changed());
                    };
                    // Kept rows stay changed; only the unfinished row is undone.
                    engine.rollback_waiting_statement(
                        context.txn,
                        unfinished.map_or(mark, |row| row.mark),
                    );
                    if moved {
                        continue;
                    }
                    let pending = calls.take_pending().ok_or_else(|| {
                        sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "SQL write yielded without a pending call"
                        )
                    })?;
                    if let Err(error) = engine
                        .complete_pending_routine(
                            pending,
                            &calls,
                            owner,
                            arena,
                            context.txn,
                            sqlprep,
                            cursors,
                            guc,
                            context.responder,
                        )
                        .map_err(response_full)?
                    {
                        break Err(error);
                    }
                }
                // A retained call keeps the rows its write changed; any
                // other call's statement runs again from before the call.
                Err(error) if retained && super::is_wait(&error) => {
                    kept = super::write_attempts::keep_waiting_rows(
                        context,
                        &mut progress,
                        &mut calls,
                        &error,
                        owner,
                        self.policy,
                    )?;
                    break Err(error);
                }
                Err(error) => break Err(error),
            }
        };
        if retained && result.as_ref().is_err_and(control_flow::is_execution_wait) {
            self.pending_query = Some(calls);
            if kept {
                self.pending_progress = Some(progress);
            }
        }
        result
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "SQL calls capture their selected contract and original execution services"
)]
pub(in crate::sql) fn execute_sql_function<'a>(
    engine: &mut super::super::Engine,
    transaction: &mut TxnState,
    prepared: &mut super::super::prep::SqlPreparedPool,
    cursors: &mut super::super::cursor::CursorPool,
    settings: &super::super::guc::GucState,
    slot: usize,
    routine: &crate::storage::RoutineDef,
    collation: crate::sql::ast::Collation,
    inputs: &[Datum<'a>],
    body_inputs: super::super::PreparedTypeInputs<'_>,
    arena: &'a Arena,
    responder: &mut Responder<'_>,
    environment: &CallEnvironment,
    policy: query::RoutineExecution,
    suspended: &mut Option<SuspendedFunction>,
    constant_arguments: bool,
    from_item_inlining: bool,
) -> Result<FunctionOutput<'a>, SqlError> {
    let controls = &engine.storage.execution_control;
    let rows = &engine.storage.row_work;
    let mut state = controls.lease(1).map_err(control_flow::execution_full)?;
    let parameters = controls
        .copy_slice(routine.arguments())
        .map_err(control_flow::execution_full)?;
    let columns = controls
        .copy_slice(&routine.result_columns[..routine.result_column_count])
        .map_err(control_flow::execution_full)?;
    let text = rows
        .copy_slice(routine.body.as_str().as_bytes())
        .map_err(control_flow::execution_full)?;
    let length = type_inputs::encoded_len(body_inputs.bindings)?;
    let mut checked_inputs = rows.lease(length).map_err(control_flow::execution_full)?;
    for _ in 0..length {
        checked_inputs
            .push_reserved(0)
            .map_err(control_flow::execution_full)?;
    }
    type_inputs::encode_into(body_inputs.bindings, &mut checked_inputs)?;
    let stored = if routine.body_kind == crate::storage::RoutineBodyKind::String {
        None
    } else {
        let image = engine
            .storage
            .routine_dependencies_for(slot, transaction.txid);
        Some(StoredSource {
            path: engine.storage.compute_path(
                routine.creation_path.as_str(),
                super::super::eval::funcs::system::session_user_owned().as_str(),
                transaction.txid,
            ),
            dependencies: controls
                .copy_slice(image.entries())
                .map_err(control_flow::execution_full)?,
            inputs: image
                .view()
                .type_inputs()
                .expect("stored SQL dependencies own their input image")
                .clone(),
        })
    };
    let mut arguments = local_values::SavedValues::new(rows)?;
    arguments.replace(inputs)?;
    let result = if routine.kind.is_set_returning() {
        SqlResult::Rows(set_rows::SavedRows::new(rows)?)
    } else {
        SqlResult::Scalar {
            value: local_values::SavedValues::new(rows)?,
            present: false,
            checked: false,
        }
    };
    let return_type = RoutineArgumentDef {
        name: SqlName::EMPTY,
        ctype: routine.kind.function_result().ok_or_else(changed)?,
        user_type: routine
            .function_result_contract()
            .and_then(|result| result.user_type),
    };
    let input_types = arena
        .alloc_slice_with(body_inputs.bindings.len(), |_| None)
        .map_err(|_| query::arena_full_pub())?;
    for (selected, input) in input_types.iter_mut().zip(body_inputs.bindings) {
        if crate::storage::NamedTypeKind::from_oid(input.type_oid).is_some() {
            *selected = catalog_column_type(&engine.storage, transaction.txid, input.type_oid)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "selected SQL input type is unavailable"
                    )
                })?
                .1;
        }
    }
    let types = engine.storage.select_type_definition_graph(
        routine
            .arguments()
            .iter()
            .filter_map(|argument| argument.user_type)
            .chain(columns.iter().filter_map(|column| column.user_type))
            .chain(return_type.user_type)
            .chain(input_types.iter().copied().flatten()),
        transaction.txid,
        arena,
    )?;
    let _types = types.as_ref().map(|types| types.enter()).transpose()?;
    let saved_environment = SavedCallEnvironment::capture(environment, controls)?;
    let boundary = transaction.statement_mark(
        engine.wal.stage_mark(transaction.txid),
        engine.storage.lock_mark(),
    );
    let mut context = TriggerExecContext {
        host: PlpgsqlExecHost::Routine {
            engine,
            guc: settings,
            sqlprep: prepared,
            cursors,
            transaction_context: PlpgsqlTransactionContext::Atomic,
        },
        txn: transaction,
        arena,
        params: crate::sql::eval::NO_PARAMS,
        responder,
    };
    let owner = FunctionOwner::capture(&context);
    state
        .push_reserved(SqlExecution {
            source: SqlSource {
                text,
                checked_inputs: checked_inputs.freeze(),
                parameters,
                columns,
                kind: routine.kind,
                return_type,
                body_kind: routine.body_kind,
                name: routine.name,
                oid: crate::storage::routine_oid(routine),
                collation,
                owner: body_inputs.owner,
                input_source: body_inputs.source,
                stored,
                inlinable: inlinable_declaration(routine),
                inline_attempted: inline_attempted(routine),
                planned_with_constants: planned_with_constants(routine, constant_arguments),
                from_item_inlining,
                polymorphic_result: polymorphic_scalar_result(
                    context.storage(),
                    context.txn.txid,
                    routine,
                ),
                catalog_reads: if routine.attributes.volatility
                    == crate::storage::RoutineVolatility::Volatile
                {
                    query::CatalogReads::Fresh
                } else {
                    query::CatalogReads::Statement
                },
                caller_snapshot: (routine.attributes.volatility
                    != crate::storage::RoutineVolatility::Volatile)
                    .then(|| {
                        let storage = context.storage();
                        (storage.read_snapshot(), storage.commit_snapshot())
                    }),
            },
            arguments,
            result,
            types,
            environment: saved_environment,
            owner,
            boundary,
            policy,
            step: 0,
            finished_body: false,
            pending_query: None,
            pending_progress: None,
            pending_write: None,
            command: None,
            step_position: None,
            suspended_position: None,
        })
        .map_err(control_flow::execution_full)?;
    let parsed = state[0]
        .source
        .parse(context.storage(), context.txn.txid, arena)?;
    let arguments = state[0].arguments.decode(arena)?;
    let result = state[0].execute(&parsed, arguments, &mut context);
    if policy == query::RoutineExecution::Retained
        && result.as_ref().is_err_and(control_flow::is_execution_wait)
    {
        state[0].environment =
            SavedCallEnvironment::capture(environment, &context.storage().execution_control)?;
        state[0].suspended_position = Some(sequence::SavedStatementPosition::capture()?);
        *suspended = Some(SuspendedFunction::Sql(SuspendedSqlFunction { state }));
    }
    result
}

/// The frame that names a failure preparing a body's single statement: the
/// planner's attempt to inline the call checks the result of a plain
/// expression body `during inlining`; otherwise the call prepares its first
/// statement. An IMMUTABLE function called with constants runs at plan time.
pub(crate) fn result_check_inlining(
    planned_with_constants: bool,
    inline_attempted: bool,
    program: &query::RoutineFunctionProgram<'_>,
) -> crate::sql::error_context::SqlFunctionInlining {
    if !planned_with_constants && inline_attempted && inlined_by_postgresql(program) {
        crate::sql::error_context::SqlFunctionInlining::Inlining
    } else {
        crate::sql::error_context::SqlFunctionInlining::Executed
    }
}

/// Whether the planner's attempt to inline a call analyses a single
/// statement it then finds is not a plain expression: `inline_function`
/// analyses the statement of any one-statement quoted body `during
/// inlining` before it looks at its shape.
pub(crate) fn analysed_while_inlining(
    planned_with_constants: bool,
    inline_attempted: bool,
    body_kind: crate::storage::RoutineBodyKind,
    program: &query::RoutineFunctionProgram<'_>,
) -> bool {
    !planned_with_constants
        && inline_attempted
        && body_kind == crate::storage::RoutineBodyKind::String
        && program.preceding.is_empty()
        && !inlined_by_postgresql(program)
}

/// [`analysed_while_inlining`] for a call of `routine`.
pub(crate) fn routine_analysed_while_inlining(
    routine: &crate::storage::RoutineDef,
    program: &query::RoutineFunctionProgram<'_>,
    constant_arguments: bool,
) -> bool {
    analysed_while_inlining(
        planned_with_constants(routine, constant_arguments),
        inline_attempted(routine),
        routine.body_kind,
        program,
    )
}

/// [`result_check_inlining`] for a call of `routine`.
pub(crate) fn routine_result_check_inlining(
    routine: &crate::storage::RoutineDef,
    program: &query::RoutineFunctionProgram<'_>,
    constant_arguments: bool,
) -> crate::sql::error_context::SqlFunctionInlining {
    result_check_inlining(
        planned_with_constants(routine, constant_arguments),
        inline_attempted(routine),
        program,
    )
}

/// The type a call of `routine` resolves a polymorphic scalar result to,
/// which PostgreSQL's `check_sql_fn_retval` checks the body against at the
/// call; `None` for any other result, which CREATE checked.
pub(crate) fn polymorphic_scalar_result(
    storage: &Storage,
    txid: u32,
    routine: &crate::storage::RoutineDef,
) -> Option<i32> {
    let polymorphic = routine
        .function_result_contract()
        .is_some_and(|result| result.polymorphic_type().is_some())
        || routine
            .arguments()
            .iter()
            .any(|argument| argument.polymorphic_type().is_some());
    // A polymorphic call runs an instance whose result is already resolved.
    let scalar = routine.kind.function_result().is_some_and(|result| {
        !matches!(
            result,
            ColType::Composite(_) | ColType::Record | ColType::Void
        )
    });
    if routine.kind.is_set_returning() || !polymorphic || !scalar {
        return None;
    }
    storage.routine_function_result_oid(routine, txid)
}

/// Checks the final statement of `program` returns `resolved`, the type
/// [`polymorphic_scalar_result`] gave the call.
pub(crate) fn check_polymorphic_result(
    storage: &Storage,
    txid: u32,
    resolved: i32,
    program: &query::RoutineFunctionProgram<'_>,
    arena: &Arena,
) -> Result<(), SqlError> {
    let declared = crate::sql::catalog::format_type_name(storage, txid, resolved)?;
    query::check_routine_scalar_result(program, resolved, declared.as_str(), storage, txid, arena)
}

/// The planner's inlining attempt for a call of `routine` checks a
/// polymorphic result of `statement`, the body, as PostgreSQL's
/// `inline_function` does.
pub(crate) fn check_inlined_polymorphic_result<'a>(
    storage: &Storage,
    txid: u32,
    routine: &crate::storage::RoutineDef,
    body: &'a str,
    statement: &'a crate::sql::ast::Stmt<'a>,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let Some(resolved) = polymorphic_scalar_result(storage, txid, routine) else {
        return Ok(());
    };
    let query = match statement {
        crate::sql::ast::Stmt::Select(select) => query::RoutineQuery::Select(select),
        crate::sql::ast::Stmt::SetQuery(set) => query::RoutineQuery::Set(set),
        _ => return Ok(()),
    };
    let program = query::RoutineFunctionProgram {
        source: body,
        preceding: &[],
        copies: &[],
        result: query::RoutineFunctionResult::Query(
            arena.alloc(query).map_err(|_| query::arena_full_pub())?,
        ),
    };
    check_polymorphic_result(storage, txid, resolved, &program, arena)
}

fn response_full(_: WireFull) -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "SQL function response exceeds the send buffer"
    )
}

fn coerce_sql_result<'a>(
    value: Datum<'a>,
    source: &SqlSource,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<Datum<'a>, SqlError> {
    if matches!(
        source.kind,
        crate::storage::RoutineKind::RecordFunction {
            set_returning: false
        }
    ) {
        let Datum::Record(fields) = value else {
            return Err(sql_err!(
                sqlstate::DATATYPE_MISMATCH,
                "SQL record result has no declared fields"
            ));
        };
        if fields.len() != source.columns.len() {
            return Err(changed());
        }
        let fields = arena
            .alloc_slice_copy(fields)
            .map_err(|_| query::arena_full_pub())?;
        for (field, column) in fields.iter_mut().zip(source.columns.iter().copied()) {
            field.value =
                coerce_routine_argument(field.value, column, storage, txid, arena, sequences)?;
        }
        Ok(Datum::Record(fields))
    } else {
        coerce_routine_argument(value, source.return_type, storage, txid, arena, sequences)
    }
}

fn changed() -> SqlError {
    sql_err!(
        sqlstate::SERIALIZATION_FAILURE,
        "SQL function execution source or owner was replaced"
    )
}
