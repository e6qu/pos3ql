-- A WITH query that groups one table, read by a limited reader and then by
-- a reader past where it stopped: PostgreSQL hashes the grouping, which
-- reads its whole input, filter and aggregate arguments included, before
-- it returns the first group, so every call runs once, before any later
-- call of the main query.
CREATE TABLE s (k int, v int);
INSERT INTO s SELECT g % 3, g FROM generate_series(1, 9) g;
CREATE TABLE seen (n int);
CREATE FUNCTION f(x int) RETURNS int LANGUAGE plpgsql VOLATILE AS $$ BEGIN RAISE NOTICE 'f %', x; INSERT INTO seen VALUES (x); RETURN x; END $$;
CREATE FUNCTION note(x bigint) RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$ BEGIN RAISE NOTICE 'note %', x; RETURN x; END $$;
EXPLAIN (COSTS OFF) WITH w AS (SELECT k, sum(f(v)) AS t FROM s GROUP BY k) SELECT (SELECT t FROM w LIMIT 1), (SELECT sum(t) FROM w);
WITH w AS (SELECT k, sum(f(v)) AS t FROM s GROUP BY k) SELECT (SELECT t FROM w LIMIT 1), (SELECT sum(t) FROM w);
WITH w AS (SELECT k, sum(f(v)) AS t FROM s GROUP BY k) SELECT (SELECT t FROM w LIMIT 1), note(0), (SELECT sum(t) FROM w);
WITH w AS (SELECT k, count(*) AS c, sum(f(v)) AS t FROM s WHERE v > 2 GROUP BY k HAVING count(*) > 1) SELECT (SELECT c FROM w LIMIT 1), (SELECT sum(t) FROM w);
-- Which value a hashed DISTINCT of volatile keys returns first is
-- unspecified; the limited reader counts its row.
WITH w AS (SELECT DISTINCT f(v) % 4 AS d FROM s) SELECT (SELECT count(*) FROM (SELECT d FROM w LIMIT 1) a), (SELECT count(*) FROM w), (SELECT sum(d) FROM w);
WITH w AS (SELECT k, sum(f(v)) AS t FROM s GROUP BY k ORDER BY k) SELECT (SELECT t FROM w LIMIT 1), (SELECT sum(t) FROM w);
WITH w AS (SELECT k, sum(f(v)) AS t FROM s GROUP BY 1) SELECT t FROM (SELECT t FROM w LIMIT 1) a UNION ALL SELECT t * 10 FROM w;
SELECT count(*), sum(n) FROM seen;
-- A larger grouping past work_mem: with object storage on, its input
-- spills, and both readers still see one run of the calls.
SET work_mem = '64kB';
CREATE TABLE big (id int, h text);
INSERT INTO big SELECT g, md5(g::text) FROM generate_series(1, 1000) g;
INSERT INTO big SELECT g, md5(g::text) FROM generate_series(1001, 2000) g;
CREATE SEQUENCE q;
CREATE FUNCTION next_q() RETURNS bigint LANGUAGE sql VOLATILE AS $$ SELECT nextval('q') $$;
WITH w AS (SELECT left(h, 2) AS p, count(*) AS c, sum(next_q()) AS t FROM big GROUP BY 1) SELECT (SELECT count(*) FROM (SELECT p FROM w LIMIT 1) a), (SELECT count(*) FROM w), (SELECT sum(c) FROM w), (SELECT sum(t) FROM w);
SELECT nextval('q');
WITH w AS (SELECT DISTINCT next_q() % 50 AS m FROM big) SELECT (SELECT count(*) FROM (SELECT m FROM w LIMIT 2) a), (SELECT count(*) FROM w), (SELECT sum(m) FROM w);
SELECT nextval('q');
RESET work_mem;
