//! A missing column's DETAIL and HINT where PostgreSQL's range tables reach
//! beyond the query's own FROM items: a set operation's ORDER BY sees its
//! branches as `*SELECT* n`, an `INSERT` source has its target out of reach,
//! and `ON CONFLICT DO UPDATE` searches `excluded`. Compared with
//! PostgreSQL 18.

use super::compatibility_diagnostics::{diagnostics, with_engine};
use super::*;

#[test]
fn missing_columns_explain_enclosing_range_tables_as_postgresql() {
    with_engine("missing-column-enclosing", |engine, budget| {
        for sql in [
            "CREATE TABLE ht (abc int, abe int, xyz int)",
            "CREATE TABLE hu (abc int, qqq int)",
            "CREATE UNIQUE INDEX ON ht (abc)",
        ] {
            run_with(engine, budget, sql);
        }
        for (sql, expected) in [
            (
                "SELECT abc FROM ht UNION SELECT abc FROM hu ORDER BY abd",
                "ERROR 42703 column \"abd\" does not exist @54 hint: Perhaps you meant to reference the column \"*SELECT* 1.abc\" or the column \"*SELECT* 2.abc\".",
            ),
            (
                "SELECT abc FROM ht UNION SELECT abc FROM hu UNION SELECT abc FROM hu ORDER BY ab",
                "ERROR 42703 column \"ab\" does not exist @79",
            ),
            (
                "SELECT xyz FROM ht UNION SELECT qqq FROM hu ORDER BY qqq",
                "ERROR 42703 column \"qqq\" does not exist @54 detail: There is a column named \"qqq\" in table \"*SELECT* 2\", but it cannot be referenced from this part of the query.",
            ),
            (
                "SELECT abc FROM ht UNION SELECT abc FROM hu ORDER BY abc + 1",
                "ERROR 0A000 invalid UNION/INTERSECT/EXCEPT ORDER BY clause @54 hint: Add the expression/function to every SELECT, or move the UNION into a FROM clause. detail: Only result column names can be used, not expressions or functions.",
            ),
            (
                "SELECT abc FROM ht UNION SELECT abc FROM hu ORDER BY ht.abc",
                "ERROR 42P01 missing FROM-clause entry for table \"ht\" @54",
            ),
            (
                "SELECT abc FROM ht UNION SELECT abc FROM hu ORDER BY 2",
                "ERROR 42P10 ORDER BY position 2 is not in select list @54",
            ),
            (
                "INSERT INTO ht SELECT abd FROM hu",
                "ERROR 42703 column \"abd\" does not exist @23",
            ),
            (
                "INSERT INTO ht SELECT xyz FROM hu",
                "ERROR 42703 column \"xyz\" does not exist @23 detail: There is a column named \"xyz\" in table \"ht\", but it cannot be referenced from this part of the query.",
            ),
            (
                "INSERT INTO ht (abc) SELECT ht.abc FROM hu",
                "ERROR 42P01 invalid reference to FROM-clause entry for table \"ht\" @29 detail: There is an entry for table \"ht\", but it cannot be referenced from this part of the query.",
            ),
            (
                "INSERT INTO ht (abc) VALUES (1) ON CONFLICT (abc) DO UPDATE SET abe = excluded.abd",
                "ERROR 42703 column excluded.abd does not exist @71 hint: Perhaps you meant to reference the column \"excluded.abc\" or the column \"excluded.abe\".",
            ),
            (
                "ALTER TABLE ht ALTER COLUMN abd SET DEFAULT 1",
                "ERROR 42703 column \"abd\" of relation \"ht\" does not exist",
            ),
        ] {
            let output = run_with(engine, budget, sql);
            assert_eq!(diagnostics(&output), [expected], "{sql}");
        }
    });
}

