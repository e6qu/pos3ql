use super::*;

/// Runs `sql` and returns its one error's SQLSTATE and message, or `None`
/// when it succeeds.
fn outcome(engine: &mut Engine, budget: &mut Budget, sql: &str) -> Option<(String, String)> {
    let output = run_with(engine, budget, sql);
    let errors = super::routine_identity_diagnostics::error_fields(&output);
    assert!(
        errors.len() <= 1,
        "{sql}: {}",
        String::from_utf8_lossy(&output)
    );
    errors
        .into_iter()
        .next()
        .map(|(state, message, detail, _)| {
            if state == "0A000" {
                assert_eq!(
                    detail.as_deref(),
                    Some(
                        "pos3ql computes index keys outside statements, where PL/pgSQL \
                         functions, data-modifying SQL functions and lastval() cannot run."
                    ),
                    "{sql}"
                );
            }
            (state, message)
        })
}

#[test]
fn index_keys_that_need_the_routine_engine_are_refused() {
    let (mut engine, mut budget) = test_engine();
    for sql in [
        "CREATE TABLE t (a int, b int)",
        "INSERT INTO t VALUES (1, 1), (2, 2)",
        "CREATE TABLE audit (v int)",
        "CREATE FUNCTION k(i int) RETURNS int LANGUAGE plpgsql IMMUTABLE \
         AS $$ BEGIN RETURN i; END $$",
        "CREATE FUNCTION p(i int) RETURNS bool LANGUAGE plpgsql IMMUTABLE \
         AS $$ BEGIN RETURN i > 0; END $$",
        "CREATE FUNCTION s(i int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT k($1)'",
        "CREATE FUNCTION w(i int) RETURNS int LANGUAGE sql IMMUTABLE \
         AS 'WITH x AS (INSERT INTO audit VALUES ($1) RETURNING v) SELECT v FROM x'",
        "CREATE FUNCTION plus(i int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1 + 1'",
        "CREATE FUNCTION kop(a int, b int) RETURNS bool LANGUAGE plpgsql IMMUTABLE \
         AS $$ BEGIN RETURN a = b; END $$",
        "CREATE OPERATOR === (LEFTARG = int, RIGHTARG = int, FUNCTION = kop)",
        "CREATE SEQUENCE seq",
        "SELECT nextval('seq')",
        "CREATE FUNCTION lv(i int) RETURNS int LANGUAGE sql IMMUTABLE \
         AS 'SELECT $1 + 0 * lastval()::int'",
        "CREATE FUNCTION nv(i int) RETURNS int LANGUAGE sql IMMUTABLE \
         AS 'SELECT $1 + 0 * nextval(''public.seq'')::int'",
    ] {
        assert_eq!(outcome(&mut engine, &mut budget, sql), None, "{sql}");
    }
    let refused = |what: &str, routine: &str| {
        Some((
            "0A000".to_string(),
            format!("index {what}s cannot call function {routine}"),
        ))
    };
    for (sql, expected) in [
        // A key, through an SQL function's body, an operator or a predicate.
        (
            "CREATE INDEX ON t (k(a))",
            refused("expression", "k(integer)"),
        ),
        (
            "CREATE INDEX ON t (s(a))",
            refused("expression", "k(integer)"),
        ),
        (
            "CREATE INDEX ON t ((a === b))",
            refused("expression", "kop(integer,integer)"),
        ),
        (
            "CREATE INDEX ON t (a) WHERE p(b)",
            refused("predicate", "p(integer)"),
        ),
        (
            "CREATE INDEX ON t (w(a))",
            refused("expression", "w(integer)"),
        ),
        // lastval() reads the session's last sequence, which a key computed
        // outside its statement does not have; nextval() is computed again
        // without effects.
        (
            "CREATE INDEX ON t (lv(a))",
            refused("expression", "lv(integer)"),
        ),
        (
            "CREATE INDEX ON t (a) WHERE lv(b) > 0",
            refused("predicate", "lv(integer)"),
        ),
        ("CREATE INDEX tn ON t (nv(a))", None),
        ("DROP INDEX tn", None),
        // Exclusion constraints alike, in CREATE TABLE and ALTER TABLE.
        (
            "CREATE TABLE e (a int, EXCLUDE USING btree (k(a) WITH =))",
            refused("expression", "k(integer)"),
        ),
        (
            "ALTER TABLE t ADD EXCLUDE USING btree (a WITH =) WHERE (p(b))",
            refused("predicate", "p(integer)"),
        ),
        // Keys that need no engine stay.
        ("CREATE INDEX tp ON t (plus(a)) WHERE plus(b) > 0", None),
        (
            "ALTER TABLE t ADD CONSTRAINT tx EXCLUDE USING btree (plus(a) WITH =) \
             WHERE (plus(b) > 0)",
            None,
        ),
        ("INSERT INTO t VALUES (3, 3)", None),
        // A routine change that would make an existing key need the engine.
        (
            "CREATE OR REPLACE FUNCTION plus(i int) RETURNS int LANGUAGE sql IMMUTABLE \
             AS 'SELECT k($1)'",
            Some((
                "0A000".to_string(),
                "index \"tp\" would call function k(integer)".to_string(),
            )),
        ),
        (
            "CREATE OR REPLACE FUNCTION plus(i int) RETURNS int LANGUAGE plpgsql IMMUTABLE \
             AS $$ BEGIN RETURN i + 1; END $$",
            Some((
                "0A000".to_string(),
                "index \"tp\" would call function plus(integer)".to_string(),
            )),
        ),
        ("DROP INDEX tp", None),
        (
            "CREATE OR REPLACE FUNCTION plus(i int) RETURNS int LANGUAGE sql IMMUTABLE \
             AS 'SELECT k($1)'",
            Some((
                "0A000".to_string(),
                "index \"tx\" would call function k(integer)".to_string(),
            )),
        ),
        ("ALTER TABLE t DROP CONSTRAINT tx", None),
        (
            "CREATE OR REPLACE FUNCTION plus(i int) RETURNS int LANGUAGE sql IMMUTABLE \
             AS 'SELECT k($1)'",
            None,
        ),
    ] {
        assert_eq!(outcome(&mut engine, &mut budget, sql), expected, "{sql}");
    }
    assert_eq!(
        outcome(&mut engine, &mut budget, "SELECT count(*) FROM audit"),
        None
    );
}
