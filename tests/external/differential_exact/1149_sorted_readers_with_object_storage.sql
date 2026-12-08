-- Sorted readers return their rows as PostgreSQL computes them, with or
-- without object storage: a sort reads its whole input at its first row,
-- then returns the rows one at a time, so output computed after the sort, a
-- write's row triggers and a later reader of the same WITH query run
-- between the sorted rows. With object storage on, a sort past work_mem
-- writes its rows to external runs and still returns them one at a time.
CREATE TABLE s (k int);
INSERT INTO s VALUES (1), (2), (3);
CREATE TABLE t (n int);
CREATE TABLE t2 (k int, n bigint);
CREATE SEQUENCE q;
CREATE FUNCTION f() RETURNS int LANGUAGE sql VOLATILE AS $$ SELECT count(*)::int FROM t $$;
CREATE FUNCTION note(x int) RETURNS int LANGUAGE plpgsql VOLATILE AS $$ BEGIN RAISE NOTICE 'note %', x; RETURN x; END $$;
CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'trigger % sees %', NEW.n, (SELECT count(*) FROM t); RETURN NEW; END $$;
-- A WITH query's sorted reader after an unsorted one: each row is computed
-- when a reader first pulls it, and the written rows are counted by f().
WITH c AS (SELECT f() AS n FROM s) INSERT INTO t SELECT n FROM c UNION ALL (SELECT n + 10 FROM c ORDER BY 1 DESC);
SELECT n FROM t ORDER BY n;
TRUNCATE t;
-- The limited reader computes one row; the sort computes the rest at once.
WITH c AS (SELECT f() AS n FROM s) INSERT INTO t (SELECT n FROM c LIMIT 1) UNION ALL (SELECT n + 10 FROM c ORDER BY 1 DESC);
SELECT n FROM t ORDER BY n;
TRUNCATE t;
-- A sorted source reads its whole input before the first row is written.
WITH c AS (SELECT f() AS n FROM s) INSERT INTO t SELECT n FROM c ORDER BY n DESC;
SELECT n FROM t ORDER BY n;
TRUNCATE t;
-- Volatile output runs after the sort, between the written rows.
CREATE TRIGGER t_before BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg();
WITH c AS (SELECT k FROM s) INSERT INTO t SELECT note(k) FROM c ORDER BY k DESC;
INSERT INTO t SELECT note(k) FROM s ORDER BY k DESC;
-- DISTINCT ON keeps each first sorted row, then its output runs as it is
-- written: each note precedes its own row's trigger.
WITH c AS (SELECT k FROM s) INSERT INTO t SELECT DISTINCT ON (k % 2) note(k) FROM c ORDER BY k % 2, k DESC;
INSERT INTO t SELECT DISTINCT ON (k % 2) note(k) FROM s ORDER BY k % 2, k DESC;
DROP TRIGGER t_before ON t;
TRUNCATE t;
WITH c AS (SELECT k FROM s) INSERT INTO t2 SELECT k, nextval('q') FROM c ORDER BY k DESC RETURNING *;
SELECT nextval('q');
-- A main query's sorted reader of a WITH query a limited reader paused.
WITH w AS (SELECT note(k) AS x FROM s) SELECT x FROM (SELECT x FROM w LIMIT 1) a UNION ALL (SELECT x * 10 FROM w ORDER BY x DESC);
WITH w AS (SELECT note(k) AS x FROM s) SELECT x, nextval('q') FROM w ORDER BY x DESC LIMIT 2;
-- A WITH query that sorts runs its output after the sort, as each row is
-- first read; a later reader continues the same run.
WITH w AS (SELECT note(k) AS x FROM s ORDER BY k DESC) SELECT x FROM (SELECT x FROM w LIMIT 1) a UNION ALL SELECT x FROM w;
WITH w AS (SELECT k, note(k) AS x FROM s ORDER BY k) SELECT x FROM (SELECT x FROM w LIMIT 2) a UNION ALL SELECT x * 10 FROM w;
SELECT nextval('q');
-- Cursors over sorted queries run their postponed output as they fetch.
BEGIN;
DECLARE c1 CURSOR FOR SELECT k, note(k), nextval('q') FROM s ORDER BY k DESC;
FETCH 1 FROM c1;
FETCH 1 FROM c1;
FETCH ALL FROM c1;
FETCH 1 FROM c1;
COMMIT;
SELECT nextval('q');
-- Larger inputs sort past work_mem; with object storage on they spill to
-- runs, which a driven write, a cursor and a paused WITH run read back.
SET work_mem = '64kB';
CREATE TABLE big (id int, h text);
INSERT INTO big SELECT g, md5(g::text) FROM generate_series(1, 500) g;
INSERT INTO big SELECT g, md5(g::text) FROM generate_series(501, 1000) g;
INSERT INTO big SELECT g, md5(g::text) FROM generate_series(1001, 1500) g;
INSERT INTO big SELECT g, md5(g::text) FROM generate_series(1501, 2000) g;
CREATE TABLE sink (pos int, id int, h text);
CREATE SEQUENCE pos;
CREATE FUNCTION sink_note() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.pos % 500 = 1 THEN RAISE NOTICE 'sink row % is % and sees %', NEW.pos, NEW.id, (SELECT count(*) FROM sink); END IF; RETURN NEW; END $$;
CREATE TRIGGER sink_before BEFORE INSERT ON sink FOR EACH ROW EXECUTE FUNCTION sink_note();
WITH c AS (SELECT id, h FROM big) INSERT INTO sink SELECT nextval('pos'), id, h FROM c ORDER BY h DESC, id;
SELECT count(*), count(DISTINCT pos), min(pos), max(pos) FROM sink;
SELECT pos, id, left(h, 12) FROM sink WHERE pos IN (1, 2, 1000, 1999, 2000) ORDER BY pos;
SELECT count(*) FROM sink a JOIN sink b ON a.pos + 1 = b.pos WHERE a.h < b.h;
TRUNCATE sink;
SELECT setval('pos', 1, false);
-- A WITH query with calls read by a limited and a sorted reader: the sorted
-- reader computes the rows the limited one left, then the rows are written
-- in sorted order, the trigger seeing those written before.
CREATE FUNCTION next_pos() RETURNS bigint LANGUAGE sql VOLATILE AS $$ SELECT nextval('pos') $$;
WITH c AS (SELECT id, h, next_pos() AS p FROM big) INSERT INTO sink (SELECT p, id, h FROM c LIMIT 3) UNION ALL (SELECT p, id, h FROM c ORDER BY h DESC, id);
SELECT count(*), count(DISTINCT pos), min(pos), max(pos), count(DISTINCT id) FROM sink;
SELECT nextval('pos');
TRUNCATE sink;
SELECT setval('pos', 1, false);
WITH c AS (SELECT id, h FROM big) INSERT INTO sink SELECT DISTINCT ON (id % 500) nextval('pos'), id, h FROM c ORDER BY id % 500, h;
SELECT count(*), min(pos), max(pos) FROM sink;
SELECT pos, id, left(h, 12) FROM sink WHERE pos IN (1, 250, 500) ORDER BY pos;
BEGIN;
DECLARE c2 CURSOR FOR SELECT id, left(h, 10), nextval('q') FROM big ORDER BY h, id;
FETCH 3 FROM c2;
FETCH 2 FROM c2;
MOVE 1990 IN c2;
FETCH ALL FROM c2;
COMMIT;
SELECT nextval('q');
WITH w AS (SELECT id, note(id) AS x, h FROM big WHERE id % 400 = 0) SELECT x FROM (SELECT x FROM w LIMIT 2) a UNION ALL (SELECT x FROM w ORDER BY h DESC);
WITH c AS (SELECT id, h FROM big) INSERT INTO t SELECT id FROM c WHERE id % 200 = 0 ORDER BY h DESC RETURNING n;
WITH w AS (SELECT id, nextval('q') AS n FROM big ORDER BY h DESC) SELECT a.id, a.n FROM (SELECT id, n FROM w LIMIT 3) a UNION ALL (SELECT id, n FROM w OFFSET 1998);
SELECT nextval('q');
RESET work_mem;
