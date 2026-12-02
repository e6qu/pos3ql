use super::*;

/// `EXPLAIN` of `MERGE` prints the join pos3ql's executor runs. Lines that
/// match PostgreSQL 18.6 were read from it (`initdb --locale=C`); the plan
/// choice is pos3ql's own. Each test names its own data directory.
fn setup(test: &str, script: &str) -> (ConfiguredTransactionSession, Engine) {
    let config = test_config(&format!("explain-merge-plans-{test}"));
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    let mut session = ConfiguredTransactionSession::new(&config, &mut budget);
    session.success_script(&mut engine, script, true);
    (session, engine)
}

const TABLES: &str = "CREATE TABLE mt (a int, b int);
CREATE TABLE ms (a int, b int);
INSERT INTO mt SELECT g, g FROM generate_series(1, 100) g;
INSERT INTO ms SELECT g, g FROM generate_series(1, 50) g;
ANALYZE mt;
ANALYZE ms;";

fn explain(
    session: &mut ConfiguredTransactionSession,
    engine: &mut Engine,
    statement: &str,
) -> Vec<String> {
    data_rows(&session.success(engine, &format!("EXPLAIN (COSTS OFF) {statement}"), true))
}

#[test]
fn merge_into_views_prints_the_base_table_or_the_view_query() {
    let (mut session, mut engine) = setup(
        "views",
        &format!(
            "{TABLES}
CREATE VIEW mv AS SELECT * FROM mt WHERE a > 0;
CREATE VIEW tv AS SELECT a, b FROM mt WHERE b > 0 UNION ALL SELECT 1, 2;
CREATE FUNCTION tvf() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
CREATE TRIGGER tvt INSTEAD OF INSERT OR UPDATE OR DELETE ON tv
  FOR EACH ROW EXECUTE FUNCTION tvf();"
        ),
    );
    // As PostgreSQL prints it: the base table under its own name, filtered
    // by the view's condition and the target's own conjunct.
    assert_eq!(
        explain(
            &mut session,
            &mut engine,
            "MERGE INTO mv t USING ms s ON t.a = s.a AND t.b > 3 \
             WHEN MATCHED THEN UPDATE SET b = s.b"
        ),
        [
            "Merge on mt",
            "  ->  Hash Join",
            "        Hash Cond: (mt.a = s.a)",
            "        ->  Seq Scan on mt",
            "              Filter: ((a > 0) AND (b > 3))",
            "        ->  Hash",
            "              ->  Seq Scan on ms s",
        ]
    );
    // The triggers' execution rescans the view's rows for each source row
    // and keeps the view's unmatched rows after the loop.
    assert_eq!(
        explain(
            &mut session,
            &mut engine,
            "MERGE INTO tv t USING ms s ON t.a = s.a WHEN NOT MATCHED BY SOURCE THEN DELETE"
        ),
        [
            "Merge on tv t",
            "  ->  Nested Loop Right Join",
            "        Join Filter: (t.a = s.a)",
            "        ->  Seq Scan on ms s",
            "        ->  Materialize",
            "              ->  Append",
            "                    ->  Seq Scan on mt",
            "                          Filter: (b > 0)",
            "                    ->  Result",
        ]
    );
}