#[test]
fn exception_handlers_see_the_notes_the_client_would() {
    with_engine("missing-column-handler", |engine, budget| {
        for sql in [
            "CREATE TABLE ht (abc int, abe int, xyz int)",
            "CREATE TABLE hu (abc int, qqq int)",
            "CREATE VIEW hv AS SELECT abc, abe, xyz FROM ht",
            "CREATE VIEW hx (pqr, stu) AS SELECT abc, xyz FROM ht",
            "CREATE FUNCTION diag(query text) RETURNS text LANGUAGE plpgsql AS $$
             DECLARE detail text; hint text;
             BEGIN
               EXECUTE query;
               RETURN 'none';
             EXCEPTION WHEN OTHERS THEN
               GET STACKED DIAGNOSTICS detail = PG_EXCEPTION_DETAIL,
                 hint = PG_EXCEPTION_HINT;
               RETURN detail || '|' || hint;
             END $$",
        ] {
            run_with(engine, budget, sql);
        }
        assert_eq!(
            data_rows(&run_with(
                engine,
                budget,
                "SELECT diag('SELECT abd FROM ht');
                 SELECT diag('INSERT INTO ht SELECT xyz FROM hu');
                 SELECT diag('SELECT * FROM ht a JOIN ht b ON a.abc = b.abe WHERE xyz = 1');
                 SELECT diag('SELECT abc FROM ht UNION SELECT abd FROM hu');
                 SELECT diag('SELECT * FROM ht WHERE EXISTS (SELECT 1 FROM hu WHERE qqq = xyy)');
                 SELECT diag('INSERT INTO hv SELECT xyz FROM hu');
                 SELECT diag('INSERT INTO hx SELECT stv FROM hu');
                 SELECT diag('SELECT * FROM ht WHERE EXISTS (SELECT ht.xyz AS zzq FROM hu UNION SELECT zzz FROM hu)');
                 SELECT diag('SELECT (SELECT max(z) FROM (SELECT ht.abe AS mmm FROM hu UNION ALL SELECT mmn FROM hu) s(z)) FROM ht')"
            )),
            [
                "|Perhaps you meant to reference the column \"ht.abc\" or the column \"ht.abe\".",
                "There is a column named \"xyz\" in table \"ht\", but it cannot be referenced from this part of the query.|",
                "|",
                "|Perhaps you meant to reference the column \"hu.abc\" or the column \"*SELECT* 1.abc\".",
                "|Perhaps you meant to reference the column \"ht.xyz\".",
                "There is a column named \"xyz\" in table \"hv\", but it cannot be referenced from this part of the query.|",
                "|Perhaps you meant to reference the column \"hx.stu\".",
                // A correlated earlier branch is described with the query
                // around it.
                "|Perhaps you meant to reference the column \"*SELECT* 1.zzq\".",
                "|Perhaps you meant to reference the column \"*SELECT* 1.mmm\".",
            ]
        );
        // An error the handler does not catch keeps its notes for the client.
        let output = run_with(
            engine,
            budget,
            "DO $$ BEGIN EXECUTE 'SELECT abd FROM ht';
             EXCEPTION WHEN division_by_zero THEN NULL; END $$",
        );
        let reported = diagnostics(&output);
        assert!(
            reported[0].contains(
                "hint: Perhaps you meant to reference the column \"ht.abc\" or the column \"ht.abe\"."
            ),
            "{reported:?}"
        );
    });
}

#[test]
fn dropping_a_column_checks_every_partition_key_first() {
    with_engine("drop-column-partition-key", |engine, budget| {
        for sql in [
            "CREATE TABLE pk (a int, b int) PARTITION BY RANGE (a)",
            "CREATE TABLE pk_1 PARTITION OF pk FOR VALUES FROM (0) TO (10) PARTITION BY LIST (b)",
            "CREATE TABLE pk_11 PARTITION OF pk_1 FOR VALUES IN (1)",
        ] {
            run_with(engine, budget, sql);
        }
        assert_eq!(
            diagnostics(&run_with(engine, budget, "ALTER TABLE pk DROP COLUMN b")),
            [
                "ERROR 42P16 cannot drop column \"b\" because it is part of the partition key of relation \"pk_1\""
            ]
        );
    });
}
