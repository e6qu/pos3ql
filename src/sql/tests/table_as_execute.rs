use super::*;

/// `CREATE TABLE ... AS EXECUTE` and its `EXPLAIN`. Expected results, tags,
/// notices and errors were read from PostgreSQL 18.6 (`initdb --locale=C`).
fn setup(test: &str) -> (ConfiguredTransactionSession, Engine) {
    let config = test_config(&format!("table-as-execute-{test}"));
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success_script(
        &mut engine,
        "CREATE TABLE src (a int, b text);
INSERT INTO src VALUES (1, 'one'), (2, 'two'), (3, 'three');
PREPARE q(int) AS SELECT a, b FROM src WHERE a >= $1 ORDER BY a;
PREPARE q0 AS SELECT 42 AS answer, 'x'::text;
PREPARE ins(int) AS INSERT INTO src VALUES ($1, 'ins') RETURNING a;
PREPARE vals AS VALUES (1, 2), (3, 4);",
        true,
    );
    (session, engine)
}

fn error(session: &mut ConfiguredTransactionSession, engine: &mut Engine, sql: &str) -> String {
    super::aggregate_levels::error_message(&session.execute(engine, sql, true))
        .unwrap_or_else(|| panic!("{sql} succeeded"))
}

fn rows(session: &mut ConfiguredTransactionSession, engine: &mut Engine, sql: &str) -> Vec<String> {
    data_rows(&session.success(engine, sql, true))
}

#[test]
fn create_table_as_execute_fills_the_table_from_the_prepared_query() {
    let (mut session, mut engine) = setup("fills");
    let created = session.success(&mut engine, "CREATE TABLE t1 AS EXECUTE q(2)", true);
    assert_eq!(command_tags(&created), ["SELECT 2"]);
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT * FROM t1 ORDER BY a"),
        ["2|two", "3|three"]
    );
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "SELECT attname, format_type(atttypid, atttypmod) FROM pg_attribute \
             WHERE attrelid = 't1'::regclass AND attnum > 0 ORDER BY attnum"
        ),
        ["a|integer", "b|text"]
    );
    // Fewer names than columns rename the first ones; an argument is an
    // expression, and a statement without parameters ignores arguments.
    let created = session.success(&mut engine, "CREATE TABLE t3 (x) AS EXECUTE q0(1)", true);
    assert_eq!(command_tags(&created), ["SELECT 1"]);
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT x, text FROM t3"),
        ["42|x"]
    );
    session.success(&mut engine, "CREATE TABLE t4 AS EXECUTE q(1 + 1)", true);
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT a FROM t4 ORDER BY a"),
        ["2", "3"]
    );
    session.success(&mut engine, "CREATE TABLE t6 AS EXECUTE vals", true);
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "SELECT column1, column2 FROM t6 ORDER BY 1"
        ),
        ["1|2", "3|4"]
    );
    session.success(&mut engine, "CREATE UNLOGGED TABLE t7 AS EXECUTE q0", true);
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "SELECT relpersistence FROM pg_class WHERE relname = 't7'"
        ),
        ["u"]
    );
    // Each run takes the statement's cached plan, as `EXECUTE` does.
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "SELECT name, generic_plans, custom_plans FROM pg_prepared_statements \
             WHERE name IN ('q', 'q0') ORDER BY name"
        ),
        ["q|0|2", "q0|2|0"]
    );
}

#[test]
fn create_table_as_execute_with_no_data_and_existing_relations() {
    let (mut session, mut engine) = setup("no-data");
    // The prepared query runs to fetch no row: the tag is `SELECT 0`.
    let created = session.success(
        &mut engine,
        "CREATE TABLE t2 (x, y) AS EXECUTE q(1) WITH NO DATA",
        true,
    );
    assert_eq!(command_tags(&created), ["SELECT 0"]);
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT count(*) FROM t2"),
        ["0"]
    );
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "SELECT attname FROM pg_attribute WHERE attrelid = 't2'::regclass \
             AND attnum > 0 ORDER BY attnum"
        ),
        ["x", "y"]
    );
    // The relation is checked before the prepared statement is looked up.
    for sql in [
        "CREATE TABLE IF NOT EXISTS t2 AS EXECUTE q(1)",
        "CREATE TABLE IF NOT EXISTS t2 AS EXECUTE nosuch",
    ] {
        let skipped = session.success(&mut engine, sql, true);
        assert_eq!(command_tags(&skipped), ["CREATE TABLE AS"]);
        assert_eq!(
            notice_messages(&skipped),
            ["relation \"t2\" already exists, skipping"]
        );
    }
    let error = error(
        &mut session,
        &mut engine,
        "CREATE TABLE t2 AS EXECUTE nosuch",
    );
    assert_eq!(error, "42P07: relation \"t2\" already exists");
}