#[test]
fn merge_sources_print_the_query_that_reads_them() {
    let (mut session, mut engine) = setup(
        "sources",
        &format!(
            "{TABLES}
CREATE TABLE mc (a int, b int);
CREATE TABLE mc1 () INHERITS (mc);"
        ),
    );
    for (statement, expected) in [
        (
            "MERGE INTO mt t USING generate_series(1, 10) s(a) ON t.a = s.a \
             WHEN MATCHED THEN DELETE",
            &[
                "Merge on mt t",
                "  ->  Nested Loop",
                "        Join Filter: (t.a = s.a)",
                "        ->  Function Scan on generate_series s",
                "        ->  Materialize",
                "              ->  Seq Scan on mt t",
            ][..],
        ),
        (
            "MERGE INTO mt t USING (SELECT a, sum(b) b FROM ms GROUP BY a) s ON t.a = s.a \
             WHEN MATCHED THEN UPDATE SET b = s.b",
            &[
                "Merge on mt t",
                "  ->  Nested Loop",
                "        Join Filter: (t.a = s.a)",
                "        ->  Subquery Scan on s",
                "              ->  HashAggregate",
                "                    Group Key: ms.a",
                "                    ->  Seq Scan on ms",
                "        ->  Materialize",
                "              ->  Seq Scan on mt t",
            ],
        ),
        (
            "MERGE INTO mt t USING mc s ON t.a = s.a WHEN MATCHED THEN UPDATE SET b = s.b",
            &[
                "Merge on mt t",
                "  ->  Nested Loop",
                "        Join Filter: (t.a = s.a)",
                "        ->  Append",
                "              ->  Seq Scan on mc s_1",
                "              ->  Seq Scan on mc1 s_2",
                "        ->  Materialize",
                "              ->  Seq Scan on mt t",
            ],
        ),
        (
            "MERGE INTO mt t USING (ms s1 JOIN ms s2 USING (a)) ON t.a = s1.a \
             WHEN MATCHED THEN UPDATE SET b = s1.b",
            &[
                "Merge on mt t",
                "  ->  Nested Loop",
                "        Join Filter: (t.a = s1.a)",
                "        ->  Hash Join",
                "              Hash Cond: (s1.a = s2.a)",
                "              ->  Seq Scan on ms s1",
                "              ->  Hash",
                "                    ->  Seq Scan on ms s2",
                "        ->  Materialize",
                "              ->  Seq Scan on mt t",
            ],
        ),
        // As PostgreSQL prints it: the list's own filter names its column
        // bare.
        (
            "MERGE INTO mt t USING (VALUES (1, 2), (3, 4)) s(a, b) ON t.a = s.a AND s.b > 2 \
             WHEN MATCHED THEN UPDATE SET b = s.b",
            &[
                "Merge on mt t",
                "  ->  Hash Join",
                "        Hash Cond: (t.a = \"*VALUES*\".column1)",
                "        ->  Seq Scan on mt t",
                "        ->  Hash",
                "              ->  Values Scan on \"*VALUES*\"",
                "                    Filter: (column2 > 2)",
            ],
        ),
    ] {
        assert_eq!(
            explain(&mut session, &mut engine, statement),
            expected,
            "{statement}"
        );
    }
}

#[test]
fn merge_targets_print_pruning_row_security_and_unmatched_rows() {
    let (mut session, mut engine) = setup(
        "targets",
        &format!(
            "{TABLES}
CREATE TABLE mp (a int, b int) PARTITION BY RANGE (a);
CREATE TABLE mp1 PARTITION OF mp FOR VALUES FROM (0) TO (50);
CREATE TABLE mp2 PARTITION OF mp FOR VALUES FROM (50) TO (200);
INSERT INTO mp SELECT g, g FROM generate_series(1, 100) g;
ANALYZE mp;
CREATE TABLE rt (a int, b int);
CREATE ROLE merge_reader;
GRANT ALL ON rt, ms TO merge_reader;
ALTER TABLE rt ENABLE ROW LEVEL SECURITY;
CREATE POLICY rtp ON rt USING (b < 5);"
        ),
    );
    for (statement, expected) in [
        (
            "MERGE INTO ONLY mp t USING ms s ON t.a = s.a \
             WHEN NOT MATCHED THEN INSERT VALUES (s.a, s.b)",
            &[
                "Merge on mp t",
                "  ->  Hash Left Join",
                "        Hash Cond: (s.a = t.a)",
                "        ->  Seq Scan on ms s",
                "        ->  Hash",
                "              ->  Result",
                "                    One-Time Filter: false",
            ][..],
        ),
        (
            "MERGE INTO mp t USING ms s ON t.a = s.a AND t.a < 10 WHEN MATCHED THEN DELETE",
            &[
                "Merge on mp t",
                "  Merge on mp1 t_1",
                "  ->  Hash Join",
                "        Hash Cond: (s.a = t_1.a)",
                "        ->  Seq Scan on ms s",
                "        ->  Hash",
                "              ->  Seq Scan on mp1 t_1",
                "                    Filter: (a < 10)",
            ],
        ),
        // A nested loop over the target's rows keeps its unmatched ones.
        (
            "MERGE INTO mt t USING ms s ON t.a < s.a WHEN NOT MATCHED BY SOURCE THEN DELETE",
            &[
                "Merge on mt t",
                "  ->  Nested Loop Left Join",
                "        Join Filter: (t.a < s.a)",
                "        ->  Seq Scan on mt t",
                "        ->  Materialize",
                "              ->  Seq Scan on ms s",
            ],
        ),
    ] {
        assert_eq!(
            explain(&mut session, &mut engine, statement),
            expected,
            "{statement}"
        );
    }
    // The target's `SELECT` policies filter the rows the statement reads.
    session.success(&mut engine, "SET ROLE merge_reader", true);
    assert_eq!(
        explain(
            &mut session,
            &mut engine,
            "MERGE INTO rt t USING ms s ON t.a = s.a WHEN MATCHED THEN UPDATE SET b = s.b"
        ),
        [
            "Merge on rt t",
            "  ->  Nested Loop",
            "        Join Filter: (t.a = s.a)",
            "        ->  Seq Scan on ms s",
            "        ->  Materialize",
            "              ->  Seq Scan on rt t",
            "                    Filter: (b < 5)",
        ]
    );
}

