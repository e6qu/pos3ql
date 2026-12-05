-- LIKE copies a view's or composite type's columns: names, types, typmods
-- and collations, never NOT NULL; a view's defaults and both kinds' column
-- comments when asked.
CREATE TABLE lb (a int NOT NULL DEFAULT 7, b text COLLATE "C" CHECK (b <> ''), c varchar(5));
CREATE VIEW lv AS SELECT a, b, c, a + 1 AS d FROM lb;
ALTER VIEW lv ALTER COLUMN d SET DEFAULT 42;
COMMENT ON COLUMN lv.c IS 'view c';
CREATE TYPE lc AS (x int, y numeric(6,2), z text COLLATE "POSIX");
COMMENT ON COLUMN lc.y IS 'type y';
COMMENT ON TYPE lc IS 'the type';
CREATE TABLE t1 (LIKE lv INCLUDING ALL);
SELECT attname, format_type(atttypid, atttypmod), attnotnull, pg_get_expr(adbin, adrelid), collname, col_description(attrelid, attnum)
  FROM pg_attribute LEFT JOIN pg_attrdef ON adrelid = attrelid AND adnum = attnum
  LEFT JOIN pg_collation c ON c.oid = attcollation AND attcollation <> 100
  WHERE attrelid = 't1'::regclass AND attnum > 0 ORDER BY attnum;
CREATE TABLE t2 (k int, LIKE lc INCLUDING ALL, w int);
SELECT attname, format_type(atttypid, atttypmod), attnotnull, collname, col_description(attrelid, attnum)
  FROM pg_attribute LEFT JOIN pg_collation c ON c.oid = attcollation AND attcollation <> 100
  WHERE attrelid = 't2'::regclass AND attnum > 0 ORDER BY attnum;
CREATE TABLE t3 (LIKE lv);
SELECT attname, pg_get_expr(adbin, adrelid), col_description(attrelid, attnum)
  FROM pg_attribute LEFT JOIN pg_attrdef ON adrelid = attrelid AND adnum = attnum
  WHERE attrelid = 't3'::regclass AND attnum > 0 ORDER BY attnum;
CREATE TABLE t4 (LIKE lv INCLUDING DEFAULTS INCLUDING COMMENTS);
INSERT INTO t4 (a) VALUES (1) RETURNING *;
CREATE TABLE t5 (a int, LIKE lv);
CREATE TABLE t6 (LIKE lc, LIKE lv);
SELECT count(*) FROM pg_attribute WHERE attrelid = 't6'::regclass AND attnum > 0;
CREATE VIEW dv AS SELECT 1 AS a, 'x'::text AS b;
ALTER VIEW dv ALTER COLUMN b SET DEFAULT 'q' || 'r';
CREATE TABLE t7 (LIKE dv INCLUDING DEFAULTS);
INSERT INTO t7 (a) VALUES (1) RETURNING *;
SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 't7'::regclass;
CREATE TYPE lc2 AS (p lc, q lc[]);
CREATE TABLE t8 (LIKE lc2);
SELECT attname, format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 't8'::regclass AND attnum > 0 ORDER BY attnum;
CREATE TYPE lc4 AS (x int, y int, z int);
ALTER TYPE lc4 DROP ATTRIBUTE y;
CREATE TABLE t9 (LIKE lc4);
SELECT attname FROM pg_attribute WHERE attrelid = 't9'::regclass AND attnum > 0 ORDER BY attnum;

-- A composite type's attribute comment belongs to its relation and goes
-- with the attribute and the type.
SELECT objoid = 'lc'::regclass, classoid::regclass, objsubid, description FROM pg_description
  WHERE objoid IN ('lc'::regclass, 'lc'::regtype) ORDER BY description;
SELECT obj_description('lc'::regtype, 'pg_type'), col_description('lc'::regclass, 2);
COMMENT ON COLUMN lc.nope IS 'x';
CREATE TYPE lk AS (x int, y int, z text);
COMMENT ON COLUMN lk.y IS 'lk y';
ALTER TYPE lk RENAME TO lk_r;
SELECT col_description('lk_r'::regclass, 2);
ALTER TYPE lk_r DROP ATTRIBUTE y;
SELECT count(*) FROM pg_description WHERE description = 'lk y';
BEGIN;
COMMENT ON COLUMN lk_r.z IS 'zz';
ROLLBACK;
SELECT count(*) FROM pg_description WHERE description = 'zz';
COMMENT ON COLUMN lk_r.z IS 'zz';
DROP TYPE lk_r;
SELECT count(*) FROM pg_description WHERE description = 'zz';

