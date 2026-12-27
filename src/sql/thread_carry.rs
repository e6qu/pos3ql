//! Thread-local SQL state that belongs to one connection.
//!
//! The engine keeps some per-connection state in thread-locals: values a
//! statement publishes and later engine calls for the same connection read
//! (the execution identity, search path and visibility, session and current
//! user, time zone and date order, clocks, pending diagnostics and error
//! positions), and counters and memos that its later steps compare against
//! (statement deadline and effect epochs, remembered write scan orders,
//! UUIDv7 time, `EXPLAIN (BUFFERS)` misses). A connection's steps run on any
//! SQL worker, and the reactor also calls into the engine for it (responses,
//! cancellation, termination, replication). Each connection owns one
//! [`ThreadState`]: whichever thread works for the connection enters it
//! first and leaves it back afterwards, so the connection sees only its own
//! values. Moving copies fixed-size values and transfers ownership of
//! the startup reservation for pending messages. It never allocates.
//!
//! The engine's error text pool is installed on every SQL thread at startup
//! instead ([`ThreadInstall`]), and the record shape registry belongs to
//! the query workspace a step holds. Thread-locals a scope sets and
//! restores within one call are not carried: no scope spans a handoff,
//! which happens only between steps.

use crate::mem::budget::{Budget, BudgetError};
use crate::sql::{error_position, error_text, eval, exec, guc, query};

/// The carried values while no thread holds them.
pub(crate) struct ThreadState {
    execution: crate::sql::ThreadCarry,
    storage: crate::storage::ThreadCarry,
    session: eval::funcs::system::ThreadCarry,
    timezone: crate::sql::timezone::ThreadCarry,
    field_order: crate::sql::datetime_input::ThreadCarry,
    clocks: crate::sql::datetime::ThreadCarry,
    diagnostics: eval::ThreadCarry,
    error_position: error_position::ThreadCarry,
    plpgsql: guc::ThreadCarry,
    uuid: eval::funcs::uuid::ThreadCarry,
    cache: crate::store::cache::ThreadCarry,
    query: query::ThreadCarry,
    write_orders: exec::ThreadCarry,
}

/// Prepares per-thread storage and installs the engine's error text pool
/// before SQL workers begin serving connections.
#[derive(Clone)]
pub(crate) struct ThreadInstall {
    error_text: Option<std::sync::Arc<crate::mem::lease_pool::LeasePool>>,
}

impl ThreadInstall {
    /// Captures the error text pool on the thread that built the engine.
    pub(crate) fn capture() -> Self {
        Self {
            error_text: error_text::current_pool(),
        }
    }

    /// Installs the resources on the calling SQL worker. Startup only.
    pub(crate) fn install(self) {
        eval::prepare_thread_carry();
        if let Some(pool) = self.error_text {
            error_text::install(pool);
        }
    }
}

// SAFETY: the raw pointers inside are expression addresses that remembered
// write scans compare as keys; none points into the leaving thread's stack
// or thread-locals. A detached state is used by no thread, and `enter`
// installs it in exactly one, so moving it between threads hands that
// memory from one sole user to the next.
unsafe impl Send for ThreadState {}

impl ThreadState {
    pub(crate) fn new(budget: &mut Budget) -> Result<Self, BudgetError> {
        Ok(Self::fresh(eval::ThreadCarry::new(budget)?))
    }

    /// Reinitializes a reused connection slot without replacing its budget.
    pub(crate) fn reset(&mut self) {
        let mut diagnostics = core::mem::take(&mut self.diagnostics);
        diagnostics.reset();
        *self = Self::fresh(diagnostics);
    }

    fn fresh(diagnostics: eval::ThreadCarry) -> Self {
        Self {
            execution: crate::sql::fresh_thread_carry(),
            storage: crate::storage::fresh_thread_carry(),
            session: eval::funcs::system::fresh_thread_carry(),
            timezone: crate::sql::timezone::fresh_thread_carry(),
            field_order: crate::sql::datetime_input::fresh_thread_carry(),
            clocks: crate::sql::datetime::fresh_thread_carry(),
            diagnostics,
            error_position: error_position::fresh_thread_carry(),
            plpgsql: guc::fresh_thread_carry(),
            uuid: eval::funcs::uuid::fresh_thread_carry(),
            cache: crate::store::cache::fresh_thread_carry(),
            query: query::fresh_thread_carry(),
            write_orders: exec::fresh_thread_carry(),
        }
    }