#[test]
fn merge_into_a_foreign_member_fails_as_postgresql_plans_it() {
    let (mut session, mut engine) = setup(
        "foreign",
        "CREATE TABLE ms (a int, b int);
CREATE FOREIGN DATA WRAPPER refusing;
CREATE SERVER refusing_server FOREIGN DATA WRAPPER refusing;
CREATE TABLE fp (a int, b int) PARTITION BY RANGE (a);
CREATE TABLE fp1 PARTITION OF fp FOR VALUES FROM (0) TO (10);
CREATE FOREIGN TABLE fp2 PARTITION OF fp FOR VALUES FROM (10) TO (20)
  SERVER refusing_server;",
    );
    // PostgreSQL's planner refuses a foreign result relation.
    let output = session.execute(
        &mut engine,
        "EXPLAIN (COSTS OFF) MERGE INTO fp t USING ms s ON t.a = s.a WHEN MATCHED THEN DELETE",
        false,
    );
    assert_eq!(
        super::aggregate_levels::error_message(&output).as_deref(),
        Some("0A000: cannot execute MERGE on relation \"fp2\"")
    );
}

#[test]
fn merge_subplans_are_numbered_and_attached_as_postgresql_does() {
    let (mut session, mut engine) = setup("subplans", TABLES);
    // As PostgreSQL numbers them: `RETURNING`, `ON`, each action's values,
    // then its condition, and `ON` again for `WHEN NOT MATCHED BY SOURCE`.
    let lines = explain(
        &mut session,
        &mut engine,
        "MERGE INTO mt t USING ms s ON t.a = s.a AND t.b > (SELECT 10) \
         WHEN MATCHED AND t.b > (SELECT 11) THEN UPDATE SET b = (SELECT 12) \
         WHEN NOT MATCHED BY SOURCE THEN DELETE RETURNING (SELECT 16)",
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("InitPlan"))
            .count(),
        6,
        "{lines:#?}"
    );
    assert!(
        lines.contains(&"        Join Filter: (t.b > (InitPlan 2).col1)".to_owned()),
        "{lines:#?}"
    );
    // A correlated subquery of an action reads the target's columns, and
    // the join prints the subplan of its condition.
    assert_eq!(
        explain(
            &mut session,
            &mut engine,
            "MERGE INTO mt t USING ms s ON t.a = s.a AND s.b IN (SELECT a FROM ms) \
             WHEN MATCHED THEN UPDATE SET b = (SELECT min(a) FROM ms m WHERE m.b = t.b)"
        ),
        [
            "Merge on mt t",
            "  ->  Hash Join",
            "        Hash Cond: (t.a = s.a)",
            "        Join Filter: (ANY (s.b = (hashed SubPlan 1).col1))",
            "        ->  Seq Scan on mt t",
            "        ->  Hash",
            "              ->  Seq Scan on ms s",
            "        SubPlan 1",
            "          ->  Seq Scan on ms",
            "  SubPlan 2",
            "    ->  Aggregate",
            "          ->  Seq Scan on ms m",
            "                Filter: (b = t.b)",
        ]
    );
}

