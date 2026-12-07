//! Utility statements a routine body runs call PL/pgSQL functions as
//! top-level ones do, and fire `table_rewrite` after their checks, once per
//! rewritten table; `ALTER TABLE` checks only the constraints it adds or
//! rebuilds, and a written row's checks run in name order.

use super::*;

const SETUP: &str = "CREATE TABLE audit (n serial, x text); \
     CREATE FUNCTION g() RETURNS int LANGUAGE plpgsql AS \
       $$BEGIN INSERT INTO audit (x) VALUES ('g'); RETURN 7; END$$; \
     CREATE FUNCTION on_rewrite() RETURNS event_trigger LANGUAGE plpgsql AS \
       $$BEGIN INSERT INTO audit (x) VALUES \
         ('rewrite ' || pg_event_trigger_table_rewrite_oid()::regclass || ' ' || \
          pg_event_trigger_table_rewrite_reason()); END$$; \
     CREATE EVENT TRIGGER rewrites ON table_rewrite EXECUTE FUNCTION on_rewrite(); \
     CREATE TABLE t (a int); \
     INSERT INTO t VALUES (1), (2);";

#[test]
fn routine_utility_statements_call_plpgsql_after_their_rewrite_events() {
    let (mut engine, mut budget) = test_engine();
    run_with(&mut engine, &mut budget, SETUP);
    run_with(
        &mut engine,
        &mut budget,
        "DO $$ BEGIN ALTER TABLE t ADD COLUMN c int DEFAULT g(); END $$",
    );
    // The failing subcommand is checked before the rewrite: nothing fires.
    let failed = run_with(
        &mut engine,
        &mut budget,
        "DO $$ BEGIN EXECUTE 'ALTER TABLE t ADD COLUMN d int DEFAULT g(), \
           ALTER COLUMN missing TYPE bigint'; END $$",
    );
    let failed = String::from_utf8_lossy(&failed);
    assert!(
        failed.contains("column \"missing\" of relation \"t\" does not exist"),
        "{failed}"
    );
    let output = run_with(
        &mut engine,
        &mut budget,
        "CREATE PROCEDURE retype() LANGUAGE plpgsql AS \
           $$BEGIN ALTER TABLE t ALTER COLUMN c TYPE bigint USING c + g(); END$$; \
         CALL retype(); \
         SELECT x FROM audit ORDER BY n; \
         SELECT a, c FROM t ORDER BY a",
    );
    let text = String::from_utf8_lossy(&output);
    assert_eq!(
        data_rows(&output),
        [
            "rewrite t 2",
            "g",
            "g",
            "rewrite t 4",
            "g",
            "g",
            "1|14",
            "2|14",
        ],
        "{text}"
    );
}

#[test]
fn alter_checks_only_added_or_rebuilt_constraints_and_writes_check_by_name() {
    let (mut engine, mut budget) = test_engine();
    run_with(&mut engine, &mut budget, SETUP);
    let output = run_with(
        &mut engine,
        &mut budget,
        "TRUNCATE audit; \
         CREATE FUNCTION positive(v int, who text) RETURNS boolean LANGUAGE plpgsql AS \
           $$BEGIN INSERT INTO audit (x) VALUES (who || v); RETURN v > 0; END$$; \
         ALTER TABLE t ADD CONSTRAINT z CHECK (positive(a, 'z')); \
         DO $$ BEGIN ALTER TABLE t ADD CONSTRAINT y CHECK (positive(a, 'y')); END $$; \
         ALTER TABLE t ADD COLUMN e float8 DEFAULT random(); \
         INSERT INTO t (a) VALUES (3); \
         SELECT x FROM audit WHERE x NOT LIKE 'rewrite%' ORDER BY n",
    );
    assert_eq!(
        data_rows(&output),
        ["z1", "z2", "y1", "y2", "y3", "z3"],
        "{}",
        String::from_utf8_lossy(&output)
    );
}
