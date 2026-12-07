-- A utility statement a routine body runs (a DO block, a PL/pgSQL function
-- or procedure, dynamic EXECUTE, an SQL function or procedure) calls
-- PL/pgSQL functions in its defaults, USING clauses, CHECK constraints,
-- generated columns, CREATE TABLE AS and materialized view queries as a
-- top-level one does, and fires table_rewrite where PostgreSQL does: after
-- every subcommand was checked, once per rewritten table, in its order.
-- (pos3ql refuses PL/pgSQL functions in index keys anywhere.)
CREATE TABLE calls (x text);
CREATE FUNCTION g() RETURNS int LANGUAGE plpgsql AS $$
BEGIN RAISE NOTICE 'g()'; INSERT INTO calls VALUES ('g'); RETURN 7; END $$;
CREATE FUNCTION twice(v int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS $$
BEGIN RETURN v * 2; END $$;
CREATE FUNCTION sq(v int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT v * v';
CREATE FUNCTION positive(v int) RETURNS boolean LANGUAGE plpgsql AS $$
BEGIN RAISE NOTICE 'positive(%)', v; RETURN v > 0; END $$;
CREATE FUNCTION boom(v int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN RAISE EXCEPTION 'boom %', v USING DETAIL = 'from boom'; END $$;
CREATE TABLE t (a int);
INSERT INTO t VALUES (1), (2);

DO $$ BEGIN ALTER TABLE t ADD COLUMN c int DEFAULT g(); END $$;
SELECT a, c FROM t ORDER BY a;
DO $$ BEGIN ALTER TABLE t ALTER COLUMN c TYPE bigint USING c + twice(a); END $$;
SELECT a, c FROM t ORDER BY a;
DO $$ BEGIN ALTER TABLE t ADD CONSTRAINT t_a_positive CHECK (positive(a)); END $$;
DO $$ BEGIN ALTER TABLE t ADD COLUMN d int GENERATED ALWAYS AS (twice(a)) STORED; END $$;
DO $$ BEGIN CREATE INDEX t_sq ON t (sq(a)); END $$;
SET enable_seqscan = off;
SELECT a, c, d FROM t WHERE sq(a) = 4;
RESET enable_seqscan;
DO $$ BEGIN CREATE TABLE made AS SELECT a, g() AS v FROM t; END $$;
SELECT a, v FROM made ORDER BY a;
CREATE MATERIALIZED VIEW mv AS SELECT a, twice(a) AS w FROM t WITH NO DATA;
DO $$ BEGIN REFRESH MATERIALIZED VIEW mv; END $$;
SELECT a, w FROM mv ORDER BY a;
DO $$ BEGIN ANALYZE t; END $$;
SELECT x, count(*) FROM calls GROUP BY x ORDER BY x;

-- A PL/pgSQL function, a procedure, dynamic EXECUTE and nested routines.
CREATE FUNCTION add_column(name text) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
  EXECUTE format('ALTER TABLE t ADD COLUMN %I int DEFAULT g() + 1', name);
  RETURN name;
END $$;
SELECT add_column('e');
CREATE PROCEDURE retype(name text) LANGUAGE plpgsql AS $$
BEGIN
  EXECUTE format('ALTER TABLE t ALTER COLUMN %I TYPE numeric USING %I + g()', name, name);
  RAISE NOTICE 'retyped %', name;
END $$;
CALL retype('e');
CREATE FUNCTION outer_call() RETURNS text LANGUAGE plpgsql AS $$
BEGIN RETURN add_column('f') || ' ' || add_column('h'); END $$;
SELECT outer_call();
DO $$ BEGIN PERFORM outer_call(); EXCEPTION WHEN duplicate_column THEN
  RAISE NOTICE 'caught %', SQLERRM; END $$;
SELECT a, c, d, e, f, h FROM t ORDER BY a;
CREATE FUNCTION sql_alter() RETURNS void LANGUAGE sql AS $$
  ALTER TABLE t ADD COLUMN i int DEFAULT g() * 10;
$$;
SELECT sql_alter();
CREATE PROCEDURE sql_retype() LANGUAGE sql AS $$
  ALTER TABLE t ALTER COLUMN i TYPE bigint USING i + g();
$$;
CALL sql_retype();
SELECT a, i FROM t ORDER BY a;

-- Errors keep their context lines; an EXCEPTION block rolls the statement
-- and everything it ran back to the block's start.
DO $$ BEGIN ALTER TABLE t ADD COLUMN j int DEFAULT boom(3); END $$;
DO $$
BEGIN
  ALTER TABLE t ADD COLUMN j int DEFAULT g();
  ALTER TABLE t ADD COLUMN k int DEFAULT boom(1);
EXCEPTION WHEN raise_exception THEN
  RAISE NOTICE 'caught % (%)', SQLERRM, SQLSTATE;
END $$;
SELECT count(*) FROM pg_attribute WHERE attrelid = 't'::regclass AND attname IN ('j', 'k');
DO $$ BEGIN ALTER TABLE t ADD CONSTRAINT t_never CHECK (positive(-a)); END $$;
DO $$ BEGIN ALTER TABLE t ALTER COLUMN c TYPE int USING boom(c::int); END $$;

-- table_rewrite with its reason, ddl_command_start and ddl_command_end.
CREATE FUNCTION on_rewrite() RETURNS event_trigger LANGUAGE plpgsql AS $$
BEGIN
  RAISE NOTICE 'rewrite % reason %', pg_event_trigger_table_rewrite_oid()::regclass,
    pg_event_trigger_table_rewrite_reason();
  INSERT INTO calls VALUES ('rewrite ' || pg_event_trigger_table_rewrite_oid()::regclass);
END $$;
CREATE FUNCTION on_start() RETURNS event_trigger LANGUAGE plpgsql AS $$
BEGIN RAISE NOTICE 'start %', tg_tag; END $$;
CREATE FUNCTION on_end() RETURNS event_trigger LANGUAGE plpgsql AS $$
BEGIN RAISE NOTICE 'end %', tg_tag; END $$;
CREATE EVENT TRIGGER rewrites ON table_rewrite EXECUTE FUNCTION on_rewrite();
CREATE EVENT TRIGGER starts ON ddl_command_start
  WHEN TAG IN ('ALTER TABLE', 'CREATE INDEX') EXECUTE FUNCTION on_start();
CREATE EVENT TRIGGER ends ON ddl_command_end
  WHEN TAG IN ('ALTER TABLE', 'CREATE INDEX') EXECUTE FUNCTION on_end();
TRUNCATE calls;
DO $$ BEGIN ALTER TABLE t ADD COLUMN l int DEFAULT g(); END $$;
DO $$ BEGIN ALTER TABLE t ADD COLUMN m int DEFAULT g(), ALTER COLUMN missing TYPE bigint; END $$;
DO $$ BEGIN ALTER TABLE t ALTER COLUMN missing TYPE bigint, ADD COLUMN m int DEFAULT g(); END $$;
DO $$ BEGIN ALTER TABLE t ADD COLUMN m int DEFAULT 1, ADD COLUMN m int; END $$;
DO $$ BEGIN ALTER TABLE t ALTER COLUMN l TYPE bigint USING l + g(), ADD COLUMN n float8 DEFAULT random(); END $$;
DO $$ BEGIN ALTER TABLE t ADD COLUMN o int DEFAULT 5; END $$;
DO $$ BEGIN ALTER TABLE t SET UNLOGGED; ALTER TABLE t SET LOGGED; END $$;
DO $$ BEGIN CREATE INDEX t_l ON t (l); END $$;
SELECT add_column('p');
CALL retype('p');
SELECT sql_alter();
CALL sql_retype();
DO $$
BEGIN
  ALTER TABLE t ADD COLUMN q int DEFAULT g();
  ALTER TABLE t ADD COLUMN r int DEFAULT boom(2);
EXCEPTION WHEN raise_exception THEN
  RAISE NOTICE 'caught %', SQLERRM;
END $$;
DO $$ BEGIN ALTER TABLE t ADD COLUMN q int DEFAULT g(); ALTER TABLE t DROP COLUMN q; END $$;
SELECT x FROM calls ORDER BY x COLLATE "C";
CREATE TABLE pt (a int, b int) PARTITION BY RANGE (a);
CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10);
CREATE TABLE pt2 PARTITION OF pt FOR VALUES FROM (10) TO (20);
INSERT INTO pt VALUES (1, 1), (11, 11);
DO $$ BEGIN ALTER TABLE pt ALTER COLUMN b TYPE bigint USING b + g(); END $$;
DO $$ BEGIN ALTER TABLE pt ADD COLUMN c int DEFAULT g(), ALTER COLUMN b TYPE int; END $$;
CREATE TABLE parent (a int);
CREATE TABLE child (b int) INHERITS (parent);
INSERT INTO child VALUES (1, 2);
DO $$ BEGIN ALTER TABLE parent ALTER COLUMN a TYPE bigint USING a + g(); END $$;
DO $$ BEGIN ALTER TABLE ONLY parent ADD COLUMN z int DEFAULT 1; END $$;
SELECT a, b, c FROM pt ORDER BY a;
SELECT a, b FROM child;
DROP EVENT TRIGGER starts;
DROP EVENT TRIGGER ends;

-- A default an ALTER calls runs an ALTER of another table; a row trigger
-- runs one through EXECUTE.
CREATE TABLE side (a int);
INSERT INTO side VALUES (1);
CREATE FUNCTION widen() RETURNS int LANGUAGE plpgsql AS $$
BEGIN
  RAISE NOTICE 'widen';
  ALTER TABLE side ADD COLUMN w int DEFAULT g();
  RETURN 1;
END $$;
CREATE TABLE main (a int);
INSERT INTO main VALUES (1), (2);
ALTER TABLE main ADD COLUMN m int DEFAULT widen();
DO $$ BEGIN ALTER TABLE main ADD COLUMN m2 int DEFAULT widen(); END $$;
SELECT a FROM side;
CREATE TABLE log (a int);
INSERT INTO log VALUES (5);
CREATE FUNCTION on_insert() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  EXECUTE format('ALTER TABLE log ADD COLUMN c%s int DEFAULT g() + %s', NEW.a, NEW.a);
  RETURN NEW;
END $$;
CREATE TABLE src (a int);
CREATE TRIGGER src_insert AFTER INSERT ON src FOR EACH ROW EXECUTE FUNCTION on_insert();
INSERT INTO src VALUES (1), (2);
SELECT a, c1, c2 FROM log;

-- A failing table_rewrite trigger rolls back with the block that caught it.
CREATE FUNCTION failing_rewrite() RETURNS event_trigger LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO calls VALUES ('failing');
  RAISE EXCEPTION 'no rewrite of %', pg_event_trigger_table_rewrite_oid()::regclass;
END $$;
CREATE EVENT TRIGGER failing ON table_rewrite EXECUTE FUNCTION failing_rewrite();
TRUNCATE calls;
DO $$
BEGIN
  ALTER TABLE main ADD COLUMN z int DEFAULT g();
EXCEPTION WHEN raise_exception THEN
  RAISE NOTICE 'caught %', SQLERRM;
END $$;
SELECT count(*) FROM calls;
ALTER TABLE main ADD COLUMN z int DEFAULT g();
DO $$ BEGIN ALTER TABLE main ADD COLUMN z int DEFAULT g(); END $$;
DROP EVENT TRIGGER failing;

-- An ALTER checks only the CHECK constraints it adds or rebuilds against the
-- rows, at top level as in a routine body; a rebuilt one resolves its
-- functions again for the new column type, before the rewrite.
CREATE TABLE ck (a int, b int CHECK (positive(b)));
INSERT INTO ck VALUES (1, 1), (2, 2);
ALTER TABLE ck ADD CONSTRAINT ck_a CHECK (positive(a));
DO $$ BEGIN ALTER TABLE ck ADD CONSTRAINT ck_a2 CHECK (positive(a)); END $$;
ALTER TABLE ck ADD COLUMN o int DEFAULT 5, ADD COLUMN p float8 DEFAULT random();
DO $$ BEGIN ALTER TABLE ck ADD COLUMN q float8 DEFAULT random(); END $$;
ALTER TABLE ck DROP COLUMN p;
ALTER TABLE ck ALTER COLUMN o TYPE bigint;
ALTER TABLE ck ALTER COLUMN b TYPE bigint;
DO $$ BEGIN ALTER TABLE ck ALTER COLUMN a TYPE bigint; END $$;
CREATE FUNCTION positive(v bigint) RETURNS boolean LANGUAGE plpgsql AS $$
BEGIN RAISE NOTICE 'positive(%::bigint)', v; RETURN v > 0; END $$;
DO $$ BEGIN ALTER TABLE ck ALTER COLUMN b TYPE bigint USING b + g(); END $$;
INSERT INTO ck (a, b) VALUES (3, 3);
ALTER TABLE ck DROP CONSTRAINT ck_a2, ADD CONSTRAINT ck_a2 CHECK (positive(a));
ALTER TABLE ck ALTER COLUMN a SET NOT NULL, ADD CONSTRAINT ck_o CHECK (positive(o::int)) NOT VALID;
DO $$ BEGIN ALTER TABLE ck VALIDATE CONSTRAINT ck_o; END $$;
ALTER TABLE ck ADD COLUMN r int DEFAULT 1 CHECK (positive(r)), ADD CONSTRAINT ck_q CHECK (q >= 0);
ALTER TABLE ck SET UNLOGGED;
SELECT a, b, o, r FROM ck ORDER BY a;
-- A written row's checks run in name order.
CREATE TABLE named (a int CONSTRAINT z CHECK (positive(a)),
  b int CONSTRAINT y CHECK (positive(b + 10)));
INSERT INTO named VALUES (1, 1);
ALTER TABLE named ADD CONSTRAINT m CHECK (positive(a + 100));
INSERT INTO named VALUES (2, 2);
UPDATE named SET a = a + 1;
CREATE FUNCTION sql_ctas() RETURNS void LANGUAGE sql AS $$
  CREATE TABLE made2 AS SELECT a, g() AS v FROM ck;
$$;
SELECT sql_ctas();
SELECT a, v FROM made2 ORDER BY a;
DROP EVENT TRIGGER rewrites;
