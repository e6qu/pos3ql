//! Thread-local SQL state that moves with the engine between threads.
//!
//! The engine keeps some state in thread-locals: the record shape registry
//! built at startup, values a step publishes and the reactor's later engine calls read (the
//! execution identity, search path, clocks, pending diagnostics), and
//! counters and memos that later steps compare against (effect epochs,
//! remembered write scan orders, call-result forms, UUIDv7 time). When one
//! thread ran every step these were simply that thread's. With SQL workers,
//! the thread that holds the engine changes: the reactor between batches, a
//! worker during a step. [`ThreadState::leave`] moves the values out of the
//! leaving thread and [`ThreadState::enter`] moves them into the next one, so
//! each thread sees what the single SQL thread saw. Moving copies or swaps
//! fixed-size values and pointers; it never allocates.
//!
//! The engine's error text pool is installed on every SQL thread at startup
//! instead ([`ThreadInstall`]). Thread-locals a scope sets and restores
//! within one call are not carried:
//! no scope spans a handoff, which happens only between steps.

use crate::sql::{error_position, error_text, eval, exec, guc, query, toast};

/// The carried values while no thread holds them.
pub(crate) struct ThreadState {
    execution: crate::sql::ThreadCarry,
    storage: crate::storage::ThreadCarry,
    record_shapes: exec::describe::ThreadCarry,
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
    call_results: toast::call_results::ThreadCarry,
}

/// Process resources every SQL thread installs once at startup instead of
/// receiving them with the engine: the engine's error text pool.
#[derive(Clone)]
pub(crate) struct ThreadInstall {
    error_text: Option<std::sync::Arc<crate::mem::lease_pool::LeasePool>>,
}

impl ThreadInstall {
    /// The resources installed on the calling thread, which built the engine.
    pub(crate) fn capture() -> Self {
        Self {
            error_text: error_text::current_pool(),
        }
    }

    /// Installs the resources on the calling SQL worker. Startup only.
    pub(crate) fn install(self) {
        if let Some(pool) = self.error_text {
            error_text::install(pool);
        }
    }
}

// SAFETY: the raw pointers inside are record shape fields in the startup
// registry and expression addresses that remembered write scans compare as
// keys; neither points into the leaving thread's stack or thread-locals.
// A detached state is used by no
// thread, and `enter` installs it in exactly one, so moving it between
// threads hands that memory from one sole user to the next.
unsafe impl Send for ThreadState {}

impl ThreadState {
    /// Moves the calling thread's values out; the thread must not run SQL
    /// until a state enters it again.
    pub(crate) fn leave() -> Self {
        Self {
            execution: crate::sql::take_thread_carry(),
            storage: crate::storage::take_thread_carry(),
            record_shapes: exec::describe::take_thread_carry(),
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
            call_results: toast::call_results::take_thread_carry(),
        }
    }

    /// Installs these values on the calling thread.
    pub(crate) fn enter(self) {
        crate::sql::put_thread_carry(self.execution);
        crate::storage::put_thread_carry(self.storage);
        exec::describe::put_thread_carry(self.record_shapes);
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
        toast::call_results::put_thread_carry(self.call_results);
    }
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::ThreadState;
    use crate::sql::query;

    #[test]
    fn carried_state_follows_the_engine_to_another_thread() {
        let (state, expected) = std::thread::spawn(|| {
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
}
