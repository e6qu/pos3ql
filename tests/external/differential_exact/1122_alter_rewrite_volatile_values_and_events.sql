-- An ALTER TABLE rewrite computes each row's volatile value once, also when
-- a PL/pgSQL default or USING expression makes the statement run again:
-- random() after setseed gives PostgreSQL's sequence, and an index over the
-- new column finds every row. A PL/pgSQL default's writes all stay.
CREATE FUNCTION pl(v int) RETURNS int LANGUAGE plpgsql VOLATILE AS $$ BEGIN RETURN v; END $$;
CREATE TABLE t (a int, b int);
INSERT INTO t VALUES (1, 1), (2, 2), (3, 3);
SELECT setseed(0.5);
ALTER TABLE t ADD COLUMN d float8 DEFAULT random(), ADD COLUMN q int DEFAULT pl(1);
SELECT a, d FROM t ORDER BY a;
SELECT setseed(0.5);
SELECT random() FROM generate_series(1, 3);
CREATE INDEX t_d ON t (d);
SELECT setseed(0.25);
ALTER TABLE t ALTER COLUMN d TYPE float8 USING random() + pl(a);
SELECT a, d FROM t ORDER BY a;
SET enable_seqscan = off;
SELECT count(*) FROM t WHERE d > 0;
RESET enable_seqscan;
ALTER TABLE t ADD COLUMN e uuid DEFAULT gen_random_uuid(),
  ALTER COLUMN b TYPE bigint USING b + (random() * 0)::int + pl(0);
SELECT count(DISTINCT e), sum(b) FROM t;
-- Timestamp values have microsecond resolution. Separate reads can tie.
CREATE FUNCTION rewrite_clock() RETURNS timestamptz LANGUAGE plpgsql VOLATILE AS $$
BEGIN PERFORM pg_sleep(0.001); RETURN clock_timestamp(); END $$;
ALTER TABLE t ADD COLUMN f timestamptz DEFAULT rewrite_clock();
SELECT count(DISTINCT f) FROM t;
ALTER TABLE t ADD COLUMN g int GENERATED ALWAYS AS IDENTITY;
ALTER TABLE t ADD COLUMN h bigserial;
ALTER TABLE t ADD COLUMN i int GENERATED ALWAYS AS (a * 10) STORED;
SELECT a, b, g, h, i FROM t ORDER BY a;
CREATE TABLE calls (x int);
CREATE FUNCTION logged(v int) RETURNS int LANGUAGE plpgsql VOLATILE AS $$
BEGIN INSERT INTO calls VALUES (v); RETURN v * 10; END $$;
ALTER TABLE t ADD COLUMN j int DEFAULT logged(7);
SELECT a, j FROM t ORDER BY a;
SELECT count(*) FROM calls;

-- table_rewrite fires where PostgreSQL rewrites a table, with its reason:
-- 1 a persistence change, 2 a new column computed for every row, 4 a
-- column whose values change, ORed; for each partition and inheritance
-- child, never for a partitioned table, and not when a subcommand fails
-- before the rewrite.
CREATE FUNCTION on_rewrite() RETURNS event_trigger LANGUAGE plpgsql AS $$
BEGIN
  RAISE NOTICE 'rewrite % reason %', pg_event_trigger_table_rewrite_oid()::regclass,
    pg_event_trigger_table_rewrite_reason();
  INSERT INTO calls VALUES (-pg_event_trigger_table_rewrite_reason());
END $$;
CREATE FUNCTION on_start() RETURNS event_trigger LANGUAGE plpgsql AS $$
BEGIN RAISE NOTICE 'start %', tg_tag; END $$;
CREATE FUNCTION on_end() RETURNS event_trigger LANGUAGE plpgsql AS $$
BEGIN RAISE NOTICE 'end %', tg_tag; END $$;
CREATE EVENT TRIGGER rewrites ON table_rewrite EXECUTE FUNCTION on_rewrite();
CREATE EVENT TRIGGER starts ON ddl_command_start WHEN TAG IN ('ALTER TABLE')
  EXECUTE FUNCTION on_start();
