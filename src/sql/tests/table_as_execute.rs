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

const ANALYZE: &str = "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) ";

#[test]
fn explain_analyze_create_table_as_execute_of_a_write_runs_it() {
    let (mut session, mut engine) = setup("explain-writes");
    session.success_script(
        &mut engine,
        "PREPARE plain(int) AS INSERT INTO src VALUES ($1, 'p');
PREPARE upd AS UPDATE src SET b = b || '!' WHERE a < 3 RETURNING a, b AS label;
PREPARE mrg AS MERGE INTO src USING (VALUES (1), (7)) v(k) ON src.a = v.k \
WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN INSERT VALUES (k, 'm') \
RETURNING merge_action(), src.*;",
        true,
    );
    // Without RETURNING the write runs and no table is created.
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            &format!("{ANALYZE}CREATE TABLE w1 AS EXECUTE plain(5)")
        ),
        [
            "Insert on src (actual rows=0.00 loops=1)",
            "  ->  Result (actual rows=1.00 loops=1)"
        ]
    );
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "SELECT count(*), to_regclass('w1') IS NULL FROM src"
        ),
        ["4|t"]
    );
    // The RETURNING rows fill the table.
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            &format!("{ANALYZE}CREATE TABLE w2 (x) AS EXECUTE upd")
        ),
        [
            "Update on src (actual rows=2.00 loops=1)",
            "  ->  Seq Scan on src (actual rows=2.00 loops=1)",
            "        Filter: (a < 3)",
            "        Rows Removed by Filter: 2"
        ]
    );
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT * FROM w2 ORDER BY x"),
        ["1|one!", "2|two!"]
    );
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            &format!("{ANALYZE}CREATE TABLE w3 AS EXECUTE mrg")
        )[..2],
        [
            "Merge on src (actual rows=2.00 loops=1)",
            "  Tuples: inserted=1 deleted=1"
        ]
    );
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT * FROM w3 ORDER BY a"),
        ["DELETE|1|one!", "INSERT|7|m"]
    );
    // WITH NO DATA runs nothing and creates the empty table.
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            &format!("{ANALYZE}CREATE TABLE w4 AS EXECUTE ins(8) WITH NO DATA")
        ),
        [
            "Insert on src (never executed)",
            "  ->  Result (never executed)"
        ]
    );
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT count(*) FROM w4"),
        ["0"]
    );
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT a, b FROM src ORDER BY a"),
        ["2|two!", "3|three", "5|p", "7|m"]
    );
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            &format!(
                "{ANALYZE}CREATE TABLE c2 AS WITH w AS \
                 (INSERT INTO src VALUES (1001, 'y') RETURNING a) SELECT * FROM w"
            )
        )[..1],
        ["CTE Scan on w (actual rows=1.00 loops=1)"]
    );
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT * FROM c2"),
        ["1001"]
    );
}

#[test]
fn create_table_as_runs_data_modifying_with_queries() {
    let (mut session, mut engine) = setup("dml-with");
    session.success(
        &mut engine,
        "PREPARE cte AS WITH w AS (INSERT INTO src VALUES (20, 'c') RETURNING a) \
         SELECT a * 2 AS d FROM w",
        true,
    );
    let created = session.success(&mut engine, "CREATE TABLE w5 AS EXECUTE cte", true);
    assert_eq!(command_tags(&created), ["SELECT 1"]);
    assert_eq!(rows(&mut session, &mut engine, "SELECT * FROM w5"), ["40"]);
    let created = session.success(
        &mut engine,
        "CREATE TABLE c1 AS WITH w AS (INSERT INTO src VALUES (1000, 'x') RETURNING a) \
         SELECT * FROM w",
        true,
    );
    assert_eq!(command_tags(&created), ["SELECT 1"]);
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT * FROM c1"),
        ["1000"]
    );
    // A write the query does not read still runs.
    session.success(
        &mut engine,
        "CREATE TABLE c6 AS WITH w AS (INSERT INTO src VALUES (30, 'u')) SELECT 1 AS one",
        true,
    );
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "SELECT a FROM src WHERE a >= 20 ORDER BY a"
        ),
        ["20", "30", "1000"]
    );
    assert_eq!(
        error(
            &mut session,
            &mut engine,
            "CREATE MATERIALIZED VIEW mv AS WITH w AS \
             (INSERT INTO src VALUES (21, 'c') RETURNING a) SELECT * FROM w"
        ),
        "0A000: materialized views must not use data-modifying statements in WITH"
    );
}

