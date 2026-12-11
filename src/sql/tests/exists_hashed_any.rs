use super::*;

/// Runs `sql`, which must succeed, and returns its notices and rows.
fn run_ok(engine: &mut Engine, budget: &mut Budget, sql: &str) -> (Vec<String>, Vec<String>) {
    let output = run_with(engine, budget, sql);
    assert!(
        error_sqlstates(&output).is_empty(),
        "{sql}: {}",
        String::from_utf8_lossy(&output)
    );
    (notice_messages(&output), data_rows(&output))
}

fn setup() -> (Engine, Budget) {
    let (mut engine, mut budget) = test_engine();
    for sql in [
        "CREATE TABLE one (a int, b int)",
        "INSERT INTO one VALUES (1, 10)",
        "CREATE TABLE t (a int, b int)",
        "INSERT INTO t VALUES (1, 10), (2, 20), (3, 30), (5, 50)",
        "ANALYZE one",
        "ANALYZE t",
        "CREATE FUNCTION note(int) RETURNS int LANGUAGE plpgsql AS \
         $$ BEGIN RAISE NOTICE 'note %', $1; RETURN $1; END $$",
    ] {
        run_ok(&mut engine, &mut budget, sql);
    }
    (engine, budget)
}

const NOTES: [&str; 5] = ["note 1", "note 2", "note 3", "note 4", "note 5"];

#[test]
fn hashed_exists_reads_its_whole_input() {
    let (mut e, mut b) = setup();
    // The hashed set is read whole at its first evaluation.
    let (notices, rows) = run_ok(
        &mut e,
        &mut b,
        "WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) \
         SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a + 1) FROM one",
    );
    assert_eq!(notices, NOTES);
    assert_eq!(rows, ["1|t"]);
    // Per row, the scan stops at its first match.
    let (notices, rows) = run_ok(
        &mut e,
        &mut b,
        "WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) \
         SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a) FROM one",
    );
    assert_eq!(notices, ["note 1"]);
    assert_eq!(rows, ["1|t"]);
    // A non-equality has no hashed form.
    let (notices, _) = run_ok(
        &mut e,
        &mut b,
        "WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) \
         SELECT a, EXISTS (SELECT 1 FROM w WHERE x >= a) FROM one",
    );
    assert_eq!(notices, ["note 1"]);
}

#[test]
fn hashed_exists_is_never_null() {
    let (mut e, mut b) = setup();
    let (_, rows) = run_ok(
        &mut e,
        &mut b,
        "WITH w AS MATERIALIZED (SELECT x FROM (VALUES (1), (NULL)) v(x)) \
         SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a), \
         NOT EXISTS (SELECT 1 FROM w WHERE x = a) \
         FROM (VALUES (1), (2), (NULL)) o(a) ORDER BY a",
    );
    assert_eq!(rows, ["1|t|f", "2|f|t", "NULL|f|t"]);
}

#[test]
fn exists_bounds_stop_the_scan() {
    let (mut e, mut b) = setup();
    // `LIMIT 0` returns no row and reads nothing.
    let (notices, rows) = run_ok(
        &mut e,
        &mut b,
        "WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) \
         SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a LIMIT 0) FROM one",
    );
    assert!(notices.is_empty(), "{notices:?}");
    assert_eq!(rows, ["1|f"]);
    // `OFFSET` rows are read and passed over before the first match.
    let (notices, rows) = run_ok(
        &mut e,
        &mut b,
        "WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) \
         SELECT a, EXISTS (SELECT 1 FROM w WHERE x >= a OFFSET 1) FROM one",
    );
    assert_eq!(notices, ["note 1", "note 2"]);
    assert_eq!(rows, ["1|t"]);
    // An aggregate reads all its input before its one row.
    let (notices, rows) = run_ok(
        &mut e,
        &mut b,
        "WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) \
         SELECT a, EXISTS (SELECT max(x) FROM w WHERE x = a) FROM one",
    );
    assert_eq!(notices, NOTES);
    assert_eq!(rows, ["1|t"]);
}

#[test]
fn explain_shows_the_hashed_subplan() {
    let (mut e, mut b) = setup();
    let (_, rows) = run_ok(
        &mut e,
        &mut b,
        "EXPLAIN (COSTS OFF, VERBOSE) SELECT a, EXISTS (SELECT 1 FROM t t2 \
         WHERE (t2.a, t2.b) = (t.a, t.b)) FROM t",
    );
    assert_eq!(
        rows,
        [
            "Seq Scan on public.t",
            "  Output: t.a, (ANY ((t.a = (hashed SubPlan 2).col1) AND (t.b = (hashed SubPlan 2).col2)))",
            "  SubPlan 2",
            "    ->  Seq Scan on public.t t2",
            "          Output: t2.a, t2.b",
        ]
    );
}

