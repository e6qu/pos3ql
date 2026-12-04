//! ErrorResponse and NoticeResponse fields beyond the message, compared with
//! PostgreSQL 18.6's raw responses: detail, hint, the object fields (`s`,
//! `t`, `c`, `d`, `n`), the error context (`W`) and the internal query (`q`,
//! `p`).

use super::*;

/// Each ErrorResponse (`E`) and NoticeResponse (`N`) with every field
/// except severity, in wire order, as `code=value` joined by `|`.
fn reports(bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let tag = bytes[offset];
        let length = u32::from_be_bytes(bytes[offset + 1..offset + 5].try_into().unwrap()) as usize;
        let payload = &bytes[offset + 5..offset + 1 + length];
        if matches!(tag, b'E' | b'N') {
            let mut fields = vec![String::from(tag as char)];
            let mut rest = payload;
            while let Some((&field, remaining)) = rest.split_first() {
                if field == 0 {
                    break;
                }
                let end = remaining.iter().position(|&byte| byte == 0).unwrap();
                if !matches!(field, b'S' | b'V') {
                    fields.push(format!(
                        "{}={}",
                        field as char,
                        String::from_utf8_lossy(&remaining[..end])
                    ));
                }
                rest = &remaining[end + 1..];
            }
            out.push(fields.join("|"));
        }
        offset += 1 + length;
    }
    out
}

fn with_engine(name: &str, run: impl FnOnce(&mut Engine, &mut Budget)) {
    let mut config = test_config(name);
    config.max_routines = 16;
    let mut budget = test_engine_budget(&config, 1 << 29);
    let mut engine = Engine::new(&config, &mut budget).unwrap();
    run(&mut engine, &mut budget);
    drop(engine);
    std::fs::remove_dir_all(config.data_dir).unwrap();
}

fn assert_reports(engine: &mut Engine, budget: &mut Budget, cases: &[(&str, &[&str])]) {
    for (sql, expected) in cases {
        let output = run_with(engine, budget, sql);
        assert_eq!(reports(&output), *expected, "{sql}");
    }
}

#[test]
fn literal_conversion_notices_are_raised_once_where_written() {
    with_engine("literal-conversion-notices", |engine, budget| {
        run_with(
            engine,
            budget,
            "CREATE TABLE nq (q tsquery, a int); INSERT INTO nq VALUES ('a', 1), ('b', 2); \
             CREATE VIEW nv AS SELECT ''::tsquery AS q",
        );
        let notice = "N|C=00000|M=text-search query doesn't contain lexemes: \"\"";
        let at = |position: &str| format!("{notice}|{position}");
        let where_once = at("P=28");
        let insert_select = at("P=27");
        let before_fold = at("P=29");
        let procedural =
            at("W=PL/pgSQL function inline_code_block line 1 at PERFORM|p=8|q=SELECT ''::tsquery");
        assert_reports(
            engine,
            budget,
            &[
                // Converted once at analysis, not per row.
                ("SELECT a FROM nq WHERE q = '' ORDER BY a", &[&where_once]),
                (
                    "INSERT INTO nq (q) SELECT '' FROM generate_series(1, 2)",
                    &[&insert_select],
                ),
                // The notice precedes the folding error.
                (
                    "UPDATE nq SET a = 1/0 WHERE ''::tsquery IS NOT NULL",
                    &[&before_fold, "E|C=22012|M=division by zero"],
                ),
                // A stored view's constant was converted when it was made.
                ("SELECT * FROM nv", &[]),
                // A PL/pgSQL statement's literal is positioned in its query.
                ("DO $$ BEGIN PERFORM ''::tsquery; END $$", &[&procedural]),
            ],
        );
    });
}

#[test]
fn constraint_violations_report_postgresql_detail_and_objects() {
    with_engine("constraint-violation-fields", |engine, budget| {
        run_with(
            engine,
            budget,
            "CREATE SCHEMA vs; \
             CREATE TABLE vs.t (a int NOT NULL, b text CHECK (b <> 'x'), c int, d date, \
                 e numeric, f text[], g bool, CONSTRAINT tc UNIQUE (c, a)); \
             CREATE TABLE vs.p (id int PRIMARY KEY); \
             CREATE TABLE vs.c (pid int REFERENCES vs.p, x int); \
             INSERT INTO vs.p VALUES (1); INSERT INTO vs.c VALUES (1, 1); \
             CREATE DOMAIN vs.pos AS int CONSTRAINT pos_ok CHECK (VALUE > 0) NOT NULL; \
             CREATE TABLE vs.ex (r int4range, EXCLUDE USING gist (r WITH &&)); \
             CREATE UNIQUE INDEX ui ON vs.t (lower(b));",
        );
        assert_reports(
            engine,
            budget,
            &[
                (
                    "INSERT INTO vs.t VALUES (NULL, 'y z', 1, '2020-01-02', 1.50, '{a,\"b c\"}', true)",
                    &[
                        "E|C=23502|M=null value in column \"a\" of relation \"t\" violates not-null constraint|D=Failing row contains (null, y z, 1, 2020-01-02, 1.50, {a,\"b c\"}, t).|s=vs|t=t|c=a",
                    ],
                ),
                (
                    "INSERT INTO vs.t VALUES (NULL, repeat('é', 70), 1, NULL, NULL, NULL, NULL)",
                    &[
                        "E|C=23502|M=null value in column \"a\" of relation \"t\" violates not-null constraint|D=Failing row contains (null, éééééééééééééééééééééééééééééééé..., 1, null, null, null, null).|s=vs|t=t|c=a",
                    ],
                ),
                (
                    "INSERT INTO vs.t VALUES (1, 'x', 1, NULL, NULL, NULL, NULL)",
                    &[
                        "E|C=23514|M=new row for relation \"t\" violates check constraint \"t_b_check\"|D=Failing row contains (1, x, 1, null, null, null, null).|s=vs|t=t|n=t_b_check",
                    ],
                ),
                (
                    "INSERT INTO vs.t VALUES (1, 'y', 1, NULL, NULL, NULL, NULL)",
                    &[],
                ),
                (
                    "INSERT INTO vs.t VALUES (1, 'z', 1, NULL, NULL, NULL, NULL)",
                    &[
                        "E|C=23505|M=duplicate key value violates unique constraint \"tc\"|D=Key (c, a)=(1, 1) already exists.|s=vs|t=t|n=tc",
                    ],
                ),
                (
                    "INSERT INTO vs.t VALUES (2, 'Y', 2, NULL, NULL, NULL, NULL)",
                    &[
                        "E|C=23505|M=duplicate key value violates unique constraint \"ui\"|D=Key (lower(b))=(y) already exists.|s=vs|t=t|n=ui",
                    ],
                ),
                (
                    "INSERT INTO vs.c VALUES (5, 1)",
                    &[
                        "E|C=23503|M=insert or update on table \"c\" violates foreign key constraint \"c_pid_fkey\"|D=Key (pid)=(5) is not present in table \"p\".|s=vs|t=c|n=c_pid_fkey",
                    ],
                ),
                (
                    "DELETE FROM vs.p",
                    &[
                        "E|C=23503|M=update or delete on table \"p\" violates foreign key constraint \"c_pid_fkey\" on table \"c\"|D=Key (id)=(1) is still referenced from table \"c\".|s=vs|t=c|n=c_pid_fkey",
                    ],
                ),
                (
                    "SELECT (-1)::vs.pos",
                    &[
                        "E|C=23514|M=value for domain vs.pos violates check constraint \"pos_ok\"|s=vs|d=pos|n=pos_ok",
                    ],
                ),
                (
                    "SELECT NULL::vs.pos",
                    &["E|C=23502|M=domain vs.pos does not allow null values|s=vs|d=pos"],
                ),
                (
                    "INSERT INTO vs.ex VALUES ('[1,5)'), ('[3,7)')",
                    &[
                        "E|C=23P01|M=conflicting key value violates exclusion constraint \"ex_r_excl\"|D=Key (r)=([3,7)) conflicts with existing key (r)=([1,5)).|s=vs|t=ex|n=ex_r_excl",
                    ],
                ),
            ],
        );
    });
}