-- ALTER TYPE's attribute actions name a relation.
CREATE TYPE en AS ENUM ('a');
CREATE TABLE tt (a int);
CREATE VIEW vw AS SELECT 1 AS a;
CREATE SEQUENCE sq;
ALTER TYPE en DROP ATTRIBUTE y;
ALTER TYPE en RENAME ATTRIBUTE y TO q;
ALTER TYPE tt DROP ATTRIBUTE a;
ALTER TYPE tt RENAME ATTRIBUTE a TO q;
SELECT attname FROM pg_attribute WHERE attrelid = 'tt'::regclass AND attnum > 0;
ALTER TYPE vw ADD ATTRIBUTE b int;
ALTER TYPE vw RENAME ATTRIBUTE a TO q;
SELECT attname FROM pg_attribute WHERE attrelid = 'vw'::regclass AND attnum > 0;
ALTER TYPE sq ADD ATTRIBUTE b int;
ALTER TYPE sq RENAME ATTRIBUTE a TO b;
ALTER TYPE pg_class ADD ATTRIBUTE b int;
ALTER TYPE pg_class RENAME ATTRIBUTE relname TO b;
ALTER TYPE public.nope ADD ATTRIBUTE b int;
ALTER TYPE nosch.nope ADD ATTRIBUTE b int;
ALTER TYPE nope ALTER ATTRIBUTE y TYPE int;
ALTER TYPE int4 RENAME ATTRIBUTE y TO q;
ALTER TYPE nope RENAME TO q;
ALTER TYPE tt RENAME ATTRIBUTE nope TO b;

-- VACUUM VERBOSE and ANALYZE VERBOSE report each relation in PostgreSQL's
-- order and layout; their figures are each server's own.
CREATE TABLE va (a int PRIMARY KEY, b int);
INSERT INTO va SELECT g, g FROM generate_series(1, 20) g;
CREATE INDEX va_b ON va (b);
ANALYZE VERBOSE va;
VACUUM VERBOSE va;
VACUUM (VERBOSE, ANALYZE) va;
ANALYZE VERBOSE va (a);
DELETE FROM va WHERE a <= 10;
VACUUM VERBOSE va;
VACUUM (VERBOSE, INDEX_CLEANUP on) va;
VACUUM (VERBOSE, FULL) va;
CREATE TABLE vp (a int) PARTITION BY RANGE (a);
CREATE TABLE vp1 PARTITION OF vp FOR VALUES FROM (0) TO (10);
CREATE TABLE vp2 PARTITION OF vp FOR VALUES FROM (10) TO (20);
INSERT INTO vp VALUES (1), (15);
ANALYZE VERBOSE vp;
VACUUM VERBOSE vp;
VACUUM (VERBOSE, ANALYZE) vp;
VACUUM (VERBOSE, ANALYZE) ONLY vp;
VACUUM ONLY vp, ONLY vp1;
ANALYZE ONLY vp;
CREATE TABLE vn (a int);
VACUUM (VERBOSE, INDEX_CLEANUP off) vn;
VACUUM (VERBOSE, FREEZE) vn;
VACUUM (VERBOSE, DISABLE_PAGE_SKIPPING) vn;
VACUUM (VERBOSE, PROCESS_MAIN false, ANALYZE) vn;
CREATE TABLE ip (a int);
CREATE TABLE ic (b int) INHERITS (ip);
INSERT INTO ip VALUES (1);
INSERT INTO ic VALUES (2, 3);
ANALYZE VERBOSE ip;
VACUUM (VERBOSE, ANALYZE) ip;
ANALYZE VERBOSE ONLY ip;
CREATE TABLE pe (a int) PARTITION BY LIST (a);
ANALYZE VERBOSE pe;
VACUUM (VERBOSE, ANALYZE) pe;
CREATE MATERIALIZED VIEW mvv AS SELECT 1 AS x;
VACUUM VERBOSE mvv;
ANALYZE VERBOSE mvv;
CREATE TABLE tw (a int, b text);
VACUUM (VERBOSE, ANALYZE) tw;
VACUUM (VERBOSE, PROCESS_TOAST false) tw;
VACUUM (VERBOSE, PROCESS_MAIN false) tw;
VACUUM (VERBOSE, ANALYZE) va, vn;
