//! Runs fixture requests the way SQL workers run a connection's steps (see
//! `sql::step_gate`): a step shares the engine unless the connection's
//! transaction needs it alone, and a statement that stops for an exclusive
//! step runs again, or resumes where it parked, in an exclusive step. A
//! statement that reaches an exclusive-only action from a shared step thus
//! fails here, as it would beside other workers.

use super::*;

impl Engine {
    /// [`Engine::execute_simple`] run in worker steps.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_simple_steps(
        &mut self,
        text: &str,
        arena: &mut Arena,
        txn: &mut TxnState,
        sqlprep: &mut SqlPreparedPool,
        cursors: &mut cursor::CursorPool,
        guc: &GucState,
        responder: &mut Responder,
        conn_id: i32,
    ) -> Result<ExecutionStatus, WireFull> {
        self.execute_embedded(responder, conn_id, |engine, responder| {
            engine.execute_simple_from_steps(
                text, 0, arena, txn, sqlprep, cursors, guc, responder, conn_id, false,
            )
        })
    }

    /// [`Engine::execute_simple_from`] run in worker steps. Only a wait for
    /// an exclusive step is answered here; every other wait returns to the
    /// caller, which resumes the message as a connection would.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_simple_from_steps(
        &mut self,
        text: &str,
        resume_statement: usize,
        arena: &mut Arena,
        txn: &mut TxnState,
        sqlprep: &mut SqlPreparedPool,
        cursors: &mut cursor::CursorPool,
        guc: &GucState,
        responder: &mut Responder,
        conn_id: i32,
        lock_timeout_expired: bool,
    ) -> Result<ExecutionStatus, WireFull> {
        let mut resume_statement = resume_statement;
        let mut parked = None;
        loop {
            let shared = !txn.next_step_needs_exclusive(parked);
            if !shared {
                txn.note_exclusive_step();
            }
            let status = step_gate::run_step(shared, || {
                self.execute_simple_from(
                    text,
                    resume_statement,
                    arena,
                    txn,
                    sqlprep,
                    cursors,
                    guc,
                    responder,
                    conn_id,
                    lock_timeout_expired,
                )
            })?;
            if !shared {
                txn.note_exclusive_step();
            }
            let ExecutionStatus::Blocked {
                completed_statements,
                output_mark,
                wait: StatementWait::ExclusiveStep,
            } = status
            else {
                return Ok(status);
            };
            assert!(shared, "an exclusive step waited for an exclusive step");
            responder
                .truncate_to(output_mark)
                .expect("a shared step sends no output before it stops");
            if query_rerun_keeps_arena(sqlprep, guc, txn) {
                arena.recycle_front();
            } else {
                arena.reset();
            }
            resume_statement = completed_statements;
            parked = Some(StatementWait::ExclusiveStep);
        }
    }

    /// [`Engine::execute_extended`] (Bind and Execute) run in worker steps,
    /// answering only waits for an exclusive step, as
    /// [`Engine::execute_simple_from_steps`] does.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_extended_steps(
        &mut self,
        text: &str,
        arena: &mut Arena,
        params: &[Datum],
        parameter_type_oids: &[i32],
        txn: &mut TxnState,
        sqlprep: &mut SqlPreparedPool,
        cursors: &mut cursor::CursorPool,
        guc: &GucState,
        responder: &mut Responder,
        conn_id: i32,
        lock_timeout_expired: bool,
    ) -> Result<ExtendedExecutionStatus, WireFull> {
        let mut parked = None;
        loop {
            let shared = !txn.next_step_needs_exclusive(parked);
            if !shared {
                txn.note_exclusive_step();
            }
            let output_mark = responder.mark();
            let status = step_gate::run_step(shared, || {
                self.execute_extended(
                    text,
                    arena,
                    params,
                    parameter_type_oids,
                    txn,
                    sqlprep,
                    cursors,
                    guc,
                    responder,
                    conn_id,
                    lock_timeout_expired,
                )
            })?;
            if !shared {
                txn.note_exclusive_step();
            }
            let ExtendedExecutionStatus::Blocked {
                wait: StatementWait::ExclusiveStep,
            } = status
            else {
                return Ok(status);
            };
            assert!(shared, "an exclusive step waited for an exclusive step");
            if !txn.retains_statement_progress() && !txn.commit_pending() {
                responder
                    .truncate_to(output_mark)
                    .expect("a shared step sends no output before it stops");
            }
            arena.recycle_front();
            parked = Some(StatementWait::ExclusiveStep);
        }
    }
}
