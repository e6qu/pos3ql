//! `WITH` queries inside subqueries that read the query levels around them,
//! compared with PostgreSQL 18.6.

use super::compatibility_diagnostics::{diagnostics, with_engine};
use super::*;

#[test]
fn nested_with_queries_run_again_for_each_outer_row() {
    with_engine("correlated-with-queries", |engine, budget| {
        for sql in [
            "CREATE TABLE t (a int)",
            "INSERT INTO t VALUES (1), (2), (3)",
            "CREATE TABLE u (k int, v int)",
            "INSERT INTO u VALUES (1, 10), (2, 20), (3, 30), (3, 31)",
        ] {
            run_with(engine, budget, sql);
        }
        let cases: [(&str, &[&str]); 7] = [
            (
                "SELECT a, (WITH w AS MATERIALIZED (SELECT t.a + 1 AS x) \
                 SELECT x FROM w) FROM t ORDER BY a",
                &["1|2", "2|3", "3|4"],
            ),
            // Two readers in one subquery share one run per outer row.
            (
                "SELECT a, (WITH w AS (SELECT v FROM u WHERE k = t.a) \
                 SELECT count(*) FROM w w1, w w2) FROM t ORDER BY a",
                &["1|1", "2|1", "3|4"],
            ),
            (
                "SELECT a FROM t WHERE EXISTS (WITH w AS MATERIALIZED \
                 (SELECT v FROM u WHERE u.k = t.a) SELECT 1 FROM w WHERE v > 25) ORDER BY a",
                &["3"],
            ),
            (
                "SELECT t.a, s.x FROM t, LATERAL (WITH w AS MATERIALIZED \
                 (SELECT t.a AS x, random() AS r) SELECT x FROM w) s ORDER BY 1",
                &["1|1", "2|2", "3|3"],
            ),
            (
                "SELECT a, (WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL \
                 SELECT n + 1 FROM r WHERE n < t.a) SELECT sum(n) FROM r) FROM t ORDER BY a",
                &["1|1", "2|3", "3|6"],
            ),
            // The derived table stays in place: the query reads its name.
            (
                "SELECT a, (WITH w AS MATERIALIZED (SELECT o.a * 2 AS x) \
                 SELECT x FROM w) FROM (SELECT a FROM t) o ORDER BY a",
                &["1|2", "2|4", "3|6"],
            ),
            (
                "SELECT a, (WITH w AS MATERIALIZED (SELECT t.a AS x) SELECT \
                 (WITH w2 AS MATERIALIZED (SELECT x + t.a AS y FROM w) SELECT y FROM w2)) \
                 FROM t ORDER BY a",
                &["1|2", "2|4", "3|6"],
            ),
        ];
        for (sql, expected) in cases {
            assert_eq!(data_rows(&run_with(engine, budget, sql)), expected, "{sql}");
        }
        run_with(
            engine,
            budget,
            "UPDATE u SET v = (WITH w AS MATERIALIZED (SELECT t.a * 100 AS x FROM t \
             WHERE t.a = u.k) SELECT x FROM w)",
        );
        assert_eq!(
            data_rows(&run_with(
                engine,
                budget,
                "SELECT k, v FROM u ORDER BY k, v"
            )),
            ["1|100", "2|200", "3|300", "3|300"]
        );
    });
}

#[test]
fn nested_with_clauses_report_postgresql_errors() {
    with_engine("nested-with-errors", |engine, budget| {
        run_with(engine, budget, "CREATE TABLE u (k int)");
        let cases = [
            (
                "SELECT (WITH a AS (SELECT 1), b AS (SELECT 2), b AS (SELECT 3), \
                 a AS (SELECT 4) SELECT 1)",
                "ERROR 42712 WITH query name \"a\" specified more than once @65",
            ),
            (
                "SELECT (WITH d AS (DELETE FROM u RETURNING k) SELECT 1)",
                "ERROR 0A000 WITH clause containing a data-modifying statement must be at \
                 the top level @14",
            ),
            // The statement is analysed first, and the queries before it.
            (
                "SELECT (WITH d AS (DELETE FROM nosuch RETURNING k) SELECT 1)",
                "ERROR 42P01 relation \"nosuch\" does not exist @32",
            ),
            (
                "SELECT (WITH x AS (SELECT nosuch), d AS (DELETE FROM u RETURNING k) SELECT 1)",
                "ERROR 42703 column \"nosuch\" does not exist @27",
            ),
            (
                "SELECT (WITH w(p, q) AS (SELECT 1 AS x) SELECT p FROM w)",
                "ERROR 42P10 WITH query \"w\" has 1 columns available but 2 columns \
                 specified @14",
            ),
        ];
        for (sql, expected) in cases {
            assert_eq!(
                diagnostics(&run_with(engine, budget, sql)),
                [expected],
                "{sql}"
            );
        }
        // Nothing ran.
        assert_eq!(
            data_rows(&run_with(engine, budget, "SELECT count(*) FROM u")),
            ["0"]
        );
    });
}

