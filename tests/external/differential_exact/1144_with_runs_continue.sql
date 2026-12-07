-- A WITH query PostgreSQL runs once has one run that all its readers share:
-- a CTE Scan pulls the query's next row only when a reader reads past the
-- rows its tuplestore holds, so a reader that stops (LIMIT, EXISTS, a
-- scalar subquery) leaves the run paused, and a later reader continues it.
-- Each row's calls, notices, sequence values and errors happen once, when
-- the first reader reaches the row.
CREATE TABLE t (a int);
INSERT INTO t VALUES (1), (2), (3);
CREATE TABLE s (k int);
INSERT INTO s VALUES (1), (2), (3);
CREATE TABLE u (n int);
INSERT INTO u VALUES (1), (2), (3);
CREATE FUNCTION note(int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'note %', $1; RETURN $1; END $$;
CREATE FUNCTION snote(int) RETURNS int LANGUAGE plpgsql STABLE AS $$ BEGIN RAISE NOTICE 'snote %', $1; RETURN $1; END $$;
CREATE FUNCTION boom(int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN IF $1 > 2 THEN RAISE EXCEPTION 'boom %', $1; END IF; RETURN $1; END $$;
CREATE FUNCTION sdouble(int) RETURNS int LANGUAGE sql IMMUTABLE AS $$ SELECT $1 * 2 $$;
CREATE SEQUENCE q;
-- A LIMIT reader, then a whole reader.
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 3) g) SELECT (SELECT x FROM w LIMIT 1) + (SELECT sum(x) FROM w);
WITH w AS MATERIALIZED (SELECT snote(g) AS x FROM generate_series(1, 3) g) SELECT (SELECT x FROM w LIMIT 1) + (SELECT sum(x) FROM w);
WITH w AS MATERIALIZED (SELECT sdouble(a) AS x FROM t) SELECT (SELECT x FROM w LIMIT 1), (SELECT sum(x) FROM w);
WITH w AS MATERIALIZED (SELECT note(a) * 10 AS x FROM t) SELECT * FROM (SELECT x FROM w LIMIT 1) l, LATERAL (SELECT sum(x) FROM w) s;
-- Readers at different speeds.
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t) SELECT (SELECT x FROM w LIMIT 1), (SELECT x FROM w LIMIT 1 OFFSET 1);
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t) SELECT (SELECT x FROM w LIMIT 1 OFFSET 1), (SELECT x FROM w LIMIT 1), (SELECT x FROM w LIMIT 1 OFFSET 2);
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 4) g) SELECT a, (SELECT x FROM w WHERE x >= a LIMIT 1) FROM t ORDER BY a;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x > a) FROM t ORDER BY a;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 3) g) SELECT (SELECT x FROM w LIMIT 1), note(10), (SELECT sum(x) FROM w);
-- Sequence values and errors only for the rows read.
WITH w AS MATERIALIZED (SELECT nextval('q') AS x FROM generate_series(1, 4) g) SELECT (SELECT x FROM w LIMIT 1), (SELECT x FROM w OFFSET 1 LIMIT 1), (SELECT sum(x) FROM w);
SELECT currval('q');
WITH w AS MATERIALIZED (SELECT nextval('q') AS x FROM t) SELECT (SELECT x FROM w LIMIT 1), (SELECT array_agg(x ORDER BY x) FROM w);
WITH w AS MATERIALIZED (SELECT nextval('q') AS x FROM generate_series(1, 9) g) SELECT (SELECT x FROM w LIMIT 1), (SELECT x FROM w LIMIT 1 OFFSET 2);
SELECT currval('q');
WITH w AS MATERIALIZED (SELECT boom(g) AS x FROM generate_series(1, 5) g) SELECT (SELECT x FROM w LIMIT 1), (SELECT x FROM w OFFSET 1 LIMIT 1);
WITH w AS MATERIALIZED (SELECT boom(g) AS x FROM generate_series(1, 5) g) SELECT (SELECT x FROM w LIMIT 1), (SELECT count(*) FROM w);
-- Filters, VALUES lists, joins and UNION ALL continue where they stopped.
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t WHERE a > 1) SELECT (SELECT x FROM w LIMIT 1), (SELECT sum(x) FROM w);
WITH w AS MATERIALIZED (SELECT note(column1) AS x FROM (VALUES (1), (2), (3)) v) SELECT (SELECT x FROM w LIMIT 1), (SELECT sum(x) FROM w);
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t LIMIT 2) SELECT (SELECT x FROM w LIMIT 1), (SELECT sum(x) FROM w);
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t WHERE a < (SELECT max(k) FROM s)) SELECT (SELECT x FROM w LIMIT 1), (SELECT sum(x) FROM w);
WITH w AS MATERIALIZED (SELECT note(a * 10 + k) AS x FROM t JOIN s ON k = a) SELECT (SELECT x FROM w LIMIT 1), (SELECT sum(x) FROM w);
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t UNION ALL SELECT note(a + 10) FROM t) SELECT (SELECT x FROM w LIMIT 1), (SELECT x FROM w LIMIT 1 OFFSET 3), (SELECT sum(x) FROM w);
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t UNION SELECT note(a + 10) FROM t) SELECT (SELECT count(*) FROM (SELECT x FROM w LIMIT 1) l), (SELECT sum(x) FROM w);
-- A sort reads its whole input at the first read, and only volatile output
-- runs as the sorted rows are read; one row of an aggregate or of a query
-- without FROM is all it returns.
WITH w AS MATERIALIZED (SELECT snote(a) AS x FROM t ORDER BY a DESC) SELECT (SELECT x FROM w LIMIT 1), note(10), (SELECT sum(x) FROM w);
WITH w AS MATERIALIZED (SELECT a FROM t WHERE note(a) > 0 ORDER BY a DESC) SELECT (SELECT a FROM w LIMIT 1), note(10), (SELECT sum(a) FROM w);
WITH w AS MATERIALIZED (SELECT a, snote(a) AS x FROM t ORDER BY 2 DESC) SELECT (SELECT x FROM w LIMIT 1), (SELECT sum(x) FROM w);
WITH w AS MATERIALIZED (SELECT a, snote(count(*)::int) AS x FROM t GROUP BY a ORDER BY a) SELECT (SELECT x FROM w LIMIT 1), note(10), (SELECT sum(x) FROM w);
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t ORDER BY a) SELECT x FROM w LIMIT 1;
WITH w AS MATERIALIZED (SELECT note(1) AS x) SELECT (SELECT x FROM w LIMIT 1), note(10), (SELECT sum(x) FROM w);
WITH w AS MATERIALIZED (SELECT note(1) AS x WHERE note(2) > 5) SELECT (SELECT x FROM w LIMIT 1), (SELECT count(*) FROM w);
WITH w AS MATERIALIZED (SELECT note(count(*)::int) AS x FROM t) SELECT (SELECT x FROM w LIMIT 1), (SELECT sum(x) FROM w);
WITH w AS MATERIALIZED (SELECT sum(note(a)) AS x FROM t) SELECT (SELECT x FROM w LIMIT 1), note(10), (SELECT sum(x) FROM w);
-- Two queries read row by row by several readers.
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t), v AS MATERIALIZED (SELECT note(k + 100) AS y FROM s) SELECT (SELECT x FROM w LIMIT 1), (SELECT y FROM v LIMIT 1), (SELECT sum(x) FROM w), (SELECT sum(y) FROM v);
-- A reader inside a correlated subquery reads further for each outer row.
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 6) g) SELECT a, (SELECT x FROM w WHERE x > a * 2 - 2 LIMIT 1) FROM t ORDER BY a;
-- Writes reading a WITH query past an earlier stop.
WITH w AS MATERIALIZED (SELECT note(k) AS k FROM s) UPDATE u SET n = n + 10 WHERE n = (SELECT k FROM w LIMIT 1) OR n = (SELECT max(k) FROM w) RETURNING n;
WITH w AS MATERIALIZED (SELECT note(k) AS k FROM s) DELETE FROM u WHERE n = (SELECT k + 10 FROM w LIMIT 1) OR n IN (SELECT k FROM w) RETURNING n;
WITH w AS MATERIALIZED (SELECT note(k) AS k FROM s) INSERT INTO u SELECT (SELECT k FROM w LIMIT 1) + (SELECT sum(k) FROM w) RETURNING n;
SELECT n FROM u ORDER BY n;
-- A recursive query read past a stop continues at its next iteration.
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT note(n + 1) FROM r WHERE n < 5) SELECT (SELECT n FROM r LIMIT 1), (SELECT n FROM r LIMIT 1 OFFSET 2), (SELECT max(n) FROM r);
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT boom(n + 1) FROM r WHERE n < 5) SELECT (SELECT n FROM r LIMIT 1), (SELECT n FROM r LIMIT 1 OFFSET 1);
