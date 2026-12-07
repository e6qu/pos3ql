-- A WITH query PostgreSQL runs once computes only the rows its readers
-- read, as a CTE Scan pulls its query's rows into the shared tuplestore on
-- demand: a LIMIT, EXISTS or scalar reader stops it, so later rows call no
-- function and raise no error. A recursive query runs an iteration at a
-- time, only as far as a LIMIT, join, IN or scalar reader reads it, and
-- readers of one run share its rows.
CREATE TABLE t (a int);
INSERT INTO t VALUES (1), (2), (3);
CREATE FUNCTION note(int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'note %', $1; RETURN $1; END $$;
CREATE FUNCTION snote(int) RETURNS int LANGUAGE plpgsql STABLE AS $$ BEGIN RAISE NOTICE 'snote %', $1; RETURN $1; END $$;
CREATE FUNCTION boom(int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN IF $1 > 2 THEN RAISE EXCEPTION 'boom %', $1; END IF; RETURN $1; END $$;
CREATE FUNCTION sboom(int) RETURNS int LANGUAGE sql IMMUTABLE AS $$ SELECT 10 / ($1 - 3) $$;
CREATE SEQUENCE s;
-- Rows no reader reads are never computed.
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT x FROM w LIMIT 2;
WITH w AS MATERIALIZED (SELECT boom(g) AS x FROM generate_series(1, 5) g) SELECT x FROM w LIMIT 2;
WITH w AS MATERIALIZED (SELECT sboom(g) AS x FROM generate_series(1, 5) g) SELECT x FROM w LIMIT 2;
WITH w AS MATERIALIZED (SELECT 10 / (a - 3) AS x FROM t) SELECT x FROM w LIMIT 1;
WITH w AS MATERIALIZED (SELECT note(a) AS x FROM t) SELECT EXISTS (SELECT 1 FROM w);
WITH w AS MATERIALIZED (SELECT nextval('s') AS x FROM generate_series(1, 4) g) SELECT x FROM w LIMIT 2;
SELECT currval('s');
WITH w AS MATERIALIZED (SELECT boom(g) AS x FROM generate_series(1, 5) g) SELECT x FROM w;
-- Readers of one run share its rows.
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 4) g) SELECT a, (SELECT x FROM w WHERE x = a) FROM t;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 3) g) SELECT (SELECT sum(x) FROM w), (SELECT x FROM w LIMIT 1);
WITH w AS (SELECT nextval('s') AS x FROM generate_series(1, 3) g) SELECT (SELECT array_agg(x) FROM w), (SELECT max(x) FROM w);
-- A recursive query runs an iteration at a time.
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT note(n + 1) FROM r WHERE n < 5) SELECT n FROM r LIMIT 2;
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT boom(n + 1) FROM r WHERE n < 5) SELECT n FROM r LIMIT 2;
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT note(n + 1) FROM r WHERE n < 5) SELECT * FROM t JOIN r ON r.n = t.a ORDER BY a;
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT note(n + 1) FROM r WHERE n < 5) SELECT * FROM t WHERE a IN (SELECT n FROM r) ORDER BY a;
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT note(n + 1) FROM r WHERE n < 5) SELECT (SELECT n FROM r LIMIT 1), (SELECT max(n) FROM r);
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT snote(n + 1) FROM r WHERE n < 4) SELECT (SELECT n FROM r LIMIT 1), (SELECT max(n) FROM r);
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT boom(n + 1) FROM r WHERE n < 5) SELECT * FROM r;