#[test]
fn explain_accepts_the_statements_postgresql_explains() {
    let (mut session, mut engine) = setup(
        "statements",
        "CREATE TABLE et (a int);
CREATE MATERIALIZED VIEW emv AS SELECT 1 AS x;
PREPARE ep AS SELECT 1;",
    );
    for (statement, expected) in [
        ("VALUES (1)", &["Result"][..]),
        ("TABLE et", &["Seq Scan on et"]),
        ("EXECUTE ep", &["Result"]),
        ("CREATE TABLE ect AS SELECT 1", &["Result"]),
        ("SELECT INTO est FROM et", &["Seq Scan on et"]),
        ("CREATE MATERIALIZED VIEW ecmv AS SELECT 1", &["Result"]),
        (
            "REFRESH MATERIALIZED VIEW emv",
            &["Utility statements have no plan structure"],
        ),
    ] {
        assert_eq!(
            explain(&mut session, &mut engine, statement),
            expected,
            "{statement}"
        );
    }
    // Without `ANALYZE` the statement creates nothing.
    let output = session.execute(&mut engine, "SELECT * FROM ect", false);
    assert_eq!(error_sqlstates(&output), ["42P01"]);
    // Any other statement leaves PostgreSQL's grammar at the token shown.
    for (statement, message) in [
        (
            "EXPLAIN CREATE TABLE x (a int)",
            "42601: syntax error at or near \"int\"",
        ),
        (
            "EXPLAIN DROP TABLE et",
            "42601: syntax error at or near \"DROP\"",
        ),
        (
            "EXPLAIN SET work_mem = '1MB'",
            "42601: syntax error at or near \"SET\"",
        ),
        (
            "EXPLAIN CREATE OR REPLACE VIEW v AS SELECT 1",
            "42601: syntax error at or near \"OR\"",
        ),
        (
            "EXPLAIN EXPLAIN SELECT 1",
            "42601: syntax error at or near \"EXPLAIN\"",
        ),
        (
            "EXPLAIN CREATE TABLE x",
            "42601: syntax error at end of input",
        ),
    ] {
        let output = session.execute(&mut engine, statement, false);
        assert_eq!(
            super::aggregate_levels::error_message(&output).as_deref(),
            Some(message),
            "{statement}"
        );
    }
}

/// An uncorrelated subquery of a write's join runs once per statement, and
/// `EXPLAIN ANALYZE` counts it in the subplan it prints. PostgreSQL 18.6
/// reports the same one loop (`loops=1`); its plans pull the `IN` up into
/// a semi join or filter the source scan, a plan choice that is its own.
#[test]
fn write_join_subqueries_run_once() {
    let (mut session, mut engine) = setup("subqueries-once", TABLES);
    let analyze = "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) ";
    for (statement, subplan) in [
        (
            "MERGE INTO mt t USING ms s ON t.a = s.a AND s.b IN (SELECT a FROM ms) \
             WHEN MATCHED THEN UPDATE SET b = s.b",
            "Seq Scan on ms (actual rows=50.00 loops=1)",
        ),
        (
            "MERGE INTO mt t USING ms s ON t.a = s.a \
             WHEN MATCHED THEN UPDATE SET b = (SELECT max(a) FROM ms)",
            "Seq Scan on ms (actual rows=50.00 loops=1)",
        ),
        (
            "UPDATE mt t SET b = s.b FROM ms s WHERE t.a = s.a AND s.b > (SELECT 3)",
            "Result (actual rows=1.00 loops=1)",
        ),
        (
            "UPDATE mt t SET b = s.b FROM ms s \
             WHERE t.a = s.a AND s.b IN (SELECT a FROM ms WHERE a < 30)",
            "Seq Scan on ms (actual rows=29.00 loops=1)",
        ),
        (
            "UPDATE mt SET b = 1 WHERE b IN (SELECT a FROM ms) OR b < 0",
            "Seq Scan on ms (actual rows=50.00 loops=1)",
        ),
    ] {
        let lines =
            data_rows(&session.success(&mut engine, &format!("{analyze}{statement}"), true));
        assert!(
            lines
                .iter()
                .any(|line| line.trim_start().trim_start_matches("->  ") == subplan),
            "{statement}: {lines:#?}"
        );
    }
}

