-- PL/pgSQL reads each expression as the select list of a query, so an
-- expression may carry query clauses (`n := count(*) FROM t`): it yields its
-- one row's value, or NULL for none, and PostgreSQL's own errors for a
-- second row or another number of columns. Subqueries, dynamic EXECUTE and
-- FOR over EXECUTE read views and WITH queries like any other query.
CREATE TABLE t (a int);
INSERT INTO t VALUES (1), (2);
CREATE VIEW v AS SELECT a FROM t;
DO $$ DECLARE n int; BEGIN n := (SELECT max(a) FROM v); RAISE NOTICE '%', n; END $$;
DO $$ BEGIN IF EXISTS (SELECT 1 FROM v) THEN RAISE NOTICE 'yes'; END IF; END $$;
DO $$ DECLARE n int; BEGIN n := (WITH w AS (SELECT a FROM t) SELECT max(a) FROM w); RAISE NOTICE '%', n; END $$;
DO $$ DECLARE n int; BEGIN n := (SELECT a FROM t); RAISE NOTICE '%', n; END $$;
DO $$ DECLARE n int; BEGIN n := 1, 2; END $$;
DO $$ DECLARE n int; BEGIN n := a FROM t; RAISE NOTICE '%', n; END $$;
DO $$ DECLARE n int := 5; BEGIN n := a FROM t WHERE false; RAISE NOTICE '%', n; END $$;
DO $$ DECLARE n int; BEGIN n := a, a FROM t LIMIT 1; END $$;
DO $$ DECLARE n int; BEGIN n := a FROM t ORDER BY a DESC LIMIT 1; RAISE NOTICE '%', n; END $$;
DO $$ BEGIN RAISE NOTICE '%', a FROM t LIMIT 1; END $$;
CREATE FUNCTION rf() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN max(a) FROM t; END $$;
SELECT rf();
DO $$ BEGIN WHILE count(*) > 5 FROM t LOOP END LOOP; RAISE NOTICE 'w'; END $$;
DO $$ DECLARE n int := max(a) FROM t; BEGIN RAISE NOTICE '%', n; END $$;
DO $$ BEGIN CASE a FROM t ORDER BY a LIMIT 1 WHEN 1 THEN RAISE NOTICE 'one'; ELSE NULL; END CASE; END $$;
DO $$ DECLARE n int; BEGIN n := a FROM nope; END $$;
DO $$ DECLARE n int; BEGIN n := 1 +; END $$;
DO $$ DECLARE n int; BEGIN n := max(a) FROM v; RAISE NOTICE '%', n; END $$;
DO $$ BEGIN IF count(*) > 0 FROM v THEN RAISE NOTICE 'yes'; END IF; END $$;
DO $$ DECLARE n int; BEGIN n := 1 WHERE false; RAISE NOTICE '%', n; END $$;
DO $$ DECLARE n int; BEGIN n := 3 UNION SELECT 3; RAISE NOTICE '%', n; END $$;
DO $$ DECLARE r record; BEGIN r := a FROM t LIMIT 1; RAISE NOTICE '%', r; END $$;
DO $$ DECLARE n int; BEGIN n := ; END $$;
DO $$ DECLARE n int; BEGIN n := 1 x; RAISE NOTICE '%', n; END $$;
DO $$ DECLARE n int; BEGIN n := 1 AS x; RAISE NOTICE '%', n; END $$;
DO $$ DECLARE n int; BEGIN n := * FROM t ORDER BY a LIMIT 1; RAISE NOTICE '%', n; END $$;
DO $$ DECLARE n int; BEGIN n := DISTINCT a FROM t ORDER BY a LIMIT 1; RAISE NOTICE '%', n; END $$;
DO $$ BEGIN IF 1, 2 THEN END IF; END $$;
DO $$ BEGIN IF a FROM t THEN END IF; END $$;
DO $$ BEGIN RAISE NOTICE '%', 1 x; END $$;
DO $$ BEGIN IF 1/0, 2 THEN END IF; END $$;
DO $$ BEGIN IF true FROM t WHERE false THEN RAISE NOTICE 'y'; ELSE RAISE NOTICE 'n'; END IF; END $$;
DO $$ DECLARE n int; BEGIN n := a FROM t FOR UPDATE LIMIT 1; RAISE NOTICE '%', n; END $$;
DO $$ DECLARE n int; BEGIN n := a FROM t ORDER BY 1 DESC FETCH FIRST 1 ROW ONLY; RAISE NOTICE '%', n; END $$;
DO $$ DECLARE n int; BEGIN n := sum(a) FROM t GROUP BY a HAVING a > 1; RAISE NOTICE '%', n; END $$;
DO $$ DECLARE n int; BEGIN n := (1); n := -1; n := 1 + 2 * 3; RAISE NOTICE '%', n; END $$;
DO $$ DECLARE n int; BEGIN n := *; END $$;
DO $$ DECLARE n int; BEGIN n := a, a FROM t; END $$;
DO $$ BEGIN IF a, a FROM t THEN END IF; END $$;
DO $$ DECLARE i int := 0; BEGIN FOR k IN 1..3 LOOP i := i + count(*) FROM t WHERE a <= k; END LOOP; RAISE NOTICE '%', i; END $$;
DO $$ DECLARE n int; BEGIN n := a FROM t WHERE a = 2; RAISE NOTICE '%', n; END $$;
CREATE TYPE ab AS (p int, q text);
DO $$ DECLARE r ab; BEGIN r := ROW(1, 'x')::ab; RAISE NOTICE '%', r; r := (2, 'y'); RAISE NOTICE '%', r; END $$;
DO $$ DECLARE x int[]; BEGIN x := array_agg(a ORDER BY a) FROM t; RAISE NOTICE '%', x; END $$;
SELECT '(1)'::record;
SELECT 1::text::record;
SELECT CAST('(1,2)' AS record);
SELECT 'a'::varchar::record;
DO $$ DECLARE r record; BEGIN r := 'x'::text; END $$;
DO $$ DECLARE r record; BEGIN r := '(1)'; RAISE NOTICE '%', r; END $$;
DO $$ DECLARE r record; BEGIN r := 1; END $$;
CREATE TYPE ab2 AS (p int, q text);
DO $$ DECLARE r ab2; BEGIN r := 'x'; END $$;
DO $$ DECLARE r ab2; BEGIN r := '(1,x)'; RAISE NOTICE '%', r; END $$;
DO $$ DECLARE r record; BEGIN r := 'x'; END $$;
DO $$ DECLARE r ab2; BEGIN r := 'x'::text; END $$;
DO $$ BEGIN IF * THEN END IF; END $$;
-- Dynamic queries over views.
CREATE SCHEMA dynamic;
SET search_path = dynamic;
CREATE TABLE t (a int);
INSERT INTO t VALUES (1), (2);
CREATE VIEW v AS SELECT a, a * 2 AS c FROM t;
DO $$ DECLARE n int; BEGIN EXECUTE 'SELECT c FROM v WHERE a = 1' INTO n; RAISE NOTICE '%', n; END $$;
DO $$ DECLARE n int; BEGIN EXECUTE 'SELECT count(*) FROM v' INTO n; RAISE NOTICE '%', n; END $$;
DO $$ DECLARE n int; BEGIN EXECUTE 'SELECT min(c) FROM v WHERE a > $1' INTO n USING 1; RAISE NOTICE '%', n; END $$;
DO $$ DECLARE r record; BEGIN FOR r IN EXECUTE 'SELECT min(c) m FROM v' LOOP RAISE NOTICE '%', r.m; END LOOP; END $$;
DO $$ DECLARE r record; BEGIN FOR r IN EXECUTE 'SELECT a FROM v UNION ALL SELECT c FROM v ORDER BY 1' LOOP RAISE NOTICE '%', r.a; END LOOP; END $$;
DO $$ DECLARE n int; BEGIN EXECUTE 'WITH w AS (SELECT c FROM v) SELECT max(c) FROM w' INTO n; RAISE NOTICE '%', n; END $$;
CREATE FUNCTION rq() RETURNS SETOF int LANGUAGE plpgsql AS $$ BEGIN RETURN QUERY EXECUTE 'SELECT c FROM v ORDER BY c'; RETURN QUERY EXECUTE 'VALUES (7)'; END $$;
SELECT * FROM rq();
DO $$ DECLARE c refcursor; n int; BEGIN OPEN c FOR EXECUTE 'SELECT c FROM v ORDER BY c DESC'; FETCH c INTO n; RAISE NOTICE '%', n; CLOSE c; END $$;
DO $$ DECLARE n int; BEGIN EXECUTE 'SELECT a FROM v' INTO STRICT n; END $$;
DO $$ DECLARE n int; BEGIN EXECUTE 'SELECT a FROM pg_class_nope' INTO n; END $$;
DO $$ DECLARE r record; BEGIN FOR r IN EXECUTE 'SELECT c FROM v ORDER BY c' LOOP RAISE NOTICE '%', r.c; END LOOP; END $$;
DO $$ DECLARE n int; BEGIN FOR n IN EXECUTE 'SELECT min(c) m FROM v' LOOP RAISE NOTICE '%', n; END LOOP; END $$;
DO $$ DECLARE r record; BEGIN EXECUTE 'SELECT * FROM v WHERE a = 2' INTO r; RAISE NOTICE '% %', r.a, r.c; END $$;
DO $$ DECLARE r v; BEGIN EXECUTE 'SELECT * FROM v WHERE a = $1' INTO r USING 1; RAISE NOTICE '%', r; END $$;
DO $$ DECLARE r record; BEGIN FOR r IN EXECUTE 'WITH w AS (SELECT * FROM v) SELECT max(c) m FROM w' LOOP RAISE NOTICE '%', r.m; END LOOP; END $$;
-- Stars in expressions: `r.*` and `(r).*` of a record variable expand it,
-- a star in a query form counts its columns, and a name that is neither a
-- variable nor a FROM item is a missing FROM-clause entry.
CREATE TYPE star_pair AS (x integer, y text);
CREATE TABLE star_rows (x int, y text);
INSERT INTO star_rows VALUES (1, 'a');
DO $$ DECLARE r star_pair; BEGIN r := ROW(1, 'a'); RAISE NOTICE '%', r.*; END $$;
DO $$ DECLARE r star_pair; v int; BEGIN v := r.*; END $$;
DO $$ DECLARE r star_pair; v int; BEGIN v := (r).*; END $$;
DO $$ DECLARE v int; BEGIN v := star_rows.* FROM star_rows; END $$;
DO $$ DECLARE v int; BEGIN v := (star_rows.*).x FROM star_rows; RAISE NOTICE '%', v; END $$;
DO $$ DECLARE v text; BEGIN v := star_rows FROM star_rows; RAISE NOTICE '%', v; END $$;
DO $$ DECLARE r star_pair; v int; BEGIN r := ROW(1, 'a'); v := (r).* FROM star_rows; END $$;
DO $$ DECLARE r record; v int; BEGIN r := ROW(1, 2); v := (r).* FROM star_rows; END $$;
DO $$ DECLARE r star_pair; v text; BEGIN r := ROW(1, 'a'); v := (r).*, x FROM star_rows; END $$;
DO $$ DECLARE r star_pair; BEGIN r := ROW(1, 'a'); IF (r).* FROM star_rows THEN END IF; END $$;
DO $$ DECLARE v int; BEGIN v := * FROM star_rows; END $$;
DO $$ BEGIN RAISE NOTICE '%', nope.*; END $$;
DO $$ DECLARE v int; BEGIN v := nope.* FROM star_rows; END $$;
DO $$ DECLARE v int; BEGIN v := nope.*, 1; END $$;
-- Errors an assignment's expression raises analysing are positioned in the
-- whole assignment.
DO $$ DECLARE r star_pair; BEGIN r := ROW(1)::star_pair; END $$;
DO $$ DECLARE r star_pair; BEGIN r := CAST(ROW(1) AS star_pair); END $$;
DO $$ DECLARE v int; BEGIN v := (ROW(1)::star_pair).x; END $$;
DO $$ DECLARE r star_pair; BEGIN r := ROW(1, 'a', 3)::star_pair; END $$;
DO $$ BEGIN IF ROW(1)::star_pair IS NULL THEN END IF; END $$;