#[test]
fn raise_options_and_stacked_diagnostics_carry_object_fields() {
    with_engine("raise-object-fields", |engine, budget| {
        run_with(
            engine,
            budget,
            "CREATE TABLE rt (a int NOT NULL); \
             CREATE FUNCTION rf() RETURNS text LANGUAGE plpgsql AS $$ \
             DECLARE s text; t text; c text; d text; n text; m text; \
             BEGIN \
               BEGIN INSERT INTO rt VALUES (NULL); \
               EXCEPTION WHEN OTHERS THEN \
                 GET STACKED DIAGNOSTICS s = SCHEMA_NAME, t = TABLE_NAME, c = COLUMN_NAME, \
                   d = PG_DATATYPE_NAME, n = CONSTRAINT_NAME, m = PG_EXCEPTION_DETAIL; \
                 RETURN concat_ws('|', s, t, c, d, n, m); \
               END; \
             END $$;",
        );
        let output = run_with(engine, budget, "SELECT rf()");
        assert_eq!(
            data_rows(&output),
            ["public|rt|a|||Failing row contains (null)."]
        );
        let output = run_with(
            engine,
            budget,
            "DO $$ BEGIN RAISE NOTICE 'x' USING COLUMN = 'cc', DETAIL = 'dd'; \
             RAISE EXCEPTION USING MESSAGE = 'm', COLUMN = 'c', CONSTRAINT = 'n', \
               DATATYPE = 'd', TABLE = 't', SCHEMA = 's'; END $$",
        );
        let reports = reports(&output);
        assert_eq!(
            reports[0],
            "N|C=00000|M=x|D=dd|W=PL/pgSQL function inline_code_block line 1 at RAISE|c=cc"
        );
        assert_eq!(
            reports[1],
            "E|C=P0001|M=m|W=PL/pgSQL function inline_code_block line 1 at RAISE|s=s|t=t|c=c|d=d|n=n"
        );
    });
}

/// The PL/pgSQL and SQL function definitions the context cases call.
const CONTEXT_ROUTINES: &str = r#"CREATE TABLE t (a int)
---
INSERT INTO t VALUES (0)
---
CREATE FUNCTION f(a integer) RETURNS int LANGUAGE plpgsql AS $$
DECLARE x int;
BEGIN
  IF a = 1 THEN
    RAISE EXCEPTION 'boom %', a;
  ELSIF a = 2 THEN
    x := 1/0;
  ELSIF a = 3 THEN
    PERFORM 1/0;
  ELSIF a = 4 THEN
    EXECUTE 'SELEC 1';
  ELSIF a = 5 THEN
    EXECUTE 'SELECT 1/0';
  ELSIF a = 6 THEN
    SELECT 1/0 INTO x;
  ELSIF a = 7 THEN
    RETURN 'abc';
  ELSIF a = 8 THEN
    RAISE NOTICE 'note';
  ELSIF a = 9 THEN
    WHILE 1/(a-9) = 1 LOOP END LOOP;
  ELSIF a = 10 THEN
    FOR i IN 1..1/(a-10) LOOP END LOOP;
  ELSIF a = 11 THEN
    CASE 1/(a-11) WHEN 1 THEN NULL; END CASE;
  ELSIF a = 12 THEN
    ASSERT a = 0, 'assert msg';
  ELSIF a = 13 THEN
    RETURN 1/(a-13);
  ELSIF a = 14 THEN
    FOR x IN EXECUTE 'SELECT 1/0' LOOP END LOOP;
  ELSIF a = 15 THEN
    UPDATE t SET a = 1/(a-15);
  ELSIF a = 16 THEN
    LOOP EXIT WHEN 1/(a-16) = 1; END LOOP;
  ELSIF a = 17 THEN
    x := nocol;
  ELSIF a = 18 THEN
    EXECUTE 'SELECT nocol FROM t';
  ELSIF a = 19 THEN
    SELECT nocol INTO x FROM t;
  ELSIF a = 20 THEN
    INSERT INTO nosuch VALUES (1);
  ELSIF a = 21 THEN
    PERFORM nofunc(a);
  ELSIF a = 22 THEN
    RAISE NOTICE '%', 1/(a-22);
  ELSIF a = 23 THEN
    x := 'abc';
  ELSIF a = 24 THEN
    IF 'xyz' THEN NULL; END IF;
  END IF;
  RETURN 1;