/// A subquery in a `SELECT`'s join condition is a subplan of the node
/// that tests it, numbered before the `WHERE` condition's, as PostgreSQL
/// 18.6 prints it.
#[test]
fn join_condition_subqueries_print_where_they_are_tested() {
    let (mut session, mut engine) = setup("join-condition-subqueries", TABLES);
    assert_eq!(
        explain(
            &mut session,
            &mut engine,
            "SELECT * FROM mt t JOIN ms s ON t.a = s.a AND (s.b IN (SELECT a FROM ms) OR s.b < 0)"
        ),
        [
            "Hash Join",
            "  Hash Cond: (t.a = s.a)",
            "  ->  Seq Scan on mt t",
            "  ->  Hash",
            "        ->  Seq Scan on ms s",
            "              Filter: ((ANY (b = (hashed SubPlan 1).col1)) OR (b < 0))",
            "              SubPlan 1",
            "                ->  Seq Scan on ms",
        ]
    );
}

/// A joined write's condition reading one relation and an uncorrelated
/// subquery filters that relation's scan, and `EXPLAIN ANALYZE` counts
/// every node, as PostgreSQL 18.6 prints them.
#[test]
fn write_join_subquery_conditions_filter_their_scans() {
    let (mut session, mut engine) = setup("write-subquery-filters", TABLES);
    let analyze = "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) ";
    let mut explained = |statement: &str| {
        session.success(&mut engine, "BEGIN", true);
        let lines =
            data_rows(&session.success(&mut engine, &format!("{analyze}{statement}"), true));
        session.success(&mut engine, "ROLLBACK", true);
        lines
            .into_iter()
            .filter(|line| !line.trim_start().starts_with("Buckets:"))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        explained("UPDATE mt t SET b = s.b FROM ms s WHERE t.a = s.a AND s.b > (SELECT 3)"),
        [
            "Update on mt t (actual rows=0.00 loops=1)",
            "  InitPlan 1",
            "    ->  Result (actual rows=1.00 loops=1)",
            "  ->  Hash Join (actual rows=47.00 loops=1)",
            "        Hash Cond: (t.a = s.a)",
            "        ->  Seq Scan on mt t (actual rows=100.00 loops=1)",
            "        ->  Hash (actual rows=47.00 loops=1)",
            "              ->  Seq Scan on ms s (actual rows=47.00 loops=1)",
            "                    Filter: (b > (InitPlan 1).col1)",
            "                    Rows Removed by Filter: 3",
        ]
    );
    assert_eq!(
        explained("DELETE FROM mt t USING ms s WHERE t.a = s.a AND s.b > (SELECT 40)"),
        [
            "Delete on mt t (actual rows=0.00 loops=1)",
            "  InitPlan 1",
            "    ->  Result (actual rows=1.00 loops=1)",
            "  ->  Hash Join (actual rows=10.00 loops=1)",
            "        Hash Cond: (t.a = s.a)",
            "        ->  Seq Scan on mt t (actual rows=100.00 loops=1)",
            "        ->  Hash (actual rows=10.00 loops=1)",
            "              ->  Seq Scan on ms s (actual rows=10.00 loops=1)",
            "                    Filter: (b > (InitPlan 1).col1)",
            "                    Rows Removed by Filter: 40",
        ]
    );
    assert_eq!(
        explained("DELETE FROM mt t USING ms s WHERE t.a = s.a AND t.b < (SELECT 5) RETURNING t.a"),
        [
            "Delete on mt t (actual rows=4.00 loops=1)",
            "  InitPlan 1",
            "    ->  Result (actual rows=1.00 loops=1)",
            "  ->  Hash Join (actual rows=4.00 loops=1)",
            "        Hash Cond: (s.a = t.a)",
            "        ->  Seq Scan on ms s (actual rows=50.00 loops=1)",
            "        ->  Hash (actual rows=4.00 loops=1)",
            "              ->  Seq Scan on mt t (actual rows=4.00 loops=1)",
            "                    Filter: (b < (InitPlan 1).col1)",
            "                    Rows Removed by Filter: 96",
        ]
    );
    // PostgreSQL joins the `IN` subquery as a semi join; pos3ql's plan
    // tests it at the scan as a hashed subplan, and counts it there.
    let lines = explained(
        "UPDATE mt t SET b = s.b FROM ms s \
         WHERE t.a = s.a AND s.b IN (SELECT a FROM ms WHERE a < 30)",
    );
    for line in [
        "  ->  Hash Join (actual rows=29.00 loops=1)",
        "              ->  Seq Scan on ms s (actual rows=29.00 loops=1)",
        "                    Rows Removed by Filter: 21",
    ] {
        assert!(lines.iter().any(|held| held == line), "{line}: {lines:#?}");
    }
    session.success(
        &mut engine,
        "UPDATE mt t SET b = s.b + 1000 FROM ms s \
         WHERE t.a = s.a AND s.b > (SELECT 45) AND t.b IN (SELECT a FROM ms)",
        true,
    );
    assert_eq!(
        data_rows(&session.success(
            &mut engine,
            "SELECT a, b FROM mt WHERE b > 1000 ORDER BY a",
            true
        )),
        ["46|1046", "47|1047", "48|1048", "49|1049", "50|1050"]
    );
}

