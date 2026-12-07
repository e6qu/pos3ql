-- A WITH query in a subquery binds the names it reads around it when
-- PostgreSQL analyses it, before the subquery's own FROM items exist. A
-- reader nested below that subquery still reads the level the name was
-- bound to, even where the subquery, or a level between, has a column of
-- the same name: here u2.a never answers the WITH query's a.
CREATE TABLE t (a int);
INSERT INTO t VALUES (1), (2);
CREATE TABLE u2 (a int);
INSERT INTO u2 VALUES (100), (200);
CREATE TABLE u3 (b int);
INSERT INTO u3 VALUES (7);
CREATE TABLE ut (a text);
INSERT INTO ut VALUES ('zz');
SELECT a, (WITH w AS (SELECT a AS x) SELECT (SELECT x FROM w) FROM u2 LIMIT 1) FROM t ORDER BY 1;
SELECT a, (WITH w AS NOT MATERIALIZED (SELECT a AS x) SELECT sum((SELECT x FROM w)) FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH w AS MATERIALIZED (SELECT a AS x) SELECT sum((SELECT x FROM w)) FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT sum(x) FROM u2, w) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT sum(x) FROM w, u2) FROM t ORDER BY 1;
SELECT a, (WITH w AS MATERIALIZED (SELECT a AS x) SELECT sum(x) FROM u2, w) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT sum((SELECT x FROM w) + (SELECT x FROM w)) FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT t.a AS x) SELECT sum((SELECT x FROM w)) FROM u2 AS t) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS a) SELECT sum((SELECT a FROM w)) FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS a) SELECT count((SELECT 5 FROM w)) FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH RECURSIVE w(x) AS (SELECT a UNION ALL SELECT x + a FROM w WHERE x < 3) SELECT sum((SELECT sum(x) FROM w)) FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH RECURSIVE r(n) AS (SELECT a UNION ALL SELECT n + 1 FROM r WHERE n < a + 2) SELECT string_agg((SELECT string_agg(n::text, ',') FROM r), ';') FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT count(*) FROM u2 WHERE EXISTS (SELECT 1 FROM w WHERE x = 1)) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT count(*) FROM u2 WHERE 1 IN (SELECT x FROM w)) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT u2.a FROM u2 WHERE u2.a > (SELECT x FROM w) * 150) FROM t ORDER BY 1;
SELECT t.a, s.y FROM t, LATERAL (WITH w AS (SELECT a AS x) SELECT (SELECT x FROM w) AS y FROM u2) s ORDER BY 1, 2;
SELECT t.a, s.x FROM t, LATERAL (WITH w AS (SELECT a AS x) SELECT x FROM u2, w) s ORDER BY 1, 2;
SELECT a, (WITH w AS (SELECT a AS x) SELECT sum((SELECT (SELECT x FROM w) FROM u2 AS z LIMIT 1)) FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x), v AS (SELECT x FROM w) SELECT sum((SELECT x FROM v)) FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a + b AS x FROM u3) SELECT sum((SELECT x FROM w)) FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT b FROM u3 WHERE b > a + 5) SELECT count((SELECT b FROM w)) FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT (SELECT a) AS x) SELECT sum((SELECT x FROM w)) FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH w AS (WITH w2 AS (SELECT a AS x) SELECT x FROM w2) SELECT sum((SELECT x FROM w)) FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT t AS r) SELECT (SELECT r FROM w) FROM u2 AS t LIMIT 1) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT t.* FROM (VALUES (0)) v(z)) SELECT (SELECT a FROM w) FROM u2 AS t LIMIT 1) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT row_to_json(t) AS r) SELECT (SELECT r FROM w) FROM u2 AS t LIMIT 1) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT count(*) FROM u2 HAVING count(*) = (SELECT x FROM w) + 1) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT max(u2.a) + (SELECT x FROM w) FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT u2.a FROM u2 ORDER BY (SELECT x FROM w) * u2.a * (1.5 - a) LIMIT 1) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT sum(y) FROM u2, LATERAL (SELECT x AS y FROM w) s) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT count(*) FROM u2 JOIN u3 ON (SELECT x FROM w) = 1) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT sum(g) FROM u2, generate_series(1, (SELECT x FROM w)) g) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT (SELECT x FROM w) FROM ut) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a + 1 AS x) SELECT (SELECT x FROM w) FROM ut) FROM t ORDER BY 1;
SELECT pg_typeof((WITH w AS (SELECT a AS x) SELECT (SELECT x FROM w) FROM ut)) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT sum((WITH v AS (SELECT x + u2.a AS y FROM w) SELECT (SELECT y FROM v) FROM u3 AS q)) FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT (SELECT x FROM w) FROM u2 UNION ALL SELECT 5 LIMIT 1) FROM t ORDER BY 1;
SELECT a, (WITH w(x) AS (SELECT a) SELECT sum((SELECT x FROM w)) FROM u2) FROM t ORDER BY 1;
SELECT a, (WITH w AS (SELECT a AS x) SELECT string_agg(u2.a::text || ':' || (SELECT x FROM w), ',' ORDER BY u2.a) FROM u2) FROM t ORDER BY 1;
SELECT a, (SELECT a FROM (SELECT a + 1 AS a) d) FROM t ORDER BY 1;
SELECT a, (SELECT d.a FROM u2, (SELECT t.a + 1 AS a OFFSET 0) d LIMIT 1) FROM t ORDER BY 1;
SELECT a, (SELECT a FROM (SELECT a + 1 AS a) d) FROM t ORDER BY a;
CREATE TABLE tu (a int);
INSERT INTO tu VALUES (5);
UPDATE tu SET a = (WITH w AS (SELECT a AS x) SELECT sum((SELECT x FROM w)) FROM u2) RETURNING a;
DELETE FROM tu WHERE 40 = (WITH w AS (SELECT a AS x) SELECT sum((SELECT x FROM w) * 2) FROM u2) RETURNING a;
SELECT count(*) FROM tu;
SELECT 1 AS x, 2 AS x FROM t GROUP BY x;
SELECT 1 AS x, 2 AS x FROM t ORDER BY x;
WITH w AS MATERIALIZED (SELECT (SELECT b FROM u3) AS x) SELECT x + 1, pg_typeof(x) FROM w;
SELECT a, (WITH w AS MATERIALIZED (SELECT (SELECT a) AS x) SELECT x + 1 FROM w) FROM t ORDER BY 1;
WITH RECURSIVE r(n) AS (SELECT (SELECT 1) UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r ORDER BY n;
SELECT a, (WITH w AS (SELECT t.a AS x) SELECT sum((SELECT x FROM w)) FROM u3) FROM t ORDER BY 1;
SELECT a, (SELECT sum((SELECT x FROM (SELECT t.a AS x) w)) FROM u3) FROM t ORDER BY 1;
CREATE FUNCTION shadowed_sums() RETURNS TABLE (q int, s bigint) LANGUAGE plpgsql AS $$
BEGIN
  RETURN QUERY SELECT t.a, (WITH w AS (SELECT t.a AS x) SELECT sum((SELECT x FROM w)) FROM u2) FROM t;
END $$;
SELECT * FROM shadowed_sums() ORDER BY 1;
-- Routine variables read by a WITH query whose reader is nested below a level
-- that answers its other names.
CREATE FUNCTION shadowed_k(k int) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE r bigint;
BEGIN
  SELECT (WITH w AS (SELECT a + k AS x) SELECT sum((SELECT x FROM w)) FROM u2) INTO r FROM t WHERE t.a = k;
  RETURN r;
END $$;
SELECT a, shadowed_k(a) FROM t ORDER BY 1;
CREATE FUNCTION renamed_k(k int) RETURNS int LANGUAGE plpgsql AS $$
DECLARE r int;
BEGIN
  SELECT (WITH w(z) AS (SELECT t.a + k) SELECT z FROM w) INTO r FROM t WHERE t.a = k;
  RETURN r;
END $$;
SELECT a, renamed_k(a) FROM t ORDER BY 1;
CREATE FUNCTION renamed_query_k(k int) RETURNS SETOF bigint LANGUAGE plpgsql AS $$
BEGIN
  RETURN QUERY SELECT (WITH w(z) AS (SELECT a + k) SELECT sum((SELECT z FROM w)) FROM u2) FROM t WHERE t.a = k;
END $$;
SELECT a, renamed_query_k(a) FROM t ORDER BY 1;
CREATE FUNCTION materialized_k(k int) RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE r record; s bigint := 0;
BEGIN
  FOR r IN SELECT (WITH w AS MATERIALIZED (SELECT a + k AS x) SELECT max((SELECT x FROM w)) FROM ut) AS v FROM t LOOP
    s := s + r.v;
  END LOOP;
  RETURN s;
END $$;
SELECT materialized_k(10);
CREATE FUNCTION recursive_k(k int) RETURNS int LANGUAGE plpgsql AS $$
DECLARE r int;
BEGIN
  SELECT (WITH RECURSIVE w(x) AS (SELECT a + k UNION ALL SELECT x + 1 FROM w WHERE x < a + k + 2) SELECT (SELECT max(x) FROM w) FROM ut) INTO r FROM t WHERE t.a = k;
  RETURN r;
END $$;
SELECT a, recursive_k(a) FROM t ORDER BY 1;
CREATE FUNCTION cursor_k(k int) RETURNS int LANGUAGE plpgsql AS $$
DECLARE c CURSOR FOR SELECT (WITH w AS (SELECT a * k AS x) SELECT (SELECT x FROM w) FROM ut) AS v FROM t; s int := 0;
BEGIN
  FOR rr IN c LOOP s := s + rr.v; END LOOP;
  RETURN s;
END $$;
SELECT cursor_k(3);
CREATE FUNCTION text_k(k int) RETURNS text LANGUAGE plpgsql AS $$
DECLARE r text;
BEGIN
  SELECT (WITH w AS (SELECT a || k AS x) SELECT (SELECT x FROM w) FROM t LIMIT 1) INTO r FROM ut;
  RETURN r;
END $$;
SELECT text_k(7);
DO $$
DECLARE k int := 5; r bigint;
BEGIN
  SELECT (WITH w AS (SELECT a + k AS x) SELECT sum((SELECT x FROM w)) FROM u2) INTO r FROM t WHERE t.a = 2;
  RAISE NOTICE 'r=%', r;
END $$;