END $$
---
CREATE FUNCTION g(a int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN
  RETURN f(a);
END $$
---
CREATE FUNCTION g2(a int) RETURNS int LANGUAGE plpgsql AS $$
DECLARE r int;
BEGIN
  SELECT f(a) INTO r;
  RETURN r;
END $$
---
CREATE FUNCTION s(a int) RETURNS int LANGUAGE sql AS $$ SELECT 1; SELECT f(a) $$
---
CREATE FUNCTION s1(a int) RETURNS int LANGUAGE sql AS $$ SELECT f(a) $$
---
CREATE FUNCTION s3(a int) RETURNS int LANGUAGE sql AS $$ SELECT 1/a $$
---
CREATE FUNCTION s4(a int) RETURNS int LANGUAGE sql AS $$ SELECT 1/a FROM t $$
---
CREATE FUNCTION nr() RETURNS int LANGUAGE plpgsql AS $$ BEGIN END $$
---
CREATE FUNCTION di(a int) RETURNS int LANGUAGE plpgsql AS $$
DECLARE
  x int := 1/a;
BEGIN
  RETURN x;
END $$
---
CREATE PROCEDURE pr(a int) LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'p%', a; END $$
---
CREATE SCHEMA other
---
CREATE FUNCTION other.of(a int, b text) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 1/a; END $$
---
CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'trig'; END $$
---
CREATE TABLE tt (a int)
---
CREATE TRIGGER tt_t BEFORE INSERT ON tt FOR EACH ROW EXECUTE FUNCTION trg()"#;

#[test]
fn procedural_errors_report_postgresql_context_and_internal_query() {
    with_engine("procedural-error-context", |engine, budget| {
        for statement in CONTEXT_ROUTINES.split("\n---\n") {
            let output = run_with(engine, budget, statement);
            assert_eq!(reports(&output), Vec::<String>::new(), "{statement}");
        }
        assert_reports(
            engine,
            budget,
            &[
                ("INSERT INTO t VALUES (0)", &[]),
                (
                    "SELECT f(1)",
                    &["E|C=P0001|M=boom 1|W=PL/pgSQL function f(integer) line 5 at RAISE"],
                ),
                (
                    "SELECT f(2)",
                    &[
                        "E|C=22012|M=division by zero|W=PL/pgSQL assignment \"x := 1/0\"\nPL/pgSQL function f(integer) line 7 at assignment",
                    ],
                ),
                (
                    "SELECT f(3)",
                    &[
                        "E|C=22012|M=division by zero|W=SQL statement \"SELECT 1/0\"\nPL/pgSQL function f(integer) line 9 at PERFORM",
                    ],
                ),
                (
                    "SELECT f(4)",
                    &[
                        "E|C=42601|M=syntax error at or near \"SELEC\"|W=PL/pgSQL function f(integer) line 11 at EXECUTE|p=1|q=SELEC 1",
                    ],
                ),
                (
                    "SELECT f(5)",
                    &[
                        "E|C=22012|M=division by zero|W=SQL statement \"SELECT 1/0\"\nPL/pgSQL function f(integer) line 13 at EXECUTE",
                    ],
                ),
                (
                    "SELECT f(6)",
                    &[
                        "E|C=22012|M=division by zero|W=SQL statement \"SELECT 1/0\"\nPL/pgSQL function f(integer) line 15 at SQL statement",
                    ],
                ),
                (
                    "SELECT f(7)",
                    &[
                        "E|C=22P02|M=invalid input syntax for type integer: \"abc\"|W=PL/pgSQL function f(integer) while casting return value to function's return type",
                    ],
                ),
                (
                    "SELECT f(8)",
                    &["N|C=00000|M=note|W=PL/pgSQL function f(integer) line 19 at RAISE"],
                ),
                (
                    "SELECT f(9)",
                    &[
                        "E|C=22012|M=division by zero|W=PL/pgSQL function f(integer) line 21 at WHILE",
                    ],
                ),
                (
                    "SELECT f(10)",
                    &[
                        "E|C=22012|M=division by zero|W=PL/pgSQL function f(integer) line 23 at FOR with integer loop variable",
                    ],
                ),
                (
                    "SELECT f(11)",
                    &[
                        "E|C=22012|M=division by zero|W=PL/pgSQL function f(integer) line 25 at CASE",
                    ],
                ),
                (
                    "SELECT f(12)",
                    &["E|C=P0004|M=assert msg|W=PL/pgSQL function f(integer) line 27 at ASSERT"],
                ),
                (
                    "SELECT f(13)",
                    &[
                        "E|C=22012|M=division by zero|W=PL/pgSQL function f(integer) line 29 at RETURN",
                    ],
                ),
                (
                    "SELECT f(14)",
                    &[
                        "E|C=22012|M=division by zero|W=SQL statement \"SELECT 1/0\"\nPL/pgSQL function f(integer) line 31 at FOR over EXECUTE statement",
                    ],
                ),
                (
                    "SELECT f(16)",
                    &[
                        "E|C=22012|M=division by zero|W=PL/pgSQL function f(integer) line 35 at EXIT",
                    ],
                ),
                (
                    "SELECT f(17)",
                    &[
                        "E|C=42703|M=column \"nocol\" does not exist|W=PL/pgSQL function f(integer) line 37 at assignment|p=6|q=x := nocol",
                    ],
                ),
                (
                    "SELECT f(18)",
                    &[
                        "E|C=42703|M=column \"nocol\" does not exist|W=PL/pgSQL function f(integer) line 39 at EXECUTE|p=8|q=SELECT nocol FROM t",
                    ],
                ),
                (
                    "SELECT f(19)",
                    &[
                        "E|C=42703|M=column \"nocol\" does not exist|W=PL/pgSQL function f(integer) line 41 at SQL statement|p=8|q=SELECT nocol        FROM t",
                    ],
                ),
                (
                    "SELECT f(20)",
                    &[
                        "E|C=42P01|M=relation \"nosuch\" does not exist|W=PL/pgSQL function f(integer) line 43 at SQL statement|p=13|q=INSERT INTO nosuch VALUES (1)",
                    ],
                ),
                (
                    "SELECT f(21)",
                    &[
                        "E|C=42883|M=function nofunc(integer) does not exist|H=No function matches the given name and argument types. You might need to add explicit type casts.|W=PL/pgSQL function f(integer) line 45 at PERFORM|p=8|q=SELECT nofunc(a)",
                    ],
                ),
                (
                    "SELECT f(22)",
                    &[
                        "E|C=22012|M=division by zero|W=PL/pgSQL function f(integer) line 47 at RAISE",
                    ],
                ),
                (
                    "SELECT f(23)",
                    &[
                        "E|C=22P02|M=invalid input syntax for type integer: \"abc\"|W=PL/pgSQL function f(integer) line 49 at assignment|p=6|q=x := 'abc'",
                    ],
                ),
                (
                    "SELECT f(24)",
                    &[
                        "E|C=22P02|M=invalid input syntax for type boolean: \"xyz\"|W=PL/pgSQL function f(integer) line 51 at IF",
                    ],
                ),
                (
                    "SELECT g(1)",
                    &[
                        "E|C=P0001|M=boom 1|W=PL/pgSQL function f(integer) line 5 at RAISE\nPL/pgSQL function g(integer) line 3 at RETURN",
                    ],
                ),
                (
                    "SELECT g2(5)",
                    &[
                        "E|C=22012|M=division by zero|W=SQL statement \"SELECT 1/0\"\nPL/pgSQL function f(integer) line 13 at EXECUTE\nSQL statement \"SELECT f(a)\"\nPL/pgSQL function g2(integer) line 4 at SQL statement",
                    ],
                ),
                (
                    "SELECT g(4)",
                    &[
                        "E|C=42601|M=syntax error at or near \"SELEC\"|W=PL/pgSQL function f(integer) line 11 at EXECUTE\nPL/pgSQL function g(integer) line 3 at RETURN|p=1|q=SELEC 1",
                    ],
                ),
                (
                    "SELECT s(2)",
                    &[
                        "E|C=22012|M=division by zero|W=PL/pgSQL assignment \"x := 1/0\"\nPL/pgSQL function f(integer) line 7 at assignment\nSQL function \"s\" statement 2",
                    ],
                ),
                (
                    "SELECT s1(2)",
                    &[
                        "E|C=22012|M=division by zero|W=PL/pgSQL assignment \"x := 1/0\"\nPL/pgSQL function f(integer) line 7 at assignment",
                    ],
                ),
                (
                    "SELECT s4(0)",
                    &["E|C=22012|M=division by zero|W=SQL function \"s4\" statement 1"],
                ),
                (
                    "SELECT nr()",
                    &[
                        "E|C=2F005|M=control reached end of function without RETURN|W=PL/pgSQL function nr()",
                    ],
                ),
                (
                    "SELECT di(0)",
                    &[
                        "E|C=22012|M=division by zero|W=PL/pgSQL function di(integer) line 3 during statement block local variable initialization",
                    ],
                ),
                (
                    "CALL pr(3)",
                    &["E|C=P0001|M=p3|W=PL/pgSQL function pr(integer) line 1 at RAISE"],
                ),
                (
                    "SELECT other.of(0, 'x')",
                    &[
                        "E|C=22012|M=division by zero|W=PL/pgSQL function other.of(integer,text) line 1 at RETURN",
                    ],
                ),
                (
                    "INSERT INTO tt VALUES (1)",
                    &["E|C=P0001|M=trig|W=PL/pgSQL function trg() line 1 at RAISE"],
                ),
                (
                    "DO $$ BEGIN RAISE EXCEPTION 'x'; END $$",
                    &["E|C=P0001|M=x|W=PL/pgSQL function inline_code_block line 1 at RAISE"],
                ),
                (
                    "DO $$\nDECLARE c text;\nBEGIN\n  GET DIAGNOSTICS c = PG_CONTEXT;\n  RAISE NOTICE '%', c;\nEND $$",
                    &[
                        "N|C=00000|M=PL/pgSQL function inline_code_block line 4 at GET DIAGNOSTICS|W=PL/pgSQL function inline_code_block line 5 at RAISE",
                    ],
                ),
                (
                    "DO $$\nDECLARE c text;\nBEGIN\n  PERFORM f(1);\nEXCEPTION WHEN OTHERS THEN\n  GET STACKED DIAGNOSTICS c = PG_EXCEPTION_CONTEXT;\n  RAISE NOTICE '[%]', c;\nEND $$",
                    &[
                        "N|C=00000|M=[PL/pgSQL function f(integer) line 5 at RAISE\nSQL statement \"SELECT f(1)\"\nPL/pgSQL function inline_code_block line 4 at PERFORM]|W=PL/pgSQL function inline_code_block line 7 at RAISE",
                    ],
                ),
                (
                    "SELECT f(a+3) FROM t",
                    &[
                        "E|C=22012|M=division by zero|W=SQL statement \"SELECT 1/0\"\nPL/pgSQL function f(integer) line 9 at PERFORM",
                    ],
                ),
            ],
        );
    });
}

/// Each response message as the client sees it: `SEVERITY SQLSTATE message`
/// with ` @position`, ` hint: ...` and ` detail: ...` when present, each
/// command tag, and each data row as `data|value|...`.
fn transcript(bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let tag = bytes[offset];
        let length = u32::from_be_bytes(bytes[offset + 1..offset + 5].try_into().unwrap()) as usize;
        let payload = &bytes[offset + 5..offset + 1 + length];
        match tag {
            b'E' | b'N' => {
                let mut fields = std::collections::BTreeMap::new();
                let mut rest = payload;
                while let Some((&field, remaining)) = rest.split_first() {
                    if field == 0 {
                        break;
                    }
                    let end = remaining.iter().position(|&byte| byte == 0).unwrap();
                    fields.insert(
                        field,
                        String::from_utf8_lossy(&remaining[..end]).into_owned(),
                    );
                    rest = &remaining[end + 1..];
                }
                let mut line = format!("{} {} {}", fields[&b'S'], fields[&b'C'], fields[&b'M']);
                for (code, label) in [(b'P', " @"), (b'H', " hint: "), (b'D', " detail: ")] {
                    if let Some(value) = fields.get(&code) {
                        line.push_str(label);
                        line.push_str(value);
                    }
                }
                out.push(line);
            }
            b'C' => out.push(String::from_utf8_lossy(&payload[..payload.len() - 1]).into_owned()),
            b'D' => {
                let columns = u16::from_be_bytes([payload[0], payload[1]]) as usize;
                let mut at = 2;
                let mut values = vec![String::from("data")];
                for _ in 0..columns {
                    let length = i32::from_be_bytes(payload[at..at + 4].try_into().unwrap());
                    at += 4;
                    if length < 0 {
                        values.push(String::from("NULL"));
                    } else {
                        let length = length as usize;
                        values
                            .push(String::from_utf8_lossy(&payload[at..at + length]).into_owned());
                        at += length;
                    }
                }
                out.push(values.join("|"));
            }
            _ => {}
        }
        offset += 1 + length;
    }
    out
}