CREATE EVENT TRIGGER ends ON ddl_command_end WHEN TAG IN ('ALTER TABLE')
  EXECUTE FUNCTION on_end();
CREATE FUNCTION noisy(v int) RETURNS int LANGUAGE plpgsql VOLATILE AS $$
BEGIN RAISE NOTICE 'noisy(%)', v; RETURN v; END $$;
CREATE TABLE r (a int, b int);
INSERT INTO r VALUES (1, 1), (2, 2), (3, 3);
TRUNCATE calls;
ALTER TABLE r ADD COLUMN c float8 DEFAULT random();
ALTER TABLE r ADD COLUMN d int DEFAULT 5;
ALTER TABLE r ADD COLUMN e timestamptz DEFAULT now();
ALTER TABLE r ADD COLUMN f int GENERATED ALWAYS AS (a * 2) STORED;
ALTER TABLE r ADD COLUMN fv int GENERATED ALWAYS AS (a * 3) VIRTUAL;
ALTER TABLE r ADD COLUMN g int GENERATED ALWAYS AS IDENTITY;
ALTER TABLE r ADD COLUMN h serial;
CREATE DOMAIN positive AS int CHECK (VALUE > 0);
CREATE DOMAIN plain AS int;
ALTER TABLE r ADD COLUMN l positive;
ALTER TABLE r ADD COLUMN m plain;
ALTER TABLE r ADD COLUMN IF NOT EXISTS c float8 DEFAULT random();
ALTER TABLE r ALTER COLUMN b TYPE bigint;
ALTER TABLE r ALTER COLUMN b TYPE bigint USING noisy(b::int);
ALTER TABLE r ALTER COLUMN m TYPE positive;
ALTER TABLE r ALTER COLUMN d TYPE plain;
ALTER TABLE r ALTER COLUMN f SET EXPRESSION AS (a * 4);
ALTER TABLE r ALTER COLUMN fv SET EXPRESSION AS (a * 5);
ALTER TABLE r DROP COLUMN e;
ALTER TABLE r SET UNLOGGED;
ALTER TABLE r SET UNLOGGED;
ALTER TABLE r SET LOGGED;
ALTER TABLE r SET ACCESS METHOD heap;
ALTER TABLE r ADD COLUMN n int DEFAULT 1, ALTER COLUMN d TYPE bigint;
ALTER TABLE r ADD COLUMN o int DEFAULT noisy(4), ALTER COLUMN d TYPE int;
ALTER TABLE r ALTER COLUMN b TYPE text USING missing_column;
ALTER TABLE r ADD COLUMN p int DEFAULT random()::int, ADD COLUMN p int;
ALTER TABLE r RENAME COLUMN a TO b;
SELECT a, b, d, f, fv, g, h, n, o FROM r ORDER BY a;
SELECT x FROM calls ORDER BY x;
CREATE TABLE pt (a int, b int) PARTITION BY RANGE (a);
CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10);
CREATE TABLE pt2 PARTITION OF pt FOR VALUES FROM (10) TO (20);
INSERT INTO pt VALUES (1, 1), (11, 11);
ALTER TABLE pt ALTER COLUMN b TYPE bigint;
ALTER TABLE pt ADD COLUMN c float8 DEFAULT random();
CREATE TABLE parent (a int);
CREATE TABLE child (b int) INHERITS (parent);
ALTER TABLE parent ALTER COLUMN a TYPE bigint;
ALTER TABLE ONLY parent ADD COLUMN z int DEFAULT 1;
ALTER TABLE parent ADD COLUMN y float8 DEFAULT random();
CREATE TEMP TABLE tt (a int);
ALTER TABLE tt ALTER COLUMN a TYPE bigint;
ALTER TABLE tt ADD COLUMN b float8 DEFAULT random();
CREATE UNLOGGED TABLE ut (a int);
ALTER TABLE ut SET LOGGED;
DROP EVENT TRIGGER rewrites;
DROP EVENT TRIGGER starts;
DROP EVENT TRIGGER ends;