#[test]
fn queries_analysed_without_parameters_reject_them() {
    let (mut session, mut engine) = setup("no-parameters");
    for (sql, position) in [
        ("CREATE VIEW v0 AS SELECT $1 AS v", 26),
        ("CREATE TABLE t0 AS SELECT $1 AS v", 27),
        ("CREATE MATERIALIZED VIEW m0 AS SELECT $1 AS v", 39),
    ] {
        assert_eq!(
            super::compatibility_diagnostics::diagnostics(&session.execute(&mut engine, sql, true)),
            [format!("ERROR 42P02 there is no parameter $1 @{position}")],
            "{sql}"
        );
    }
    for (sql, expected) in [
        (
            "DO $$ BEGIN EXECUTE 'CREATE VIEW v1 AS SELECT $1 AS v' USING 1; END $$",
            "42P02: there is no parameter $1",
        ),
        (
            "DO $$ BEGIN EXECUTE 'CREATE MATERIALIZED VIEW m1 AS SELECT $1 AS v' USING 1; END $$",
            "0A000: materialized views may not be defined using bound parameters",
        ),
    ] {
        assert_eq!(error(&mut session, &mut engine, sql), expected, "{sql}");
    }
}

#[test]
fn plpgsql_runs_create_table_as_and_counts_its_rows() {
    let (mut session, mut engine) = setup("plpgsql");
    let counted = session.success(
        &mut engine,
        "DO $$ DECLARE n bigint; BEGIN \
         EXECUTE 'CREATE TABLE r1 AS SELECT g FROM generate_series(1, 4) g'; \
         GET DIAGNOSTICS n = ROW_COUNT; RAISE NOTICE 'ctas %', n; \
         EXECUTE 'CREATE MATERIALIZED VIEW r2 AS SELECT g FROM generate_series(1, 5) g'; \
         GET DIAGNOSTICS n = ROW_COUNT; RAISE NOTICE 'mv %', n; \
         EXECUTE 'REFRESH MATERIALIZED VIEW r2'; \
         GET DIAGNOSTICS n = ROW_COUNT; RAISE NOTICE 'refresh %', n; \
         EXECUTE 'CREATE TABLE r3 AS SELECT 1 WITH NO DATA'; \
         GET DIAGNOSTICS n = ROW_COUNT; RAISE NOTICE 'nodata %', n; \
         CREATE TABLE r4 AS SELECT g FROM generate_series(1, 6) g; \
         GET DIAGNOSTICS n = ROW_COUNT; RAISE NOTICE 'static %', n; \
         EXECUTE 'CREATE TABLE p1 AS EXECUTE q(1)'; \
         GET DIAGNOSTICS n = ROW_COUNT; RAISE NOTICE 'execute %', n; END $$",
        true,
    );
    assert_eq!(
        notice_messages(&counted),
        [
            "ctas 4",
            "mv 5",
            "refresh 0",
            "nodata 0",
            "static 6",
            "execute 3"
        ]
    );
    let skipped = session.success(
        &mut engine,
        "DO $$ BEGIN EXECUTE 'CREATE TABLE IF NOT EXISTS p1 AS EXECUTE q(1)'; END $$",
        true,
    );
    assert_eq!(
        notice_messages(&skipped),
        ["relation \"p1\" already exists, skipping"]
    );
}

#[test]
fn plpgsql_create_table_as_takes_using_values() {
    let (mut session, mut engine) = setup("plpgsql-using");
    // USING values are not the parameters of EXECUTE's arguments.
    session.success(
        &mut engine,
        "DO $$ BEGIN EXECUTE 'CREATE TABLE p2 AS EXECUTE q(2)' USING 3; \
         EXECUTE 'CREATE TABLE z2 AS SELECT $1 AS v' USING 1; \
         EXECUTE 'CREATE TABLE z4 AS SELECT $1 AS v WITH NO DATA' USING 1; END $$",
        true,
    );
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "SELECT (SELECT count(*) FROM p2), (SELECT v FROM z2), (SELECT count(*) FROM z4)"
        ),
        ["2|1|0"]
    );
    for (sql, expected) in [
        (
            "DO $$ BEGIN EXECUTE 'CREATE TABLE p3 AS EXECUTE ins(9)'; END $$",
            "42809: prepared statement is not a SELECT",
        ),
        (
            "DO $$ BEGIN EXECUTE 'CREATE TABLE p3 AS EXECUTE nosuch'; END $$",
            "26000: prepared statement \"nosuch\" does not exist",
        ),
        (
            "DO $$ BEGIN EXECUTE 'CREATE TABLE p3 AS EXECUTE q($1)' USING 3; END $$",
            "42P02: there is no parameter $1",
        ),
    ] {
        assert_eq!(error(&mut session, &mut engine, sql), expected, "{sql}");
    }
}