/// Analysis PostgreSQL makes before running a statement: its order across
/// the FROM clause, types and output columns; WITH queries nothing reads;
/// constants converted to the type they are compared with; SQL function
/// bodies at `CREATE FUNCTION`; subscripted `INSERT` targets; and PL/pgSQL
/// conditions converted to boolean.
#[test]
fn statements_are_analysed_as_postgresql_analyses_them() {
    with_engine("statement-analysis-order", |engine, budget| {
        let cases: &[(&str, &[&str])] = &[
            ("CREATE TABLE e (a int)", &["CREATE TABLE"]),
            (
                "SELECT 1::numeric(5000) FROM missing",
                &["ERROR 42P01 relation \"missing\" does not exist @30"],
            ),
            (
                "SELECT 1::nosuchtype(5)",
                &["ERROR 42704 type \"nosuchtype\" does not exist @11"],
            ),
            (
                "SELECT 1::numeric(5000), nocol FROM e",
                &["ERROR 22023 NUMERIC precision 5000 must be between 1 and 1000 @11"],
            ),
            (
                "SELECT nocol, 1::numeric(5000) FROM e",
                &["ERROR 42703 column \"nocol\" does not exist @8"],
            ),
            (
                "SELECT 1::nosuch(1) FROM missing",
                &["ERROR 42P01 relation \"missing\" does not exist @26"],
            ),
            (
                "SELECT x::nosuch(1) FROM e",
                &["ERROR 42704 type \"nosuch\" does not exist @11"],
            ),
            (
                "WITH x AS (SELECT * FROM missing) SELECT 1",
                &["ERROR 42P01 relation \"missing\" does not exist @26"],
            ),
            (
                "WITH w AS (SELECT nocol FROM e) SELECT 1",
                &["ERROR 42703 column \"nocol\" does not exist @19"],
            ),
            ("WITH w AS (SELECT 1/0) SELECT 1", &["data|1", "SELECT 1"]),
            (
                "SELECT a FROM e WHERE a = 'abc'",
                &["ERROR 22P02 invalid input syntax for type integer: \"abc\" @27"],
            ),
            (
                "SELECT a FROM e WHERE 'abc' = a",
                &["ERROR 22P02 invalid input syntax for type integer: \"abc\" @23"],
            ),
            (
                "SELECT a FROM e WHERE a < 'abc'",
                &["ERROR 22P02 invalid input syntax for type integer: \"abc\" @27"],
            ),
            (
                "SELECT a FROM e WHERE a IN ('x')",
                &["ERROR 22P02 invalid input syntax for type integer: \"x\" @29"],
            ),
            (
                "SELECT a + 'x' FROM e",
                &["ERROR 22P02 invalid input syntax for type integer: \"x\" @12"],
            ),
            ("SELECT a FROM e WHERE a = '1'", &["SELECT 0"]),
            (
                "CREATE FUNCTION sf() RETURNS int LANGUAGE sql AS 'SELECT a FROM missing'",
                &["ERROR 42P01 relation \"missing\" does not exist @65"],
            ),
            (
                "CREATE FUNCTION sf2() RETURNS int LANGUAGE sql AS 'SELECT nocol FROM e'",
                &["ERROR 42703 column \"nocol\" does not exist @59"],
            ),
            (
                "CREATE FUNCTION sf4(x int) RETURNS int LANGUAGE sql AS $$ INSERT INTO nosuch VALUES (x); SELECT 1 $$",
                &["ERROR 42P01 relation \"nosuch\" does not exist @71"],
            ),
            (
                "CREATE FUNCTION sf5(x anyelement) RETURNS int LANGUAGE sql AS $$ SELECT 1 FROM missing $$",
                &["CREATE FUNCTION"],
            ),
            (
                "CREATE FUNCTION sf6() RETURNS int LANGUAGE sql AS $$ SELECT nofunc(1) $$",
                &[
                    "ERROR 42883 function nofunc(integer) does not exist @61 hint: No function matches the given name and argument types. You might need to add explicit type casts.",
                ],
            ),
            (
                "CREATE FUNCTION sf10() RETURNS int LANGUAGE sql AS $$\n  SELECT 1;\n  SELECT\n    nocol FROM e $$",
                &["ERROR 42703 column \"nocol\" does not exist @80"],
            ),
            (
                "CREATE FUNCTION sf11() RETURNS int LANGUAGE sql AS 'SELECT ''x'' FROM missing'",
                &["ERROR 42P01 relation \"missing\" does not exist @71"],
            ),
            (
                "CREATE FUNCTION sf12() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT a FROM missing; END",
                &["ERROR 42P01 relation \"missing\" does not exist @76"],
            ),
            (
                "SET check_function_bodies = off; \
                 CREATE FUNCTION sf8() RETURNS int LANGUAGE sql AS 'SELECT a FROM missing'",
                &["SET", "CREATE FUNCTION"],
            ),
            (
                "CREATE TABLE ar (a int[], j jsonb, m int[], t text)",
                &["CREATE TABLE"],
            ),
            ("INSERT INTO ar (a[1]) SELECT 5", &["INSERT 0 1"]),
            ("INSERT INTO ar (j['x']) VALUES ('1')", &["INSERT 0 1"]),
            (
                "INSERT INTO ar (j['x'], a[2]) SELECT '{\"y\":2}', 7",
                &["INSERT 0 1"],
            ),
            ("INSERT INTO ar (j[0]) VALUES ('\"z\"')", &["INSERT 0 1"]),
            (
                "INSERT INTO ar (j['a']['b']) VALUES ('true')",
                &["INSERT 0 1"],
            ),
            (
                "SELECT a, j FROM ar ORDER BY a, j::text",
                &[
                    "data|{5}|NULL",
                    "data|[2:2]={7}|{\"x\": {\"y\": 2}}",
                    "data|NULL|[\"z\"]",
                    "data|NULL|{\"a\": {\"b\": true}}",
                    "data|NULL|{\"x\": 1}",
                    "SELECT 5",
                ],
            ),
            (
                "DO $$ BEGIN IF 1 THEN RAISE NOTICE 'one'; END IF; IF '1'::int2 THEN RAISE NOTICE 'int2'; END IF; END $$",
                &["NOTICE 00000 one", "NOTICE 00000 int2", "DO"],
            ),
            (
                "DO $$ BEGIN IF 5 THEN NULL; END IF; END $$",
                &["ERROR 22P02 invalid input syntax for type boolean: \"5\""],
            ),
            (
                "DO $$ BEGIN WHILE 'x' LOOP END LOOP; END $$",
                &["ERROR 22P02 invalid input syntax for type boolean: \"x\""],
            ),
            (
                "DO $$ BEGIN RAISE NOTICE '[%]', 'a'; END $$\n",
                &["NOTICE 00000 [a]", "DO"],
            ),
            // Errors about a whole expression point at its start.
            (
                "SELECT 1 WHERE 1",
                &["ERROR 42804 argument of WHERE must be type boolean, not type integer @16"],
            ),
            (
                "SELECT 1 WHERE 'a'::text",
                &["ERROR 42804 argument of WHERE must be type boolean, not type text @16"],
            ),
            (
                "SELECT CASE WHEN 1 THEN 1 END",
                &["ERROR 42804 argument of CASE/WHEN must be type boolean, not type integer @18"],
            ),
            (
                "SELECT 1 AND true",
                &["ERROR 42804 argument of AND must be type boolean, not type integer @8"],
            ),
            (
                "SELECT true AND 2",
                &["ERROR 42804 argument of AND must be type boolean, not type integer @17"],
            ),
            (
                "SELECT NOT 1",
                &["ERROR 42804 argument of NOT must be type boolean, not type integer @12"],
            ),
            (
                "SELECT 1 WHERE 1.5",
                &["ERROR 42804 argument of WHERE must be type boolean, not type numeric @16"],
            ),
            ("CREATE TABLE pos_e (a int, b text)", &["CREATE TABLE"]),
            (
                "SELECT a FROM pos_e WHERE b",
                &["ERROR 42804 argument of WHERE must be type boolean, not type text @27"],
            ),
            (
                "SELECT CASE WHEN a THEN 1 END FROM pos_e",
                &["ERROR 42804 argument of CASE/WHEN must be type boolean, not type integer @18"],
            ),
            (
                "SELECT a FROM pos_e WHERE a + 1",
                &["ERROR 42804 argument of WHERE must be type boolean, not type integer @27"],
            ),
            (
                "SELECT 1 WHERE NULL::int",
                &["ERROR 42804 argument of WHERE must be type boolean, not type integer @16"],
            ),
            (
                "UPDATE pos_e SET a = 1 WHERE a = 'abc'",
                &["ERROR 22P02 invalid input syntax for type integer: \"abc\" @34"],
            ),
            (
                "DELETE FROM pos_e WHERE a = 'abc'",
                &["ERROR 22P02 invalid input syntax for type integer: \"abc\" @29"],
            ),
            (
                "SELECT * FROM pos_e x JOIN pos_e y ON x.a = 'abc'\n",
                &["ERROR 22P02 invalid input syntax for type integer: \"abc\" @45"],
            ),
        ];
        for (sql, expected) in cases {
            let output = run_with(engine, budget, sql);
            assert_eq!(transcript(&output), *expected, "{sql}");
        }
    });
}

