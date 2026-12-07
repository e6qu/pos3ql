-- A correlated WITH query PostgreSQL does not inline (MATERIALIZED, or one
-- calling a volatile function) runs once per run of the subquery holding
-- it: every reader in that run reads the same rows, random() values and
-- side effects, and the next run of the subquery (the next outer row)
-- starts it over. A query nothing reads never runs.
CREATE TABLE t (a int);
INSERT INTO t VALUES (1), (2), (2), (3);
CREATE TABLE u2 (b int);
INSERT INTO u2 VALUES (10), (20);
CREATE SEQUENCE s;
CREATE FUNCTION note(x int) RETURNS int LANGUAGE plpgsql VOLATILE AS $$
BEGIN
  RAISE NOTICE 'note %', x;
  RETURN x;
END $$;
-- Two readers in the select list share one run per outer row.
SELECT a, (WITH w AS MATERIALIZED (SELECT a + random() AS x) SELECT (SELECT x FROM w) = (SELECT x FROM w)) FROM t ORDER BY a;
SELECT a, (WITH w AS (SELECT a + random() AS x) SELECT (SELECT x FROM w) = (SELECT x FROM w)) FROM t ORDER BY a;
-- One nextval call per run, a new one for each outer row, equal ones included.
SELECT a, (WITH w AS MATERIALIZED (SELECT a * 100 + nextval('s') AS x) SELECT (SELECT x FROM w) * 1000 + (SELECT x FROM w)) FROM t ORDER BY a, 2;
SELECT nextval('s');
-- One notice per run.
SELECT a, (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT (SELECT x FROM w) + (SELECT x FROM w)) FROM t ORDER BY a;
-- Readers in WHERE and in the select list, for each row of the holder.
SELECT a, (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT count(*) FROM u2 WHERE b > (SELECT x FROM w)) FROM t ORDER BY a;
SELECT a, (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT sum((SELECT x FROM w)) FROM u2 WHERE b > (SELECT x FROM w)) FROM t ORDER BY a;
-- Readers joined to each other.
SELECT a, (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT count(*) FROM w w1 JOIN w w2 ON w1.x = w2.x) FROM t ORDER BY a;
-- Readers at different depths.
SELECT a, (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT (SELECT x FROM w) + (SELECT (SELECT x FROM w) FROM u2 LIMIT 1)) FROM t ORDER BY a;
-- An unread query never runs.
SELECT a, (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT 1) FROM t ORDER BY a;
-- A reader inside a LATERAL item of the holder.
SELECT a, (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT sum(l.y) FROM u2, LATERAL (SELECT x + b AS y FROM w) l) FROM t ORDER BY a;
-- A LATERAL subquery holding the query runs it for each row to its left.
SELECT a, d.* FROM t, LATERAL (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT (SELECT x FROM w) AS p, (SELECT x FROM w) AS q) d ORDER BY a;
-- A derived table holding the query inside a correlated subquery.
SELECT a, (SELECT d.p + d.q FROM (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT (SELECT x FROM w) AS p, (SELECT x FROM w) AS q) d) FROM t ORDER BY a;
-- Holders in WHERE, EXISTS, IN and ARRAY.
SELECT a FROM t WHERE (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT (SELECT x FROM w) = (SELECT x FROM w)) ORDER BY a;
SELECT a FROM t WHERE EXISTS (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT 1 FROM u2 WHERE b > (SELECT x FROM w) AND (SELECT x FROM w) > 0) ORDER BY a;
SELECT a FROM t WHERE a IN (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT (SELECT x FROM w) FROM u2 WHERE (SELECT x FROM w) = a) ORDER BY a;
SELECT a, ARRAY(WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT (SELECT x FROM w) + b FROM u2 ORDER BY b) FROM t ORDER BY a;
-- Readers in set operation branches.
SELECT a, (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT sum(y) FROM (SELECT (SELECT x FROM w) AS y UNION ALL SELECT (SELECT x FROM w)) z) FROM t ORDER BY a;
SELECT a, ARRAY(WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT x FROM w UNION ALL SELECT x + 1 FROM w) FROM t ORDER BY a;
-- A holder nested in another, each with its own runs.
SELECT a, (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT (SELECT x FROM w) + (SELECT (WITH v AS MATERIALIZED (SELECT note((SELECT x FROM w) + b) AS y) SELECT (SELECT y FROM v) + (SELECT y FROM v)) FROM u2 LIMIT 1)) FROM t ORDER BY a;
-- A query calling a volatile function is not inlined; an immutable one is.
SELECT a, (WITH w AS (SELECT note(a) AS x) SELECT (SELECT x FROM w) + (SELECT x FROM w)) FROM t ORDER BY a;
SELECT a, (WITH w AS (SELECT a + 1 AS x) SELECT (SELECT x FROM w) + (SELECT x FROM w)) FROM t ORDER BY a;
-- Recursive queries run once per run too.
SELECT a, (WITH RECURSIVE w(x) AS (SELECT note(a) UNION ALL SELECT note(x + 1) FROM w WHERE x < a + 1) SELECT (SELECT sum(x) FROM w) + (SELECT max(x) FROM w)) FROM t ORDER BY a;
SELECT a, d.* FROM t, LATERAL (WITH RECURSIVE w(x) AS (SELECT note(a) UNION ALL SELECT x + 1 FROM w WHERE x < a + 1) SELECT (SELECT count(*) FROM w) AS c, (SELECT sum(x) FROM w) AS s) d ORDER BY a;
-- An error in a run ends the statement at that row.
SELECT a, (WITH w AS MATERIALIZED (SELECT note(10 / (a - 2)) AS x) SELECT (SELECT x FROM w) + (SELECT x FROM w)) FROM t ORDER BY a;
-- Plans keep their shape.
EXPLAIN (COSTS OFF) SELECT a, (WITH w AS MATERIALIZED (SELECT a + random() AS x) SELECT x FROM w) FROM t;
EXPLAIN (COSTS OFF) SELECT a, (WITH w AS MATERIALIZED (SELECT a AS x) SELECT count(*) FROM w w1, w w2) FROM t;
-- Routine bodies: PL/pgSQL, a DO block and SQL functions.
CREATE FUNCTION run_sums(k int) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE r bigint;
BEGIN
  SELECT sum((WITH w AS MATERIALIZED (SELECT note(a + k) AS x) SELECT (SELECT x FROM w) + (SELECT x FROM w))) INTO r FROM t;
  RETURN r;
