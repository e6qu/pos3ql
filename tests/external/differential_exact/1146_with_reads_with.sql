-- A WITH query that reads another WITH query pulls that query's rows as it
-- needs them, so both run once and each row's calls run when a reader
-- first reaches it, interleaved as PostgreSQL's CTE scans interleave them.
CREATE TABLE t (a int);
INSERT INTO t VALUES (1), (2), (3);
CREATE FUNCTION note(int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'note %', $1; RETURN $1; END $$;
CREATE FUNCTION boom(int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN IF $1 > 2 THEN RAISE EXCEPTION 'boom %', $1; END IF; RETURN $1; END $$;
CREATE SEQUENCE q;
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t), v AS MATERIALIZED (SELECT note(x * 10) AS y FROM w) SELECT (SELECT y FROM v LIMIT 1), (SELECT sum(x) FROM w), (SELECT sum(y) FROM v);
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t), v AS MATERIALIZED (SELECT note(x * 10) AS y FROM w) SELECT (SELECT y FROM v LIMIT 1), (SELECT x FROM w LIMIT 1 OFFSET 1), (SELECT sum(y) FROM v);
-- A filter, an appended branch, and an aggregate over the inner query.
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t), v AS MATERIALIZED (SELECT note(x * 10) AS y FROM w WHERE x > 1) SELECT (SELECT y FROM v LIMIT 1), (SELECT count(*) FROM w);
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t), v AS MATERIALIZED (SELECT x + 100 AS y FROM w UNION ALL SELECT note(a + 50) FROM t) SELECT (SELECT y FROM v LIMIT 1), (SELECT sum(x) FROM w), (SELECT sum(y) FROM v);
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t), v AS MATERIALIZED (SELECT sum(x) AS y FROM w) SELECT (SELECT x FROM w LIMIT 1), (SELECT y FROM v), (SELECT sum(x) FROM w);
-- Sequence values, an error part-way, and a chain of three.
WITH w AS MATERIALIZED (SELECT nextval('q') AS x FROM t), v AS MATERIALIZED (SELECT x * 10 AS y FROM w) SELECT (SELECT y FROM v LIMIT 1), (SELECT sum(x) FROM w);
WITH w AS MATERIALIZED (SELECT boom(a) AS x FROM t), v AS MATERIALIZED (SELECT x * 10 AS y FROM w) SELECT (SELECT y FROM v LIMIT 1), (SELECT y FROM v OFFSET 1 LIMIT 1);
WITH w AS MATERIALIZED (SELECT boom(a) AS x FROM t), v AS MATERIALIZED (SELECT x * 10 AS y FROM w) SELECT (SELECT y FROM v LIMIT 1), (SELECT y FROM v OFFSET 2 LIMIT 1);
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t), v AS MATERIALIZED (SELECT note(x * 10) AS y FROM w), u AS MATERIALIZED (SELECT note(y + 1) AS z FROM v) SELECT (SELECT z FROM u LIMIT 1), (SELECT sum(x) FROM w), (SELECT sum(z) FROM u);
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t), v AS MATERIALIZED (SELECT note(x * 10) AS y FROM w) SELECT y FROM v LIMIT 2;
-- An INSERT whose source reads a query that reads another.
CREATE TABLE u (n int);
CREATE FUNCTION cnt() RETURNS int LANGUAGE sql VOLATILE AS $$ SELECT count(*)::int FROM u $$;
WITH w AS (SELECT a, cnt() AS c FROM t), v AS (SELECT a * 10 + c AS n FROM w) INSERT INTO u SELECT n FROM v UNION ALL SELECT sum(n) FROM v;
SELECT n FROM u ORDER BY n;
TRUNCATE u;
WITH w AS (SELECT a, cnt() AS c FROM t), v AS MATERIALIZED (SELECT a * 10 + c AS n FROM w) INSERT INTO u SELECT n FROM v UNION ALL SELECT sum(c) FROM w;
SELECT n FROM u ORDER BY n;
-- Non-volatile SQL functions read under the calling statement's snapshot.
TRUNCATE u;
CREATE FUNCTION cnt_stable() RETURNS int LANGUAGE sql STABLE AS $$ SELECT count(*)::int FROM u $$;
CREATE FUNCTION cnt_stable2() RETURNS int LANGUAGE sql STABLE AS $$ SELECT 1; SELECT count(*)::int FROM u $$;
WITH w AS (SELECT cnt_stable() AS c FROM t) INSERT INTO u SELECT c FROM w UNION ALL SELECT count(*) FROM w;
WITH w AS (SELECT cnt_stable2() AS c FROM t) INSERT INTO u SELECT c FROM w UNION ALL SELECT count(*) FROM w;
SELECT n FROM u ORDER BY n;
WITH x AS (INSERT INTO u VALUES (100) RETURNING n) SELECT cnt_stable(), cnt(), (SELECT n FROM x);