/// Under `#variable_conflict use_variable` the variable wins at every site that
/// binds names to columns; cursor queries follow the body's rule too.
#[test]
fn procedural_use_variable_reads_the_variable_where_columns_bind() {
    with_engine("procedural-use-variable", |engine, budget| {
        let setup = "CREATE TABLE uv (a int, b int, c text); \
             INSERT INTO uv VALUES (1, 10, 'x'), (2, 20, 'y'), (3, 30, 'x'); \
             CREATE FUNCTION uv_reads() RETURNS SETOF text LANGUAGE plpgsql AS $$ \
             #variable_conflict use_variable\nDECLARE a int := 2; c text := 'x'; BEGIN \
             RETURN QUERY SELECT format('%s', sum(a)) FROM uv; \
             RETURN QUERY SELECT format('%s|%s', a, count(*)) FROM uv GROUP BY a; \
             RETURN QUERY SELECT DISTINCT ON (c) format('%s/%s', c, b) FROM uv ORDER BY c, b; \
             RETURN QUERY SELECT format('%s', row_number() OVER (PARTITION BY c ORDER BY b)) FROM uv; \
             RETURN QUERY SELECT format('%s', x) FROM (SELECT a + b AS x FROM uv) s ORDER BY 1 LIMIT 1; \
             RETURN QUERY SELECT format('%s', a) FROM uv GROUP BY b HAVING count(*) > 0 ORDER BY b LIMIT 1; \
             END $$; \
             CREATE FUNCTION uv_writes() RETURNS int LANGUAGE plpgsql AS $$ \
             #variable_conflict use_variable\nDECLARE b int := 5; BEGIN \
             UPDATE uv SET b = b + 1 WHERE a = 1; \
             DELETE FROM uv WHERE b = 5 AND a = 3; RETURN (SELECT uv.b FROM uv WHERE uv.a = 1); END $$; \
             CREATE FUNCTION uv_cursor(rule text) RETURNS int LANGUAGE plpgsql AS $$ \
             DECLARE a int := 2; cur refcursor; x int; BEGIN \
             OPEN cur FOR SELECT sum(b) FROM uv WHERE a = 1; FETCH cur INTO x; RETURN x; END $$; \
             CREATE FUNCTION uv_cursor_variable() RETURNS int LANGUAGE plpgsql AS $$ \
             #variable_conflict use_variable\nDECLARE a int := 2; cur refcursor; x int; BEGIN \
             OPEN cur FOR SELECT sum(a) FROM uv; FETCH cur INTO x; RETURN x; END $$; \
             CREATE FUNCTION uv_cursor_column() RETURNS int LANGUAGE plpgsql AS $$ \
             #variable_conflict use_column\nDECLARE a int := 2; cur refcursor; x int; BEGIN \
             OPEN cur FOR SELECT sum(b) FROM uv WHERE a = 1; FETCH cur INTO x; RETURN x; END $$";
        assert_eq!(
            reports(&run_with(engine, budget, setup)),
            Vec::<String>::new()
        );
        let cases: &[(&str, &[&str])] = &[
            (
                "SELECT * FROM uv_reads()",
                &[
                    "data|6",
                    "data|2|3",
                    "data|x/10",
                    "data|1",
                    "data|2",
                    "data|3",
                    "data|12",
                    "data|2",
                    "SELECT 8",
                ],
            ),
            ("SELECT uv_writes()", &["data|6", "SELECT 1"]),
            ("SELECT count(*) FROM uv", &["data|2", "SELECT 1"]),
            (
                "SELECT uv_cursor('error')",
                &[
                    "ERROR 42702 column reference \"a\" is ambiguous detail: It could refer to either a PL/pgSQL variable or a table column.",
                ],
            ),
            ("SELECT uv_cursor_variable()", &["data|4", "SELECT 1"]),
            ("SELECT uv_cursor_column()", &["data|6", "SELECT 1"]),
        ];
        for (sql, expected) in cases {
            let output = run_with(engine, budget, sql);
            assert_eq!(transcript(&output), *expected, "{sql}");
        }
    });
}

/// `plpgsql.variable_conflict` and `#variable_conflict`: a name that is both a
/// PL/pgSQL variable and a column is ambiguous by default, reported while the
/// statement is analysed (no row needs to be read), at every query level.
#[test]
fn procedural_variable_column_conflicts_follow_postgresql() {
    with_engine("procedural-variable-conflicts", |engine, budget| {
        let setup = "CREATE TABLE vc (a int, b int); INSERT INTO vc VALUES (1, 2), (20, 3); \
             CREATE FUNCTION vc_update(a int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN \
             UPDATE vc SET b = 1/(a-15) WHERE false; RETURN 1; END $$; \
             CREATE FUNCTION vc_column(a int) RETURNS int LANGUAGE plpgsql AS $$ \
             #variable_conflict use_column\nBEGIN UPDATE vc SET b = a WHERE a = 1; \
             RETURN 0; END $$; \
             CREATE FUNCTION vc_group() RETURNS int LANGUAGE plpgsql AS $$ DECLARE b int := 5; \
             c int; BEGIN c := (SELECT count(*) FROM vc GROUP BY b LIMIT 1); RETURN c; END $$; \
             CREATE FUNCTION vc_variable() RETURNS int LANGUAGE plpgsql AS $$ \
             /* c */ # Variable_Conflict USE_VARIABLE -- x\n\
             DECLARE b int := 5; BEGIN RETURN (SELECT max(b) FROM vc); END $$; \
             CREATE FUNCTION vc_free() RETURNS int LANGUAGE plpgsql AS $$ DECLARE c int; \
             BEGIN SELECT a INTO c FROM vc JOIN vc u USING (a) WHERE u.b = 3; RETURN c; END $$; \
             CREATE VIEW vc_outer AS SELECT (SELECT max(b) FROM vc u WHERE u.a = vc.a) AS m FROM vc";
        let output = run_with(engine, budget, setup);
        assert_eq!(reports(&output), Vec::<String>::new());
        assert_reports(
            engine,
            budget,
            &[(
                "SELECT vc_update(3)",
                &[
                    "E|C=42702|M=column reference \"a\" is ambiguous|D=It could refer to either a PL/pgSQL variable or a table column.|W=PL/pgSQL function vc_update(integer) line 1 at SQL statement|p=22|q=UPDATE vc SET b = 1/(a-15) WHERE false",
                ],
            )],
        );
        let cases: &[(&str, &[&str])] = &[
            ("SELECT vc_column(99)", &["data|0", "SELECT 1"]),
            ("SELECT b FROM vc WHERE a = 1", &["data|1", "SELECT 1"]),
            (
                "SELECT vc_group()",
                &[
                    "ERROR 42702 column reference \"b\" is ambiguous detail: It could refer to either a PL/pgSQL variable or a table column.",
                ],
            ),
            ("SELECT vc_variable()", &["data|5", "SELECT 1"]),
            ("SELECT vc_free()", &["data|20", "SELECT 1"]),
            (
                "SELECT m FROM vc_outer ORDER BY m",
                &["data|1", "data|3", "SELECT 2"],
            ),
            (
                "ALTER TABLE vc DROP COLUMN a",
                &[
                    "ERROR 2BP01 cannot drop column a of table vc because other objects depend on it hint: Use DROP ... CASCADE to drop the dependent objects too. detail: view vc_outer depends on column a of table vc",
                ],
            ),
            (
                "CREATE FUNCTION vc_bad() RETURNS int LANGUAGE plpgsql AS $$ #variable_conflict bogus\nBEGIN RETURN 1; END $$",
                &["ERROR 42601 syntax error at or near \"bogus\" @80"],
            ),
            (
                "CREATE FUNCTION vc_bad() RETURNS int LANGUAGE plpgsql AS $$ #nonsense BEGIN RETURN 1; END $$",
                &["ERROR 42601 syntax error at or near \"nonsense\" @62"],
            ),
            // Until PL/pgSQL loads, the parameter is a placeholder.
            ("SET plpgsql.variable_conflict = bogus", &["SET"]),
            (
                "DO $$ BEGIN NULL; END $$; SET plpgsql.variable_conflict = bogus",
                &[
                    "DO",
                    "ERROR 22023 invalid value for parameter \"plpgsql.variable_conflict\": \"bogus\" hint: Available values: error, use_variable, use_column.",
                ],
            ),
            (
                "SET plpgsql.variable_conflict = use_column; SHOW plpgsql.variable_conflict; \
                 SELECT vc_group()",
                &["SET", "data|use_column", "SHOW", "data|1", "SELECT 1"],
            ),
            (
                "DO $$ BEGIN NULL; END $$; SELECT enumvals, context, category FROM pg_settings \
                 WHERE name = 'plpgsql.variable_conflict'",
                &[
                    "DO",
                    "data|{error,use_variable,use_column}|superuser|Customized Options",
                    "SELECT 1",
                ],
            ),
            (
                "SET xmloption = bogus",
                &[
                    "ERROR 22023 invalid value for parameter \"xmloption\": \"bogus\" hint: Available values: content, document.",
                ],
            ),
        ];
        for (sql, expected) in cases {
            let output = run_with(engine, budget, sql);
            assert_eq!(transcript(&output), *expected, "{sql}");
        }
    });
}