    /// Moves the calling thread's values out; the thread must not run SQL
    /// until a state enters it again.
    pub(crate) fn leave() -> Self {
        Self {
            execution: crate::sql::take_thread_carry(),
            storage: crate::storage::take_thread_carry(),
            session: eval::funcs::system::take_thread_carry(),
            timezone: crate::sql::timezone::take_thread_carry(),
            field_order: crate::sql::datetime_input::take_thread_carry(),
            clocks: crate::sql::datetime::take_thread_carry(),
            diagnostics: eval::take_thread_carry(),
            error_position: error_position::take_thread_carry(),
            plpgsql: guc::take_thread_carry(),
            uuid: eval::funcs::uuid::take_thread_carry(),
            cache: crate::store::cache::take_thread_carry(),
            query: query::take_thread_carry(),
            write_orders: exec::take_thread_carry(),
        }
    }

    /// Installs these values on the calling thread.
    pub(crate) fn enter(self) {
        crate::sql::put_thread_carry(self.execution);
        crate::storage::put_thread_carry(self.storage);
        eval::funcs::system::put_thread_carry(self.session);
        crate::sql::timezone::put_thread_carry(self.timezone);
        crate::sql::datetime_input::put_thread_carry(self.field_order);
        crate::sql::datetime::put_thread_carry(self.clocks);
        eval::put_thread_carry(self.diagnostics);
        error_position::put_thread_carry(self.error_position);
        guc::put_thread_carry(self.plpgsql);
        eval::funcs::uuid::put_thread_carry(self.uuid);
        crate::store::cache::put_thread_carry(self.cache);
        query::put_thread_carry(self.query);
        exec::put_thread_carry(self.write_orders);
    }
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::ThreadState;
    use crate::mem::{budget::Budget, guard::forbid_alloc};
    use crate::sql::{error_context, eval, query};

    #[test]
    fn carried_state_follows_the_engine_to_another_thread() {
        let (state, expected) = std::thread::spawn(|| {
            eval::prepare_thread_carry();
            crate::sql::set_execution_connection_id(41);
            query::protect_statement_effects();
            query::protect_unreplayable_effect();
            let expected = (
                crate::sql::execution_connection_id(),
                query::statement_effect_epoch(),
                query::unreplayable_effect_epoch(),
            );
            let state = crate::mem::guard::forbid_alloc(ThreadState::leave);
            (state, expected)
        })
        .join()
        .unwrap();
        assert_ne!(expected.1, 0);
        let seen = std::thread::spawn(move || {
            eval::prepare_thread_carry();
            let before = query::statement_effect_epoch();
            crate::mem::guard::forbid_alloc(|| state.enter());
            (
                before,
                (
                    crate::sql::execution_connection_id(),
                    query::statement_effect_epoch(),
                    query::unreplayable_effect_epoch(),
                ),
            )
        })
        .join()
        .unwrap();
        assert_eq!(seen.0, 0, "a fresh thread starts with its own values");
        assert_eq!(seen.1, expected);
    }

    #[test]
    fn evaluation_messages_follow_the_connection_and_clear_on_reuse() {
        eval::prepare_thread_carry();
        let mut budget = Budget::new(2 * eval::message_budget_bytes());
        let first = ThreadState::new(&mut budget).unwrap();
        let second = ThreadState::new(&mut budget).unwrap();
        assert_eq!(budget.remaining(), 0);

        let (first, second) = std::thread::spawn(move || {
            eval::prepare_thread_carry();
            forbid_alloc(|| {
                first.enter();
                let frame = error_context::CopyFrame::new(7, false);
                frame
                    .relation
                    .set(crate::util::StackStr::from_str("sample"));
                error_context::with_frame(&frame, || {
                    eval::raise_eval_message(
                        eval::EvalMessageLevel::Notice,
                        "00000",
                        format_args!("queued by first connection"),
                    )
                    .unwrap();
                });
                let first = ThreadState::leave();
                second.enter();
                assert!(eval::peek_eval_message().is_none());
                (first, ThreadState::leave())
            })
        })
        .join()
        .unwrap();

        let (first, second) = forbid_alloc(|| {
            first.enter();
            let message = eval::peek_eval_message().unwrap();
            assert_eq!(message.message.as_str(), "queued by first connection");
            eval::with_eval_message_context(&message, |context| {
                assert_eq!(context.context, "COPY sample, line 7");
            });
            let mut first = ThreadState::leave();
            first.reset();
            first.enter();
            assert!(eval::peek_eval_message().is_none());
            let first = ThreadState::leave();
            second.enter();
            assert!(eval::peek_eval_message().is_none());
            (first, ThreadState::leave())
        });
        drop((first, second));
    }
}
