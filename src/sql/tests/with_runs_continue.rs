//! An ordinary `WITH` query run once is read by every reader through one
//! run that pauses between rows, as PostgreSQL's `CTE Scan`s share their
//! query's plan and tuplestore, compared with PostgreSQL 18.6.

use super::compatibility_diagnostics::{diagnostics, with_engine};
use super::*;

const NOTE: &str = "CREATE FUNCTION note(int) RETURNS int LANGUAGE plpgsql AS \
                    $$ BEGIN RAISE NOTICE 'note %', $1; RETURN $1; END $$";

/// The notices and errors a statement sent, without its command tags.
fn reports(output: &[u8]) -> Vec<String> {
    diagnostics(output)
        .into_iter()
        .filter(|line| line.starts_with("NOTICE ") || line.starts_with("ERROR "))
        .collect()
}

#[test]
fn later_readers_continue_the_run_an_earlier_reader_stopped() {
    with_engine("with-runs-continue", |engine, budget| {
        for sql in [
            "CREATE TABLE t (a int)",
            "INSERT INTO t VALUES (1), (2), (3)",
            NOTE,
            "CREATE SEQUENCE q",
        ] {
            run_with(engine, budget, sql);
        }
        let cases: [(&str, &[&str], &[&str]); 5] = [
            (
                "WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 3) g) \
                 SELECT (SELECT x FROM w LIMIT 1) + (SELECT sum(x) FROM w)",
                &["7"],
                &[
                    "NOTICE 00000 note 1",
                    "NOTICE 00000 note 2",
                    "NOTICE 00000 note 3",
                ],
            ),
            // Readers at different speeds: each row runs when the first
            // reader reaches it.
            (
                "WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t) SELECT \
                 (SELECT x FROM w LIMIT 1), (SELECT x FROM w LIMIT 1 OFFSET 1)",
                &["1|2"],
                &["NOTICE 00000 note 1", "NOTICE 00000 note 2"],
            ),
            (
                "WITH w AS MATERIALIZED (SELECT nextval('q') AS x FROM t) SELECT \
                 (SELECT x FROM w LIMIT 1), (SELECT sum(x) FROM w), currval('q')",
                &["1|6|3"],
                &[],
            ),
            // A `UNION ALL` continues in the query it stopped in.
            (
                "WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t UNION ALL \
                 SELECT note(a + 10) FROM t) SELECT (SELECT x FROM w LIMIT 1), \
                 (SELECT x FROM w LIMIT 1 OFFSET 3), (SELECT count(*) FROM w)",
                &["1|11|6"],
                &[
                    "NOTICE 00000 note 1",
                    "NOTICE 00000 note 2",
                    "NOTICE 00000 note 3",
                    "NOTICE 00000 note 11",
                    "NOTICE 00000 note 12",
                    "NOTICE 00000 note 13",
                ],
            ),
            // A set operation PostgreSQL reads whole runs whole at its first
            // read.
            (
                "WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t UNION \
                 SELECT note(a) FROM t) SELECT (SELECT min(x) FROM (SELECT x FROM w \
                 LIMIT 1) l) > 0, (SELECT sum(x) FROM w)",
                &["t|6"],
                &[
                    "NOTICE 00000 note 1",
                    "NOTICE 00000 note 2",
                    "NOTICE 00000 note 3",
                    "NOTICE 00000 note 1",
                    "NOTICE 00000 note 2",
                    "NOTICE 00000 note 3",
                ],
            ),
        ];
        for (sql, rows, notices) in cases {
            let output = run_with(engine, budget, sql);
            assert_eq!(data_rows(&output), rows, "{sql}");
            assert_eq!(reports(&output), notices, "{sql}");
        }
    });
}

/// A sort runs its volatile output as each sorted row is read, which no
/// paused reader holds yet: a later reader past an earlier stop would run
/// the calls again, which is refused rather than repeated. A sort with only
/// stable output computes it all at the first read, as PostgreSQL's plan
/// does below the sort.
#[test]
fn a_rerun_that_would_repeat_routine_calls_is_refused() {
    with_engine("with-runs-refused", |engine, budget| {
        for sql in [
            "CREATE TABLE t (a int)",
            "INSERT INTO t VALUES (1), (2), (3)",
            NOTE,
            "CREATE FUNCTION snote(int) RETURNS int LANGUAGE plpgsql STABLE AS \
             $$ BEGIN RAISE NOTICE 'snote %', $1; RETURN $1; END $$",
        ] {
            run_with(engine, budget, sql);
        }
        let output = run_with(
            engine,
            budget,
            "WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t ORDER BY a DESC) \
             SELECT (SELECT x FROM w LIMIT 1), (SELECT sum(x) FROM w)",
        );
        assert_eq!(
            reports(&output),
            [
                "NOTICE 00000 note 3",
                "ERROR 0A000 WITH query \"w\" calls a volatile function and is read \
                 past the rows an earlier read of it stopped at"
            ],
            "{}",
            String::from_utf8_lossy(&output)
        );
        let output = run_with(
            engine,
            budget,
            "WITH w AS MATERIALIZED (SELECT snote(a) AS x FROM t ORDER BY a DESC) \
             SELECT (SELECT x FROM w LIMIT 1), note(10), (SELECT sum(x) FROM w)",
        );
        assert_eq!(data_rows(&output), ["3|10|6"]);
        assert_eq!(
            reports(&output),
            [
                "NOTICE 00000 snote 1",
                "NOTICE 00000 snote 2",
                "NOTICE 00000 snote 3",
                "NOTICE 00000 note 10"
            ]
        );
    });
}

/// A paused run keeps its rows in the statement's work arena; rows that do
/// not fit fail with the arena's named limit, after the notices of the rows
/// that ran.
#[test]
fn a_paused_run_that_outgrows_the_work_arena_fails_by_name() {
    let mut config = test_config("with-runs-capacity");
    config.work_arena_bytes = 1 << 20;
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    for sql in [
        "CREATE TABLE t (a int)",
        "INSERT INTO t VALUES (1), (2), (3)",
        "CREATE FUNCTION wide(int) RETURNS text LANGUAGE plpgsql AS \
         $$ BEGIN IF $1 % 100 = 0 THEN RAISE NOTICE 'wide %', $1; END IF; \
         RETURN repeat('x', 4000); END $$",
    ] {
        let output = run_with(&mut engine, &mut budget, sql);
        assert!(error_sqlstates(&output).is_empty(), "{sql}");
    }
    let output = run_with(
        &mut engine,
        &mut budget,
        "WITH w AS MATERIALIZED (SELECT wide(g) AS x FROM generate_series(1, 1000) g) \
         SELECT (SELECT length(x) FROM w LIMIT 1), (SELECT count(*) FROM w)",
    );
    // The rows fill the arena wherever the next value is kept: a kept row,
    // or the next call's arguments.
    let reports = reports(&output);
    assert!(
        reports
            .last()
            .is_some_and(|last| last.starts_with("ERROR 54000 ")),
        "{}",
        String::from_utf8_lossy(&output)
    );
    assert!(reports.len() > 1 && reports.len() <= 3, "{reports:?}");
    // The next statement's arena starts empty: the paused run is gone.
    let output = run_with(&mut engine, &mut budget, "SELECT count(*) FROM t");
    assert_eq!(data_rows(&output), ["3"]);
    drop(engine);
    std::fs::remove_dir_all(config.data_dir).unwrap();
}