/// A `RAISE` message, hint or detail longer than an inline error message is
/// reported whole, caught whole by a handler and re-raised whole; a message
/// beyond the full-message bound fails with `54000`.
#[test]
fn long_raise_messages_are_reported_whole() {
    with_engine("long-raise-messages", |engine, budget| {
        let long = "x".repeat(600);
        let hint = "h".repeat(300);
        let cases: Vec<(String, Vec<String>)> = vec![
            (
                "DO $$ BEGIN RAISE EXCEPTION '%', repeat('x', 600) USING HINT = repeat('h', 300); END $$"
                    .to_string(),
                vec![format!("ERROR P0001 {long} hint: {hint}")],
            ),
            (
                "DO $$ BEGIN RAISE NOTICE 'n %', repeat('x', 600); END $$".to_string(),
                vec![format!("NOTICE 00000 n {long}"), "DO".to_string()],
            ),
            (
                "DO $$ DECLARE m text; BEGIN RAISE EXCEPTION '%', repeat('x', 600); \
                 EXCEPTION WHEN OTHERS THEN GET STACKED DIAGNOSTICS m = MESSAGE_TEXT; \
                 RAISE NOTICE '% %', length(m), length(SQLERRM); END $$"
                    .to_string(),
                vec!["NOTICE 00000 600 600".to_string(), "DO".to_string()],
            ),
            (
                "DO $$ BEGIN BEGIN RAISE EXCEPTION '%', repeat('x', 600); \
                 EXCEPTION WHEN OTHERS THEN RAISE; END; END $$"
                    .to_string(),
                vec![format!("ERROR P0001 {long}")],
            ),
            (
                "DO $$ BEGIN RAISE EXCEPTION '%', repeat('x', 30000); END $$".to_string(),
                vec![format!("ERROR P0001 {}", "x".repeat(30000))],
            ),
        ];
        for (sql, expected) in &cases {
            let output = run_with(engine, budget, sql);
            assert_eq!(&transcript(&output), expected, "{sql}");
        }
    });
}

/// Each query of a volatile PL/pgSQL function sees the rows its earlier
/// statements changed, as PostgreSQL's per-statement snapshots do.
#[test]
fn volatile_procedural_queries_see_earlier_statements() {
    with_engine("procedural-statement-snapshots", |engine, budget| {
        let output = run_with(
            engine,
            budget,
            "CREATE TABLE seen (a int, b int); INSERT INTO seen VALUES (1, 2); \
             CREATE FUNCTION seen_update(x int) RETURNS int LANGUAGE plpgsql AS $$ \
             DECLARE r int; BEGIN UPDATE seen SET b = x WHERE a = 1; \
             SELECT b INTO r FROM seen WHERE a = 1; \
             RETURN r + (SELECT count(*) FROM seen) * 1000; END $$",
        );
        assert_eq!(reports(&output), Vec::<String>::new());
        let output = run_with(engine, budget, "SELECT seen_update(97)");
        assert_eq!(transcript(&output), ["data|1097", "SELECT 1"]);
    });
}

/// `INSERT` target and expression counts are analysed as PostgreSQL does,
/// positioned at the target column or expression without a partner.
#[test]
fn insert_target_counts_are_positioned() {
    with_engine("insert-target-counts", |engine, budget| {
        let cases: &[(&str, &[&str])] = &[
            ("CREATE TABLE ic (a int, b int)", &["CREATE TABLE"]),
            (
                "INSERT INTO ic (a, b) VALUES (1)",
                &["ERROR 42601 INSERT has more target columns than expressions @20"],
            ),
            (
                "INSERT INTO ic (a) VALUES (1, 2)",
                &["ERROR 42601 INSERT has more expressions than target columns @31"],
            ),
            (
                "INSERT INTO ic (a) VALUES (1), (2, 3)",
                &["ERROR 42601 VALUES lists must all be the same length @33"],
            ),
            (
                "INSERT INTO ic VALUES (1, 2, 3)",
                &["ERROR 42601 INSERT has more expressions than target columns @30"],
            ),
            (
                "INSERT INTO ic (a, b) SELECT 1",
                &["ERROR 42601 INSERT has more target columns than expressions @20"],
            ),
            (
                "INSERT INTO ic (a) SELECT 1, 2",
                &["ERROR 42601 INSERT has more expressions than target columns @30"],
            ),
            ("CREATE TABLE ix (a int[], b int)", &["CREATE TABLE"]),
            (
                "INSERT INTO ix (a[1], b) SELECT 1",
                &["ERROR 42601 INSERT has more target columns than expressions @23"],
            ),
            (
                "INSERT INTO ix (a[1], b) VALUES (1)",
                &["ERROR 42601 INSERT has more target columns than expressions @23"],
            ),
            (
                "INSERT INTO ix (a[1], b) VALUES ('x')",
                &["ERROR 42601 INSERT has more target columns than expressions @23"],
            ),
            (
                "INSERT INTO ix (a[1]) VALUES (1, 2)",
                &["ERROR 42601 INSERT has more expressions than target columns @34"],
            ),
            ("SELECT count(*) FROM ic", &["data|0", "SELECT 1"]),
        ];
        for (sql, expected) in cases {
            let output = run_with(engine, budget, sql);
            assert_eq!(transcript(&output), *expected, "{sql}");
        }
    });
}

#[test]
fn record_fields_and_referential_actions_report_postgresql_context() {
    with_engine("record-field-context", |engine, budget| {
        for statement in [
            "CREATE TABLE parent (id int PRIMARY KEY)",
            "CREATE TABLE child (id int, parent_id int REFERENCES parent ON DELETE CASCADE)",
            "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN RAISE EXCEPTION 'refused %', OLD.id; END $$",
            "CREATE TRIGGER refuse BEFORE DELETE ON child FOR EACH ROW EXECUTE FUNCTION refuse()",
            "INSERT INTO parent VALUES (1)",
            "INSERT INTO child VALUES (7, 1)",
        ] {
            let output = run_with(engine, budget, statement);
            assert_eq!(reports(&output), Vec::<String>::new(), "{statement}");
        }
        assert_reports(
            engine,
            budget,
            &[
                (
                    "DO $$ DECLARE r record; BEGIN SELECT 1 AS a INTO r; \
                     RAISE NOTICE '%', r.b; END $$",
                    &[
                        "E|C=42703|M=record \"r\" has no field \"b\"|W=PL/pgSQL expression \"r.b\"\n\
                         PL/pgSQL function inline_code_block line 1 at RAISE",
                    ],
                ),
                (
                    "DO $$ DECLARE x int := 0; BEGIN RAISE NOTICE '%', (SELECT 1 / x); END $$",
                    &[
                        "E|C=22012|M=division by zero|W=PL/pgSQL expression \"(SELECT 1 / x)\"\n\
                         PL/pgSQL function inline_code_block line 1 at RAISE",
                    ],
                ),
                (
                    "DELETE FROM parent",
                    &[
                        "E|C=P0001|M=refused 7|W=PL/pgSQL function refuse() line 1 at RAISE\n\
                         SQL statement \"DELETE FROM ONLY \"public\".\"child\" WHERE $1 \
                         OPERATOR(pg_catalog.=) \"parent_id\"\"",
                    ],
                ),
            ],
        );
    });
}

/// A simple `CASE` compares its operand with each `WHEN` value at the `WHEN`
/// keyword, and `PREPARE` positions analysis errors in its own text.
#[test]
fn case_comparisons_and_prepared_analysis_are_positioned() {
    with_engine("case-prepare-positions", |engine, budget| {
        let hint = "hint: No operator matches the given name and argument types. \
                    You might need to add explicit type casts.";
        let cases: &[(&str, &[&str])] = &[
            (
                "SELECT CASE 1 WHEN 2 THEN 1 WHEN 'a'::text THEN 2 END",
                &["ERROR 42883 operator does not exist: integer = text @29 "],
            ),
            (
                "PREPARE w AS SELECT CASE $1 WHEN 1 THEN 'a' END",
                &["ERROR 42883 operator does not exist: text = integer @29 "],
            ),
            (
                "PREPARE w2 AS  SELECT (SELECT 1, 2)",
                &["ERROR 42601 subquery must return only one column @23"],
            ),
        ];
        for (sql, expected) in cases {
            let output = run_with(engine, budget, sql);
            let expected: Vec<String> = expected
                .iter()
                .map(|line| match line.strip_suffix(' ') {
                    Some(line) => format!("{line} {hint}"),
                    None => (*line).to_owned(),
                })
                .collect();
            assert_eq!(transcript(&output), expected, "{sql}");
        }
    });
}