END $$;
SELECT run_sums(100);
DO $$
DECLARE r record;
BEGIN
  FOR r IN SELECT a, (WITH w AS MATERIALIZED (SELECT nextval('s') AS x) SELECT (SELECT x FROM w) = (SELECT x FROM w)) AS same FROM t ORDER BY a LOOP
    RAISE NOTICE '% %', r.a, r.same;
  END LOOP;
END $$;
SELECT nextval('s');
CREATE FUNCTION run_list() RETURNS SETOF int LANGUAGE sql AS $$
  SELECT (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT (SELECT x FROM w) + (SELECT x FROM w)) FROM t ORDER BY a
$$;
SELECT * FROM run_list();
CREATE FUNCTION run_atomic() RETURNS SETOF int LANGUAGE sql BEGIN ATOMIC
  SELECT (WITH w AS MATERIALIZED (SELECT note(a) AS x) SELECT (SELECT x FROM w) + (SELECT x FROM w)) FROM t ORDER BY a;
END;
SELECT * FROM run_atomic();
-- A routine called in a subquery of a stored or routine query reads the
-- levels around that subquery.
CREATE VIEW noted AS SELECT a, (SELECT note(a)) AS n FROM t;
SELECT * FROM noted ORDER BY a;
CREATE FUNCTION nested_notes() RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE r bigint;
BEGIN
  SELECT sum((SELECT (SELECT note(a)) FROM generate_series(1, 1) g)) INTO r FROM t;
  RETURN r;
END $$;
SELECT nested_notes();
CREATE FUNCTION derived_notes() RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE r bigint;
BEGIN
  SELECT sum((SELECT note(a))) INTO r FROM (SELECT a FROM t) d;
  RETURN r;
END $$;
SELECT derived_notes();
CREATE FUNCTION with_notes(k int) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE r bigint;
BEGIN
  SELECT sum((WITH w AS MATERIALIZED (SELECT 1 AS y) SELECT note(a + y + k) FROM w)) INTO r FROM t;
  RETURN r;
END $$;
SELECT with_notes(10);