#[test]
fn create_table_as_execute_reports_postgresql_errors() {
    let (mut session, mut engine) = setup("errors");
    for (sql, expected) in [
        (
            "CREATE TABLE t5 AS EXECUTE nosuch",
            "26000: prepared statement \"nosuch\" does not exist",
        ),
        (
            "CREATE TABLE t5 AS EXECUTE q",
            "42601: wrong number of parameters for prepared statement \"q\"",
        ),
        (
            "CREATE TABLE t5 AS EXECUTE q(1, 2)",
            "42601: wrong number of parameters for prepared statement \"q\"",
        ),
        (
            "CREATE TABLE t5 AS EXECUTE q('abc')",
            "22P02: invalid input syntax for type integer: \"abc\"",
        ),
        (
            "CREATE TABLE t5 AS EXECUTE q((SELECT 1))",
            "0A000: cannot use subquery in EXECUTE parameter",
        ),
        (
            "CREATE TABLE t5 AS EXECUTE ins(9)",
            "42809: prepared statement is not a SELECT",
        ),
        (
            "CREATE TABLE t5 (x, y, z) AS EXECUTE q0",
            "42601: too many column names were specified",
        ),
        (
            "CREATE TABLE t5 (a, b, c) AS SELECT 1, 2",
            "42601: too many column names were specified",
        ),
        (
            "CREATE MATERIALIZED VIEW mv AS EXECUTE q0",
            "42601: syntax error at or near \"EXECUTE\"",
        ),
    ] {
        assert_eq!(error(&mut session, &mut engine, sql), expected, "{sql}");
    }
    // The rejected `INSERT` ran no row.
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT count(*) FROM src"),
        ["3"]
    );
    // A plain `CREATE TABLE AS` with fewer names renames the first columns.
    session.success(&mut engine, "CREATE TABLE fewer (a) AS SELECT 1, 2", true);
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "SELECT attname FROM pg_attribute WHERE attrelid = 'fewer'::regclass \
             AND attnum > 0 ORDER BY attnum"
        ),
        ["a", "?column?"]
    );
}

#[test]
fn explain_create_table_as_execute_prints_the_prepared_plan() {
    let (mut session, mut engine) = setup("explain");
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "EXPLAIN (COSTS OFF) CREATE TABLE t9 AS EXECUTE q(2)"
        ),
        [
            "Sort",
            "  Sort Key: a",
            "  ->  Seq Scan on src",
            "        Filter: (a >= 2)"
        ]
    );
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) \
             CREATE TABLE t9 AS EXECUTE q(2)"
        )[..2],
        ["Sort (actual rows=2.00 loops=1)", "  Sort Key: a"]
    );
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT * FROM t9 ORDER BY a"),
        ["2|two", "3|three"]
    );
    let skipped = session.success(
        &mut engine,
        "EXPLAIN (COSTS OFF) CREATE TABLE IF NOT EXISTS t9 AS EXECUTE q(2)",
        true,
    );
    assert!(data_rows(&skipped).is_empty());
    assert_eq!(
        notice_messages(&skipped),
        ["relation \"t9\" already exists, skipping"]
    );
    assert_eq!(
        error(
            &mut session,
            &mut engine,
            "EXPLAIN (COSTS OFF) CREATE TABLE t9 AS EXECUTE q(2)"
        ),
        "42P07: relation \"t9\" already exists"
    );
    assert_eq!(
        error(
            &mut session,
            &mut engine,
            "EXPLAIN (COSTS OFF) CREATE TABLE t10 AS EXECUTE nosuch"
        ),
        "26000: prepared statement \"nosuch\" does not exist"
    );
    // As PostgreSQL, plain `EXPLAIN` prints a non-SELECT statement's plan.
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "EXPLAIN (COSTS OFF) CREATE TABLE t10 AS EXECUTE ins(5)"
        ),
        ["Insert on src", "  ->  Result"]
    );
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) \
             CREATE TABLE t10 AS EXECUTE q0 WITH NO DATA"
        ),
        ["Result (never executed)"]
    );
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT count(*) FROM t10"),
        ["0"]
    );
}

#[test]
fn explain_analyze_with_no_data_runs_no_plan() {
    let (mut session, mut engine) = setup("explain-no-data");
    for (statement, expected) in [
        (
            "CREATE TABLE nd1 AS SELECT * FROM src WITH NO DATA",
            "Seq Scan on src (never executed)",
        ),
        (
            "CREATE TABLE nd2 AS SELECT 1 WITH NO DATA",
            "Result (never executed)",
        ),
        (
            "CREATE MATERIALIZED VIEW nd3 AS SELECT 1 WITH NO DATA",
            "Result (never executed)",
        ),
    ] {
        assert_eq!(
            rows(
                &mut session,
                &mut engine,
                &format!(
                    "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) {statement}"
                )
            ),
            [expected],
            "{statement}"
        );
    }
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT count(*) FROM nd1"),
        ["0"]
    );
}

#[test]
fn bare_column_labels_follow_postgresql() {
    let (mut session, mut engine) = setup("bare-labels");
    // Every keyword but PostgreSQL's AS_LABEL ones labels a column without AS.
    let labeled = session.success(
        &mut engine,
        "SELECT 1 asc, 2 desc, 3 select, 4 natural, 5 values",
        true,
    );
    assert_eq!(
        row_description_names(&labeled),
        ["asc", "desc", "select", "natural", "values"]
    );
    assert_eq!(
        error(&mut session, &mut engine, "SELECT 1 day"),
        "42601: syntax error at or near \"day\""
    );
    // WITH needs AS, so here it opens the WITH NO DATA clause.
    assert_eq!(
        command_tags(&session.success(
            &mut engine,
            "CREATE TABLE unlabeled AS SELECT 1 WITH NO DATA",
            true
        )),
        ["CREATE TABLE AS"]
    );
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "SELECT count(*), (SELECT attname FROM pg_attribute \
             WHERE attrelid = 'unlabeled'::regclass AND attnum = 1) FROM unlabeled"
        ),
        ["0|?column?"]
    );
}
