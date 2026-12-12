-- An ordinary WITH query read by a data-modifying WITH query and by the
-- main statement runs once, as PostgreSQL's CTE Scans of one statement
-- share its tuplestore: each row is computed when a reader first reads
-- it, and a later reader reads the stored rows instead of running the
-- query's calls again.
CREATE TABLE s (k int);
INSERT INTO s VALUES (1), (2), (3);
CREATE TABLE t (k int, n bigint);
CREATE TABLE log (n bigint);
CREATE FUNCTION cnt() RETURNS bigint LANGUAGE sql VOLATILE AS $$ SELECT count(*) FROM t $$;
CREATE FUNCTION pcnt() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$ DECLARE c bigint; BEGIN SELECT count(*) INTO c FROM t; RAISE NOTICE 'pcnt sees %', c; RETURN c; END $$;
-- The write's rows compute the query's rows one at a time; the main
-- statement's sum reads the stored rows: 0 + 1 + 2.
WITH c AS (SELECT k, cnt() AS n FROM s), w AS (INSERT INTO t SELECT k, n FROM c RETURNING n) INSERT INTO log SELECT n FROM w UNION ALL SELECT sum(n) FROM c;
SELECT n FROM log ORDER BY n;
SELECT k, n FROM t ORDER BY k;
TRUNCATE t, log;
-- The main statement reads the query whole first; the write then reads the
-- rows it stored.
WITH c AS (SELECT k, cnt() AS n FROM s), w AS (INSERT INTO t SELECT k, n FROM c RETURNING n) INSERT INTO log SELECT sum(n) FROM c UNION ALL SELECT n FROM w;
SELECT n FROM log ORDER BY n;
SELECT k, n FROM t ORDER BY k;
TRUNCATE t, log;
-- A write nothing reads runs after the main statement, over the same rows.
WITH c AS (SELECT k, cnt() AS n FROM s), w AS (INSERT INTO t SELECT k, n + 10 FROM c) INSERT INTO log SELECT n FROM c;
SELECT n FROM log ORDER BY n;
SELECT k, n FROM t ORDER BY k;
TRUNCATE t, log;
-- A call with a notice runs once per row.
WITH c AS (SELECT k, pcnt() AS n FROM s), w AS (INSERT INTO t SELECT k, n FROM c WHERE k <> 2 RETURNING n) INSERT INTO log SELECT n FROM w UNION ALL SELECT n * 10 FROM c;
SELECT n FROM log ORDER BY n;
SELECT k, n FROM t ORDER BY k;
TRUNCATE t, log;
WITH c AS (SELECT k, pcnt() AS n FROM s), w AS (INSERT INTO t SELECT k, n FROM c RETURNING n) INSERT INTO log SELECT n FROM c UNION ALL SELECT n FROM w;
SELECT n FROM log ORDER BY n;
TRUNCATE t, log;
-- A query read through another the write reads is shared too.
WITH c AS (SELECT k, cnt() AS n FROM s), d AS (SELECT k, n + 100 AS n FROM c), w AS (INSERT INTO t SELECT k, n FROM d RETURNING n) INSERT INTO log SELECT n FROM w UNION ALL SELECT sum(n) FROM c;
SELECT n FROM log ORDER BY n;
SELECT k, n FROM t ORDER BY k;
TRUNCATE t, log;
-- So is one that calls a volatile built-in function.
CREATE SEQUENCE q;
WITH c AS (SELECT k, nextval('q') AS n FROM s), w AS (INSERT INTO t SELECT k, n FROM c RETURNING n) INSERT INTO log SELECT n FROM w UNION ALL SELECT sum(n) FROM c;
SELECT n FROM log ORDER BY n;
TRUNCATE t, log;
WITH c AS (SELECT k, nextval('q') AS n FROM s), w AS (INSERT INTO t SELECT k, n FROM c) INSERT INTO log SELECT n FROM c;
SELECT n FROM log ORDER BY n;
SELECT k, n FROM t ORDER BY k;
TRUNCATE t, log;
-- Shapes a driven write reads row by row: a FROM subquery, pulled up or
-- read in place for its LIMIT, a WITH query read once over the shared one,
-- and a join that hashes the query.
ANALYZE s;
CREATE FUNCTION lcnt() RETURNS bigint LANGUAGE sql VOLATILE AS $$ SELECT count(*) FROM log $$;
WITH c AS (SELECT k, lcnt() AS n FROM s) INSERT INTO log SELECT n FROM (SELECT n, k FROM c WHERE k > 1) x UNION ALL SELECT sum(n) FROM c;
SELECT n FROM log ORDER BY n;
TRUNCATE log;
WITH c AS (SELECT k, lcnt() AS n FROM s) INSERT INTO log SELECT n FROM (SELECT n FROM c LIMIT 2) x UNION ALL SELECT sum(n) FROM c;
SELECT n FROM log ORDER BY n;
TRUNCATE log;
WITH c AS (SELECT k, lcnt() AS n FROM s), w AS (INSERT INTO t SELECT k, n FROM (SELECT k, n FROM c LIMIT 2) x RETURNING n) INSERT INTO log SELECT n FROM w UNION ALL SELECT sum(n) FROM c;
SELECT n FROM log ORDER BY n;
SELECT k, n FROM t ORDER BY k;
TRUNCATE t, log;
WITH c AS (SELECT k, lcnt() AS n FROM s), v AS (SELECT n * 10 + k AS n FROM c WHERE k <> 2) INSERT INTO log SELECT n FROM v UNION ALL SELECT sum(n) FROM c;
SELECT n FROM log ORDER BY n;
TRUNCATE log;
WITH c AS (SELECT k, lcnt() AS n FROM s) INSERT INTO log SELECT c.n FROM c JOIN s ON s.k = c.k UNION ALL SELECT sum(n) FROM c;
SELECT n FROM log ORDER BY n;
TRUNCATE log;