/// An InitPlan filter of one relation in a `SELECT`'s join condition or
/// `WHERE` filters that relation's scan, where `EXPLAIN` prints it, as
/// PostgreSQL 18.6 counts it.
#[test]
fn join_initplan_filters_count_at_their_scans() {
    let (mut session, mut engine) = setup("join-initplan-filters", TABLES);
    let analyze = "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) ";
    let tail = [
        "  ->  Seq Scan on mt t (actual rows=100.00 loops=1)",
        "  ->  Hash (actual rows=40.00 loops=1)",
        "        ->  Seq Scan on ms s (actual rows=40.00 loops=1)",
        "              Filter: (b > (InitPlan 1).col1)",
        "              Rows Removed by Filter: 10",
    ];
    for (statement, join) in [
        (
            "SELECT * FROM mt t JOIN ms s ON t.a = s.a AND s.b > (SELECT 10)",
            "Hash Join (actual rows=40.00 loops=1)",
        ),
        (
            "SELECT * FROM mt t LEFT JOIN ms s ON t.a = s.a AND s.b > (SELECT 10)",
            "Hash Left Join (actual rows=100.00 loops=1)",
        ),
        (
            "SELECT * FROM mt t JOIN ms s ON t.a = s.a WHERE s.b > (SELECT 10)",
            "Hash Join (actual rows=40.00 loops=1)",
        ),
    ] {
        let lines =
            data_rows(&session.success(&mut engine, &format!("{analyze}{statement}"), true))
                .into_iter()
                .filter(|line| !line.trim_start().starts_with("Buckets:"))
                .collect::<Vec<_>>();
        let mut expected = vec![
            join,
            "  Hash Cond: (t.a = s.a)",
            "  InitPlan 1",
            "    ->  Result (actual rows=1.00 loops=1)",
        ];
        expected.extend(tail);
        assert_eq!(lines, expected, "{statement}");
    }
    // The outer relation's filter counts at its scan too.
    let lines = data_rows(&session.success(
        &mut engine,
        &format!("{analyze}SELECT * FROM mt t JOIN ms s ON t.a = s.a AND t.b > (SELECT 10)"),
        true,
    ));
    assert!(
        lines.windows(3).any(|window| window
            == [
                "  ->  Seq Scan on mt t (actual rows=90.00 loops=1)",
                "        Filter: (b > (InitPlan 1).col1)",
                "        Rows Removed by Filter: 10",
            ]),
        "{lines:#?}"
    );
}