#[test]
fn nested_readers_read_the_level_the_with_query_names() {
    with_engine("shadowed-with-references", |engine, budget| {
        for sql in [
            "CREATE TABLE t (a int)",
            "INSERT INTO t VALUES (1), (2)",
            "CREATE TABLE u2 (a int)",
            "INSERT INTO u2 VALUES (100), (200)",
            "CREATE TABLE ut (a text)",
            "INSERT INTO ut VALUES ('zz')",
            "CREATE FUNCTION shadowed_k(k int) RETURNS bigint LANGUAGE plpgsql AS $$ \
             DECLARE r bigint; BEGIN SELECT (WITH w AS (SELECT a + k AS x) \
             SELECT sum((SELECT x FROM w)) FROM u2) INTO r FROM t WHERE t.a = k; \
             RETURN r; END $$",
            "CREATE FUNCTION renamed_k(k int) RETURNS int LANGUAGE plpgsql AS $$ \
             DECLARE r int; BEGIN SELECT (WITH w(z) AS (SELECT t.a + k) \
             SELECT z FROM w) INTO r FROM t WHERE t.a = k; RETURN r; END $$",
        ] {
            run_with(engine, budget, sql);
        }
        // `u2.a` sits between each reader and the subquery holding the
        // `WITH` clause; the query's `a` still reads `t.a`.
        let cases: [(&str, &[&str]); 11] = [
            (
                "SELECT a, (WITH w AS (SELECT a AS x) SELECT (SELECT x FROM w) \
                 FROM u2 LIMIT 1) FROM t ORDER BY 1",
                &["1|1", "2|2"],
            ),
            (
                "SELECT a, (WITH w AS MATERIALIZED (SELECT a AS x) SELECT \
                 sum((SELECT x FROM w)) FROM u2) FROM t ORDER BY 1",
                &["1|2", "2|4"],
            ),
            (
                "SELECT a, (WITH RECURSIVE w(x) AS (SELECT a UNION ALL SELECT x + a \
                 FROM w WHERE x < 3) SELECT sum((SELECT sum(x) FROM w)) FROM u2) \
                 FROM t ORDER BY 1",
                &["1|12", "2|12"],
            ),
            (
                "SELECT a, (WITH w AS (SELECT t.a AS x) SELECT sum((SELECT x FROM w)) \
                 FROM u2 AS t) FROM t ORDER BY 1",
                &["1|2", "2|4"],
            ),
            // The reader's own column `a` does not answer the query's `a`.
            (
                "SELECT a, (WITH w AS (SELECT a AS a) SELECT sum((SELECT a FROM w)) \
                 FROM u2) FROM t ORDER BY 1",
                &["1|2", "2|4"],
            ),
            (
                "SELECT a, (WITH w AS (SELECT a AS x) SELECT count(*) FROM u2 \
                 HAVING count(*) = (SELECT x FROM w) + 1) FROM t ORDER BY 1",
                &["1|2", "2|NULL"],
            ),
            (
                "SELECT a, (WITH w AS (SELECT a AS x) SELECT sum(g) FROM u2, \
                 generate_series(1, (SELECT x FROM w)) g) FROM t ORDER BY 1",
                &["1|2", "2|6"],
            ),
            (
                "SELECT pg_typeof((WITH w AS (SELECT a AS x) SELECT (SELECT x FROM w) \
                 FROM ut)) FROM t ORDER BY 1",
                &["integer", "integer"],
            ),
            // The query's `t.a` does not make `sum` an aggregate of `t`.
            (
                "SELECT a, (WITH w AS (SELECT t.a AS x) SELECT sum((SELECT x FROM w)) \
                 FROM ut) FROM t ORDER BY 1",
                &["1|1", "2|2"],
            ),
            // A routine variable the query reads is known while it is
            // analysed, wherever its reader sits.
            ("SELECT a, shadowed_k(a) FROM t ORDER BY 1", &["1|4", "2|8"]),
            ("SELECT a, renamed_k(a) FROM t ORDER BY 1", &["1|2", "2|4"]),
        ];
        for (sql, expected) in cases {
            assert_eq!(data_rows(&run_with(engine, budget, sql)), expected, "{sql}");
        }
    });
}

