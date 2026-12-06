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