#[test]
fn key_details_need_select_on_the_key_and_no_row_security() {
    with_engine("withheld-key-details", |engine, budget| {
        run_with(
            engine,
            budget,
            "CREATE ROLE kw; \
             CREATE TABLE ku (id int PRIMARY KEY, b int UNIQUE); \
             INSERT INTO ku VALUES (1, 1); \
             GRANT INSERT ON ku TO kw; GRANT SELECT (id) ON ku TO kw; \
             CREATE TABLE kp (id int) PARTITION BY RANGE (id); \
             CREATE TABLE kp1 PARTITION OF kp FOR VALUES FROM (0) TO (10); \
             GRANT INSERT ON kp TO kw; \
             CREATE TABLE kparent (id int PRIMARY KEY); \
             CREATE TABLE kchild (pid int REFERENCES kparent); \
             GRANT INSERT ON kchild TO kw",
        );
        assert_reports(
            engine,
            budget,
            &[
                (
                    "SET ROLE kw; INSERT INTO ku VALUES (1, 2)",
                    &[
                        "E|C=23505|M=duplicate key value violates unique constraint \"ku_pkey\"|D=Key (id)=(1) already exists.|s=public|t=ku|n=ku_pkey",
                    ],
                ),
                // No SELECT on b: the violation has no detail.
                (
                    "SET ROLE kw; INSERT INTO ku VALUES (2, 1)",
                    &[
                        "E|C=23505|M=duplicate key value violates unique constraint \"ku_b_key\"|s=public|t=ku|n=ku_b_key",
                    ],
                ),
                (
                    "SET ROLE kw; INSERT INTO kp VALUES (20)",
                    &["E|C=23514|M=no partition of relation \"kp\" found for row|s=public|t=kp"],
                ),
                (
                    "INSERT INTO kp VALUES (20)",
                    &[
                        "E|C=23514|M=no partition of relation \"kp\" found for row|D=Partition key of the failing row contains (id) = (20).|s=public|t=kp",
                    ],
                ),
                (
                    "SET ROLE kw; INSERT INTO kchild VALUES (5)",
                    &[
                        "E|C=23503|M=insert or update on table \"kchild\" violates foreign key constraint \"kchild_pid_fkey\"|D=Key is not present in table \"kparent\".|s=public|t=kchild|n=kchild_pid_fkey",
                    ],
                ),
            ],
        );
        // Row security hides the key even from a reader of the table.
        run_with(
            engine,
            budget,
            "ALTER TABLE ku ENABLE ROW LEVEL SECURITY; \
             CREATE POLICY everything ON ku USING (true) WITH CHECK (true); \
             GRANT SELECT ON ku TO kw",
        );
        assert_reports(
            engine,
            budget,
            &[(
                "SET ROLE kw; INSERT INTO ku VALUES (1, 5)",
                &[
                    "E|C=23505|M=duplicate key value violates unique constraint \"ku_pkey\"|s=public|t=ku|n=ku_pkey",
                ],
            )],
        );
    });
}

/// An `INSERT ... SELECT *` writes the columns its query's `*` expands to,
/// and a view written through its INSTEAD OF trigger describes the row by the
/// view's privileges and the columns the statement wrote, as PostgreSQL's
/// `ExecBuildSlotValueDescription` does for its result relation.
#[test]
fn failing_rows_count_star_sources_and_trigger_view_columns() {
    with_engine("failing-row-sources", |engine, budget| {
        run_with(
            engine,
            budget,
            "CREATE ROLE sw; \
             CREATE TABLE sr (a int, b int NOT NULL, c int, d text); \
             CREATE TABLE ss (a int, b int); INSERT INTO ss VALUES (5, NULL); \
             GRANT INSERT ON sr TO sw; GRANT SELECT ON ss TO sw; \
             CREATE VIEW stv AS SELECT a, b, c FROM sr; \
             CREATE FUNCTION stf() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RETURN NEW; END $$; \
             CREATE TRIGGER stt INSTEAD OF INSERT OR UPDATE ON stv \
             FOR EACH ROW EXECUTE FUNCTION stf(); \
             CREATE VIEW scv AS SELECT a, b, c FROM stv WHERE a > 0 WITH CHECK OPTION; \
             GRANT INSERT, UPDATE ON scv TO sw; GRANT SELECT ON scv TO sw",
        );
        assert_reports(
            engine,
            budget,
            &[
                (
                    "SET ROLE sw; INSERT INTO sr SELECT * FROM ss",
                    &[
                        "E|C=23502|M=null value in column \"b\" of relation \"sr\" violates not-null constraint|D=Failing row contains (a, b) = (5, null).|s=public|t=sr|c=b",
                    ],
                ),
                (
                    "SET ROLE sw; INSERT INTO scv (a, c) VALUES (-1, 1)",
                    &[
                        "E|C=44000|M=new row violates check option for view \"scv\"|D=Failing row contains (a, c) = (-1, 1).",
                    ],
                ),
            ],
        );
    });
}

#[test]
fn failing_rows_show_readable_or_written_columns() {
    with_engine("failing-row-columns", |engine, budget| {
        run_with(
            engine,
            budget,
            "CREATE ROLE fw; \
             CREATE TABLE fr (a int, b int NOT NULL, c int CHECK (c > 0)); \
             INSERT INTO fr VALUES (1, 1, 1); \
             GRANT INSERT, UPDATE ON fr TO fw; GRANT SELECT (a) ON fr TO fw",
        );
        assert_reports(
            engine,
            budget,
            &[
                (
                    "SET ROLE fw; INSERT INTO fr (c) VALUES (1)",
                    &[
                        "E|C=23502|M=null value in column \"b\" of relation \"fr\" violates not-null constraint|D=Failing row contains (a, c) = (null, 1).|s=public|t=fr|c=b",
                    ],
                ),
                (
                    "SET ROLE fw; UPDATE fr SET c = 0",
                    &[
                        "E|C=23514|M=new row for relation \"fr\" violates check constraint \"fr_c_check\"|D=Failing row contains (a, c) = (1, 0).|s=public|t=fr|n=fr_c_check",
                    ],
                ),
                (
                    "UPDATE fr SET c = 0",
                    &[
                        "E|C=23514|M=new row for relation \"fr\" violates check constraint \"fr_c_check\"|D=Failing row contains (1, 1, 0).|s=public|t=fr|n=fr_c_check",
                    ],
                ),
            ],
        );
        // Revoking the table's SELECT revokes the column's too.
        run_with(engine, budget, "REVOKE SELECT ON fr FROM fw");
        assert_reports(
            engine,
            budget,
            &[(
                "SET ROLE fw; UPDATE fr SET c = 0",
                &[
                    "E|C=23514|M=new row for relation \"fr\" violates check constraint \"fr_c_check\"|D=Failing row contains (c) = (0).|s=public|t=fr|n=fr_c_check",
                ],
            )],
        );
        // Nothing shows while row security applies to the user.
        run_with(
            engine,
            budget,
            "ALTER TABLE fr ENABLE ROW LEVEL SECURITY; \
             CREATE POLICY fr_all ON fr USING (true) WITH CHECK (true); \
             GRANT SELECT ON fr TO fw",
        );
        assert_reports(
            engine,
            budget,
            &[(
                "SET ROLE fw; UPDATE fr SET c = 0",
                &[
                    "E|C=23514|M=new row for relation \"fr\" violates check constraint \"fr_c_check\"|s=public|t=fr|n=fr_c_check",
                ],
            )],
        );
    });
}

#[test]
fn routine_kinds_hints_and_sql_function_context_follow_postgresql() {
    with_engine("routine-kind-hints", |engine, budget| {
        let output = run_with(
            engine,
            budget,
            "CREATE PROCEDURE hint_proc(integer) LANGUAGE sql AS 'SELECT 1'",
        );
        assert!(reports(&output).is_empty(), "{:?}", reports(&output));
        assert_reports(
            engine,
            budget,
            &[
                (
                    "SELECT hint_proc(1)",
                    &[
                        "E|C=42809|M=hint_proc(integer) is a procedure|H=To call a procedure, use CALL.|P=8",
                    ],
                ),
                (
                    "SELECT * FROM hint_proc(1)",
                    &[
                        "E|C=42809|M=hint_proc(integer) is a procedure|H=To call a procedure, use CALL.|P=15",
                    ],
                ),
                (
                    "CALL lower('a')",
                    &[
                        "E|C=42809|M=lower(unknown) is not a procedure|H=To call a function, use SELECT.|P=6",
                    ],
                ),
                (
                    "CALL missing_proc(1)",
                    &[
                        "E|C=42883|M=procedure missing_proc(integer) does not exist|H=No procedure matches the given name and argument types. You might need to add explicit type casts.|P=6",
                    ],
                ),
                (
                    "DO $$BEGIN CALL missing_proc(1); END$$",
                    &[
                        "E|C=42883|M=procedure missing_proc(integer) does not exist|H=No procedure matches the given name and argument types. You might need to add explicit type casts.|W=PL/pgSQL function inline_code_block line 1 at CALL|p=6|q=CALL missing_proc(1)",
                    ],
                ),
                (
                    "SELECT nullif('a'::cstring, 'a'::cstring)",
                    &[
                        "E|C=42883|M=operator does not exist: cstring = cstring|H=No operator matches the given name and argument types. You might need to add explicit type casts.|P=8",
                    ],
                ),
                (
                    "CREATE FUNCTION empty_result() RETURNS integer LANGUAGE sql AS ''",
                    &[
                        "E|C=42P13|M=return type mismatch in function declared to return integer|D=Function's final statement must be SELECT or INSERT/UPDATE/DELETE/MERGE RETURNING.|W=SQL function \"empty_result\"",
                    ],
                ),
                (
                    "DO $$DECLARE n integer; BEGIN n := $3; END$$",
                    &[
                        "E|C=42P02|M=there is no parameter $3|W=PL/pgSQL function inline_code_block line 1 at assignment|p=6|q=n := $3",
                    ],
                ),
            ],
        );
    });
}