#[test]
fn explain_analyze_create_table_as_execute_runs_rewritten_writes() {
    let (mut session, mut engine) = setup("explain-rules");
    session.success_script(
        &mut engine,
        "CREATE TABLE logt (a int);
CREATE TABLE other (a int, b text);
CREATE RULE also AS ON INSERT TO src DO ALSO INSERT INTO logt VALUES (NEW.a);
PREPARE ins7(int) AS INSERT INTO src VALUES ($1, 'ins') RETURNING a;
CREATE VIEW v AS SELECT a, b FROM other;
CREATE RULE inst AS ON INSERT TO v DO INSTEAD \
INSERT INTO other VALUES (NEW.a, NEW.b || '!') RETURNING other.a, other.b;
PREPARE vins(int) AS INSERT INTO v VALUES ($1, 'v') RETURNING a, b;
CREATE RULE nothing AS ON UPDATE TO src DO INSTEAD NOTHING;
PREPARE upd AS UPDATE src SET b = 'x' RETURNING a;",
        true,
    );
    // The query returning the rows counts them; the rule's query runs too.
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            &format!("{ANALYZE}CREATE TABLE r1 AS EXECUTE ins7(7)")
        ),
        [
            "Insert on src (actual rows=1.00 loops=1)",
            "  ->  Result (actual rows=1.00 loops=1)",
            "",
            "Insert on logt (actual rows=0.00 loops=1)",
            "  ->  Result (actual rows=1.00 loops=1)"
        ]
    );
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "SELECT (SELECT a FROM r1), (SELECT a FROM logt)"
        ),
        ["7|7"]
    );
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            &format!("{ANALYZE}INSERT INTO src VALUES (9, 'n') RETURNING a")
        )[0],
        "Insert on src (actual rows=1.00 loops=1)"
    );
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            &format!("{ANALYZE}CREATE TABLE r2 AS EXECUTE vins(8)")
        ),
        [
            "Insert on other (actual rows=1.00 loops=1)",
            "  ->  Result (actual rows=1.00 loops=1)"
        ]
    );
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT * FROM r2"),
        ["8|v!"]
    );
    assert_eq!(
        error(
            &mut session,
            &mut engine,
            &format!("{ANALYZE}CREATE TABLE r3 AS EXECUTE upd")
        ),
        "0A000: cannot perform UPDATE RETURNING on relation \"src\""
    );
}

#[test]
fn routine_create_table_as_reads_routine_parameters() {
    let (mut session, mut engine) = setup("routine-parameters");
    session.success_script(
        &mut engine,
        "CREATE FUNCTION pf(x int) RETURNS bigint LANGUAGE plpgsql AS $$ \
DECLARE n bigint; BEGIN CREATE TABLE pft AS SELECT $1 AS v, x AS w; \
GET DIAGNOSTICS n = ROW_COUNT; RETURN n; END $$;
CREATE FUNCTION sf(int) RETURNS void LANGUAGE sql AS 'CREATE TABLE sft AS SELECT $1 AS v';",
        true,
    );
    assert_eq!(rows(&mut session, &mut engine, "SELECT pf(5)"), ["1"]);
    assert_eq!(
        rows(&mut session, &mut engine, "SELECT * FROM pft"),
        ["5|5"]
    );
    session.success(&mut engine, "SELECT sf(6)", true);
    assert_eq!(rows(&mut session, &mut engine, "SELECT * FROM sft"), ["6"]);
    // Variables keep their types; a `$n` past the routine's parameters, and
    // a materialized view reading a variable, fail as in PostgreSQL.
    session.success_script(
        &mut engine,
        "CREATE FUNCTION pf4(x int) RETURNS void LANGUAGE plpgsql AS $$ \
DECLARE t text := 'hi'; BEGIN CREATE TABLE pf4t AS SELECT t, x + 1 AS y; END $$;
CREATE FUNCTION pf3(x int) RETURNS void LANGUAGE plpgsql AS $$ \
BEGIN CREATE TABLE pf3t AS SELECT $2 AS v; END $$;
CREATE FUNCTION mf(x int) RETURNS void LANGUAGE plpgsql AS $$ \
BEGIN CREATE MATERIALIZED VIEW mfv AS SELECT x AS v; END $$;
CREATE FUNCTION mf2(x int) RETURNS void LANGUAGE plpgsql AS $$ \
BEGIN CREATE MATERIALIZED VIEW mfv2 AS SELECT 1 AS v; END $$;",
        true,
    );
    session.success(&mut engine, "SELECT pf4(1)", true);
    assert_eq!(
        rows(
            &mut session,
            &mut engine,
            "SELECT t, y, pg_typeof(t), pg_typeof(y) FROM pf4t"
        ),
        ["hi|2|text|integer"]
    );
    assert_eq!(
        error(&mut session, &mut engine, "SELECT pf3(1)"),
        "42P02: there is no parameter $2"
    );
    assert_eq!(
        error(&mut session, &mut engine, "SELECT mf(1)"),
        "0A000: materialized views may not be defined using bound parameters"
    );
    session.success(&mut engine, "SELECT mf2(1)", true);
    assert_eq!(rows(&mut session, &mut engine, "SELECT * FROM mfv2"), ["1"]);
}