#[test]
fn in_subquery_compares_with_its_column_type() {
    let (mut e, mut b) = setup();
    let (_, rows) = run_ok(&mut e, &mut b, "SELECT 1 IN (SELECT 1::numeric)");
    assert_eq!(rows, ["t"]);
    let (_, rows) = run_ok(&mut e, &mut b, "SELECT 2 = ANY (SELECT 1.5)");
    assert_eq!(rows, ["f"]);
    let (_, rows) = run_ok(
        &mut e,
        &mut b,
        "SELECT '\\x01'::bytea IN (SELECT '\\x01'::bytea)",
    );
    assert_eq!(rows, ["t"]);
}

#[test]
fn failing_gates_leave_the_scan_unrun() {
    let (mut e, mut b) = setup();
    // Only the row whose gate holds computes the WITH query.
    let (notices, rows) = run_ok(
        &mut e,
        &mut b,
        "WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) \
         SELECT a, (SELECT count(*) FROM w WHERE x <= a AND b = 20) FROM t ORDER BY a",
    );
    assert_eq!(notices, NOTES);
    assert_eq!(rows, ["1|0", "2|2", "3|0", "5|0"]);
    // A function in FROM runs only where its gate holds.
    let (notices, rows) = run_ok(
        &mut e,
        &mut b,
        "SELECT a, (SELECT count(*) FROM generate_series(1, note(3)) g \
         WHERE g < a AND b = 20) FROM t ORDER BY a",
    );
    assert_eq!(notices, ["note 3"]);
    assert_eq!(rows, ["1|0", "2|1", "3|0", "5|0"]);
    // A constant false condition runs no FROM item.
    let (notices, rows) = run_ok(
        &mut e,
        &mut b,
        "SELECT count(*) FROM generate_series(1, note(3)) WHERE false",
    );
    assert!(notices.is_empty());
    assert_eq!(rows, ["0"]);
    // A routine argument named as a column of the scan reads the column.
    for sql in [
        "CREATE FUNCTION shadowed(a int) RETURNS int LANGUAGE sql \
         AS 'SELECT a FROM t WHERE a = 2'",
        "CREATE SEQUENCE calls",
        "CREATE FUNCTION defaulted(v bigint DEFAULT nextval('calls')) RETURNS bigint \
         IMMUTABLE LANGUAGE sql AS 'SELECT v'",
    ] {
        run_ok(&mut e, &mut b, sql);
    }
    let (_, rows) = run_ok(&mut e, &mut b, "SELECT shadowed(40)");
    assert_eq!(rows, ["2"]);
    // A volatile default runs for each row, not once ahead of the scan.
    let (_, rows) = run_ok(
        &mut e,
        &mut b,
        "SELECT count(*), currval('calls') FROM t WHERE defaulted() = 2",
    );
    assert_eq!(rows, ["1|4"]);
}

#[test]
fn set_operation_subqueries_stop_where_their_reader_stops() {
    let (mut e, mut b) = setup();
    for (sql, notes, result) in [
        (
            "SELECT EXISTS (SELECT 1 UNION ALL SELECT note(2))",
            &[][..],
            "t",
        ),
        ("SELECT EXISTS (VALUES (1), (note(2)))", &[][..], "t"),
        (
            "SELECT EXISTS (SELECT 1, 2 UNION ALL SELECT 3, 4)",
            &[][..],
            "t",
        ),
        (
            "SELECT ARRAY(SELECT note(1) UNION ALL SELECT note(2) LIMIT 1)",
            &["note 1"][..],
            "{1}",
        ),
        (
            "SELECT a IN (SELECT note(a) UNION ALL SELECT note(a + 1)) FROM one",
            &["note 1"][..],
            "t",
        ),
        (
            "SELECT a <> ALL (SELECT note(g) FROM generate_series(a, 3) g) FROM one",
            &["note 1"][..],
            "f",
        ),
        (
            "SELECT NULL::int IN (SELECT note(g) FROM generate_series(a, 3) g) FROM one",
            &["note 1", "note 2", "note 3"][..],
            "NULL",
        ),
    ] {
        let (notices, rows) = run_ok(&mut e, &mut b, sql);
        assert_eq!(notices, notes, "{sql}");
        assert_eq!(rows, [result], "{sql}");
    }
    // A scalar subquery stops at its second row.
    for sql in [
        "SELECT (SELECT note(1) UNION ALL SELECT note(2) UNION ALL SELECT note(3))",
        "SELECT a, (SELECT note(g) FROM generate_series(1, 3) g) FROM one",
    ] {
        let output = run_with(&mut e, &mut b, sql);
        assert_eq!(notice_messages(&output), ["note 1", "note 2"], "{sql}");
        assert_eq!(error_sqlstates(&output), ["21000"], "{sql}");
    }
}