/// A `$n` above a routine's parameters fails parse analysis at its `$`: a
/// SQL function's at `CREATE` (with no `SQL function` context line once the
/// cursor points into the statement), a PL/pgSQL statement's before it reads
/// a row. A literal inside a cast `ARRAY[...]` converts where it is written.
#[test]
fn parameters_beyond_a_routine_and_array_literals_are_positioned() {
    with_engine("routine-parameter-positions", |engine, budget| {
        assert_reports(
            engine,
            budget,
            &[
                (
                    "CREATE FUNCTION g2(integer) RETURNS integer LANGUAGE sql AS 'SELECT $1 + $2'",
                    &["E|C=42P02|M=there is no parameter $2|P=74"],
                ),
                (
                    "CREATE FUNCTION g4(integer) RETURNS integer LANGUAGE sql BEGIN ATOMIC SELECT $2; END",
                    &["E|C=42P02|M=there is no parameter $2|P=78"],
                ),
                (
                    "CREATE PROCEDURE g5(integer) LANGUAGE sql AS 'SELECT 1 WHERE $5 > 0'",
                    &["E|C=42P02|M=there is no parameter $5|P=62"],
                ),
                (
                    "CREATE FUNCTION g6(anyelement) RETURNS integer LANGUAGE sql AS 'SELECT $2'",
                    &[],
                ),
                ("CREATE TABLE pt(a integer)", &[]),
                (
                    "CREATE FUNCTION pp(integer) RETURNS void LANGUAGE plpgsql \
                     AS $$BEGIN UPDATE pt SET a = $3; END$$",
                    &[],
                ),
                (
                    "SELECT pp(1)",
                    &[
                        "E|C=42P02|M=there is no parameter $3|W=PL/pgSQL function pp(integer) line 1 at SQL statement|p=19|q=UPDATE pt SET a = $3",
                    ],
                ),
                (
                    "CREATE PROCEDURE cpp(x integer) LANGUAGE plpgsql AS $$BEGIN END$$",
                    &[],
                ),
                (
                    "DO $$BEGIN CALL cpp((SELECT nope FROM pg_class LIMIT 1)); END$$",
                    &[
                        "E|C=0A000|M=cannot use subquery in CALL argument|W=PL/pgSQL function inline_code_block line 1 at CALL|p=10|q=CALL cpp((SELECT nope FROM pg_class LIMIT 1))",
                    ],
                ),
                (
                    "DO $$BEGIN CALL cpp((SELECT 1/0)); END$$",
                    &[
                        "E|C=0A000|M=cannot use subquery in CALL argument|W=PL/pgSQL function inline_code_block line 1 at CALL|p=10|q=CALL cpp((SELECT 1/0))",
                    ],
                ),
                (
                    "SELECT ARRAY['', 'a']::tsquery[]",
                    &["N|C=00000|M=text-search query doesn't contain lexemes: \"\"|P=14"],
                ),
            ],
        );
    });
}

/// `DROP RULE|TRIGGER|POLICY` look their object up on whatever relation is
/// named, as PostgreSQL's `get_object_address` does: a missing schema is
/// `3F000`, a missing relation `42P01`, and `IF EXISTS` skips each with
/// `owningrel_does_not_exist_skipping`'s notice, naming the relation as
/// written. A system view's rules keep their names.
#[test]
fn owning_relations_of_dropped_rules_triggers_and_policies_follow_postgresql() {
    with_engine("owning-relation-lookups", |engine, budget| {
        run_with(
            engine,
            budget,
            "CREATE TABLE rt (a int); CREATE VIEW rv AS SELECT a FROM rt",
        );
        let mut cases: Vec<(String, Vec<String>)> = Vec::new();
        for (kind, object) in [
            ("RULE", "rule"),
            ("TRIGGER", "trigger"),
            ("POLICY", "policy"),
        ] {
            let skip = |relation: &str| {
                vec![format!(
                    "N|C=00000|M={object} \"x\" for relation \"{relation}\" does not exist, skipping"
                )]
            };
            cases.extend([
                (
                    format!("DROP {kind} IF EXISTS x ON nope_s.nope_t"),
                    vec!["N|C=00000|M=schema \"nope_s\" does not exist, skipping".to_owned()],
                ),
                (
                    format!("DROP {kind} IF EXISTS x ON public.nope_t"),
                    vec![
                        "N|C=00000|M=relation \"public.nope_t\" does not exist, skipping"
                            .to_owned(),
                    ],
                ),
                (
                    format!("DROP {kind} IF EXISTS x ON nope_t"),
                    vec!["N|C=00000|M=relation \"nope_t\" does not exist, skipping".to_owned()],
                ),
                (
                    format!("DROP {kind} x ON nope_s.nope_t"),
                    vec!["E|C=3F000|M=schema \"nope_s\" does not exist".to_owned()],
                ),
                (
                    format!("DROP {kind} x ON public.nope_t"),
                    vec!["E|C=42P01|M=relation \"public.nope_t\" does not exist".to_owned()],
                ),
                (
                    format!("DROP {kind} IF EXISTS x ON public.rt"),
                    skip("public.rt"),
                ),
                (
                    format!("DROP {kind} IF EXISTS x ON pg_catalog.pg_class"),
                    skip("pg_catalog.pg_class"),
                ),
            ]);
        }
        cases.extend([
            (
                "DROP POLICY IF EXISTS x ON rv".to_owned(),
                vec![
                    "N|C=00000|M=policy \"x\" for relation \"rv\" does not exist, skipping"
                        .to_owned(),
                ],
            ),
            (
                "DROP POLICY x ON rv".to_owned(),
                vec!["E|C=42704|M=policy \"x\" for table \"rv\" does not exist".to_owned()],
            ),
            (
                "DROP TRIGGER x ON pg_class".to_owned(),
                vec!["E|C=42704|M=trigger \"x\" for table \"pg_class\" does not exist".to_owned()],
            ),
            (
                "DROP RULE IF EXISTS x ON pg_catalog.nope_t".to_owned(),
                vec![
                    "N|C=00000|M=relation \"pg_catalog.nope_t\" does not exist, skipping"
                        .to_owned(),
                ],
            ),
            (
                "CREATE TRIGGER x AFTER INSERT ON nope_s.nope_t FOR EACH ROW \
                 EXECUTE FUNCTION suppress_redundant_updates_trigger()"
                    .to_owned(),
                vec!["E|C=3F000|M=schema \"nope_s\" does not exist".to_owned()],
            ),
            (
                "CREATE TRIGGER x AFTER INSERT ON pg_class FOR EACH ROW \
                 EXECUTE FUNCTION suppress_redundant_updates_trigger()"
                    .to_owned(),
                vec!["E|C=42501|M=permission denied: \"pg_class\" is a system catalog".to_owned()],
            ),
            (
                "CREATE POLICY x ON rv".to_owned(),
                vec!["E|C=42809|M=\"rv\" is not a table".to_owned()],
            ),
            (
                "CREATE POLICY x ON pg_class".to_owned(),
                vec!["E|C=42501|M=permission denied: \"pg_class\" is a system catalog".to_owned()],
            ),
            (
                "ALTER RULE x ON pg_settings RENAME TO y".to_owned(),
                vec![
                    "E|C=42704|M=rule \"x\" for relation \"pg_settings\" does not exist".to_owned(),
                ],
            ),
            (
                "ALTER RULE pg_settings_u ON pg_settings RENAME TO pg_settings_n".to_owned(),
                vec![
                    "E|C=42710|M=rule \"pg_settings_n\" for relation \"pg_settings\" already exists"
                        .to_owned(),
                ],
            ),
            (
                "ALTER RULE \"_RETURN\" ON information_schema.tables RENAME TO y".to_owned(),
                vec!["E|C=42P17|M=renaming an ON SELECT rule is not allowed".to_owned()],
            ),
            (
                "ALTER RULE pg_settings_u ON pg_settings RENAME TO y".to_owned(),
                vec![
                    "E|C=0A000|M=changing the rules of system view \"pg_settings\" is not supported"
                        .to_owned(),
                ],
            ),
        ]);
        for (sql, expected) in &cases {
            let output = run_with(engine, budget, sql);
            assert_eq!(&reports(&output), expected, "{sql}");
        }
    });
}