#[test]
fn correlated_with_queries_run_once_per_run_of_their_subquery() {
    with_engine("correlated-with-runs", |engine, budget| {
        for sql in [
            "CREATE TABLE t (a int)",
            "INSERT INTO t VALUES (1), (2), (2)",
            "CREATE TABLE u2 (b int)",
            "INSERT INTO u2 VALUES (10), (20)",
            "CREATE SEQUENCE s",
        ] {
            run_with(engine, budget, sql);
        }
        // Every reader in one run of the subquery holding the query reads
        // one run of it; the next outer row, even with an equal value,
        // starts a new one.
        let cases: [(&str, &[&str]); 5] = [
            (
                "SELECT a, (WITH w AS MATERIALIZED (SELECT a * 0 + nextval('s') AS x) \
                 SELECT (SELECT x FROM w) * 10 + (SELECT x FROM w)) FROM t ORDER BY 1, 2",
                &["1|11", "2|22", "2|33"],
            ),
            (
                "SELECT a, (WITH w AS MATERIALIZED (SELECT a * 0 + nextval('s') AS x) \
                 SELECT (SELECT x FROM w) * 10 + (SELECT (SELECT x FROM w) FROM u2 LIMIT 1)) \
                 FROM t ORDER BY 1, 2",
                &["1|44", "2|55", "2|66"],
            ),
            (
                "SELECT a, (d.p = d.q)::int FROM t, LATERAL (WITH w AS MATERIALIZED \
                 (SELECT a + random() AS x) SELECT (SELECT x FROM w) AS p, \
                 (SELECT x FROM w) AS q) d ORDER BY 1",
                &["1|1", "2|1", "2|1"],
            ),
            (
                "SELECT a, (WITH RECURSIVE w(x) AS (SELECT a * 0 + nextval('s') \
                 UNION ALL SELECT x + 1 FROM w WHERE x < 8) \
                 SELECT (SELECT min(x) FROM w) * 10 + (SELECT count(*) FROM w)) \
                 FROM t ORDER BY 1, 2",
                &["1|72", "2|81", "2|91"],
            ),
            ("SELECT nextval('s')", &["10"]),
        ];
        for (sql, expected) in cases {
            assert_eq!(data_rows(&run_with(engine, budget, sql)), expected, "{sql}");
        }
    });
}

/// `EXPLAIN` of subqueries holding `WITH` queries that read the levels
/// around them, at any depth: each query is described with those levels'
/// columns. A recursive query in a subplan prints PostgreSQL's nodes; the
/// relation names it repeats are numbered per query level.
#[test]
fn explain_describes_correlated_with_queries_with_their_levels() {
    with_engine("explain-correlated-with", |engine, budget| {
        for sql in [
            "CREATE TABLE t (a int)",
            "INSERT INTO t VALUES (1), (2)",
            "CREATE TABLE u2 (b int)",
            "INSERT INTO u2 VALUES (10), (20)",
        ] {
            run_with(engine, budget, sql);
        }
        for sql in [
            "EXPLAIN (COSTS OFF) SELECT a, (WITH RECURSIVE w(x) AS (SELECT a \
             UNION ALL SELECT x + 1 FROM w WHERE x < 3) SELECT sum(x) FROM w) FROM t",
            "EXPLAIN (COSTS OFF) SELECT a, (WITH RECURSIVE w AS (SELECT a AS x \
             UNION ALL SELECT x + 1 FROM w WHERE x < 3) SELECT sum(x) FROM w) FROM t",
            "EXPLAIN (COSTS OFF) SELECT a, (SELECT (WITH RECURSIVE w(x) AS \
             (SELECT a + b UNION ALL SELECT x + 1 FROM w WHERE x < 25) \
             SELECT count(*) FROM w) FROM u2 LIMIT 1) FROM t",
            "EXPLAIN (COSTS OFF) SELECT a FROM t WHERE EXISTS (WITH RECURSIVE w(x) AS \
             (SELECT a UNION ALL SELECT x + 1 FROM w WHERE x < 3) SELECT 1 FROM w WHERE x = 3)",
            "EXPLAIN (COSTS OFF, VERBOSE) SELECT a, (WITH RECURSIVE w(x) AS (SELECT a \
             UNION ALL SELECT x + 1 FROM w WHERE x < 3) SELECT sum(x) FROM w) FROM t",
        ] {
            let plan = data_rows(&run_with(engine, budget, sql));
            assert!(
                plan.iter().any(|line| line.contains("Recursive Union"))
                    && plan.iter().any(|line| line.contains("WorkTable Scan on w")),
                "{sql}: {plan:?}"
            );
        }
    });
}
