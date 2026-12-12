//! When a materialized `WITH` query and an `IN`, `ANY` or `ALL` subquery with
//! effects run, compared with PostgreSQL 18.6: where evaluation first reaches
//! them, once per statement unless correlated.

use super::compatibility_diagnostics::with_engine;
use super::*;

fn calls(engine: &mut Engine, budget: &mut Budget, sql: &str) -> Vec<String> {
    run_with(engine, budget, "TRUNCATE calls");
    run_with(engine, budget, sql);
    data_rows(&run_with(
        engine,
        budget,
        "SELECT what FROM calls ORDER BY n",
    ))
}

#[test]
fn with_queries_and_quantified_subqueries_run_where_first_reached() {
    with_engine("evaluation-timing", |engine, budget| {
        for sql in [
            "CREATE SEQUENCE call_order",
            "CREATE TABLE calls (n int, what text)",
            "CREATE FUNCTION note(t text) RETURNS int LANGUAGE plpgsql VOLATILE AS \
             $$ BEGIN INSERT INTO calls VALUES (nextval('call_order'), t); RETURN 1; END $$",
        ] {
            run_with(engine, budget, sql);
        }
        assert_eq!(
            calls(
                engine,
                budget,
                "WITH c AS MATERIALIZED (SELECT note('cte') a) \
                 SELECT note('main'), (SELECT a FROM c)",
            ),
            ["main", "cte"]
        );
        // A WITH query nothing reads never runs, nor fails.
        assert!(
            calls(
                engine,
                budget,
                "WITH c AS MATERIALIZED (SELECT note('cte') a) \
                 SELECT 1 FROM generate_series(1, 0) g WHERE g IN (SELECT a FROM c)",
            )
            .is_empty()
        );
        assert_eq!(
            data_rows(&run_with(
                engine,
                budget,
                "WITH c AS MATERIALIZED (SELECT 1 / 0 a) SELECT 1 WHERE false AND 1 IN (SELECT a FROM c)",
            )),
            Vec::<String>::new()
        );
        assert!(
            calls(
                engine,
                budget,
                "SELECT CASE WHEN false THEN 1 IN (SELECT note('in')) ELSE true END",
            )
            .is_empty()
        );
        assert_eq!(
            calls(
                engine,
                budget,
                "SELECT note('first') = 1 AND 1 IN (SELECT note('second'))",
            ),
            ["first", "second"]
        );
        // An uncorrelated list runs once; a correlated one once per row.
        assert_eq!(
            calls(
                engine,
                budget,
                "SELECT x = ANY (SELECT note('any') + g FROM generate_series(0, 2) g) \
                 FROM generate_series(1, 3) x",
            ),
            ["any", "any", "any"]
        );
        assert_eq!(
            calls(
                engine,
                budget,
                "SELECT x IN (SELECT note('in' || x)) FROM generate_series(1, 3) x",
            ),
            ["in1", "in2", "in3"]
        );
    });
}

/// A `WITH` query an `INSERT` reads twice runs once, each row computed when
/// its first reader pulls it, so a volatile call sees the rows written
/// before it, while a non-volatile SQL function reads under the statement's
/// snapshot, as PostgreSQL 18 runs them.
#[test]
fn with_queries_an_insert_reads_twice_run_between_written_rows() {
    with_engine("with-driven-writes", |engine, budget| {
        for sql in [
            "CREATE TABLE s (k int)",
            "INSERT INTO s VALUES (1), (2), (3)",
            "CREATE TABLE t (n int)",
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql VOLATILE AS \
             $$ SELECT count(*)::int FROM t $$",
            "CREATE FUNCTION fs() RETURNS int LANGUAGE sql STABLE AS \
             $$ SELECT count(*)::int FROM t $$",
        ] {
            run_with(engine, budget, sql);
        }
        let inserted = |engine: &mut Engine, budget: &mut Budget, call: &str| {
            run_with(engine, budget, "TRUNCATE t");
            run_with(
                engine,
                budget,
                &format!(
                    "WITH c AS (SELECT {call}() AS n FROM s) \
                     INSERT INTO t SELECT n FROM c UNION ALL SELECT count(*) FROM c"
                ),
            );
            data_rows(&run_with(engine, budget, "SELECT n FROM t ORDER BY n"))
        };
        assert_eq!(inserted(engine, budget, "f"), ["0", "1", "2", "3"]);
        // A sorted later reader sorts the rows the first one computed.
        run_with(engine, budget, "TRUNCATE t");
        run_with(
            engine,
            budget,
            "WITH c AS (SELECT f() AS n FROM s) \
             INSERT INTO t SELECT n FROM c UNION ALL (SELECT n + 10 FROM c ORDER BY 1 DESC)",
        );
        assert_eq!(
            data_rows(&run_with(engine, budget, "SELECT n FROM t ORDER BY n")),
            ["0", "1", "2", "10", "11", "12"]
        );
        assert_eq!(inserted(engine, budget, "fs"), ["0", "0", "0", "3"]);
        run_with(engine, budget, "CREATE TABLE r (n int)");
        run_with(
            engine,
            budget,
            "CREATE RULE r_log AS ON INSERT TO r DO ALSO INSERT INTO t VALUES (NEW.n)",
        );
        assert_eq!(
            super::aggregate_levels::error_message(&run_with(
                engine,
                budget,
                "WITH c AS (SELECT 1 AS n) INSERT INTO r SELECT n FROM c",
            ))
            .as_deref(),
            Some(
                "0A000: WITH cannot be used in a query that is rewritten by rules \
                 into multiple queries"
            )
        );
    });
}

/// A PL/pgSQL body's `INSERT` reading a data-modifying `WITH` query writes
/// each row after the query's step that returned it, as at top level: the
/// step opens while the body's row holds the statement arena.
#[test]
fn routine_writes_drive_their_with_query_steps() {
    with_engine("routine-driven-writes", |engine, budget| {
        for sql in [
            "CREATE TABLE s (k int)",
            "INSERT INTO s VALUES (1), (2), (3)",
            "CREATE TABLE t (n int)",
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql VOLATILE AS \
             $$ SELECT count(*)::int FROM t $$",
            "CREATE FUNCTION body() RETURNS void LANGUAGE plpgsql AS $$BEGIN \
             WITH w AS (INSERT INTO t SELECT f() FROM s RETURNING n) \
             INSERT INTO t SELECT n + 10 FROM w; END$$",
        ] {
            run_with(engine, budget, sql);
        }
        let output = run_with(engine, budget, "SELECT body()");
        assert!(
            error_sqlstates(&output).is_empty(),
            "{}",
            String::from_utf8_lossy(&output)
        );
        assert_eq!(
            data_rows(&run_with(engine, budget, "SELECT n FROM t ORDER BY n")),
            ["0", "2", "4", "10", "12", "14"]
        );
    });
}
