-- An EXISTS subquery PostgreSQL runs as a subplan (not pulled up into a
-- semi or anti join) whose condition compares the enclosing query's values
-- for equality with its own, and reads nothing else of the enclosing query,
-- is planned twice (`convert_EXISTS_to_ANY`): as the EXISTS test run per
-- row, which stops at its first match, and as a hashed `ANY` subplan, which
-- reads its whole input when first evaluated. The cheaper one runs. A
-- volatile WITH query behind a hashed one computes every row, including
-- rows past the first match: their notices, sequence values and errors.
-- A conjunct that reads only the enclosing row gates the subquery's scan,
-- which does not run when it fails; branches of a UNION ALL or rows of a
-- VALUES list run only as far as their reader needs.
CREATE TABLE t (a int, b int);
INSERT INTO t VALUES (1, 10), (2, 20), (3, 30), (5, 50);
CREATE TABLE one (a int, b int);
INSERT INTO one VALUES (1, 10);
ANALYZE t;
ANALYZE one;
CREATE FUNCTION note(int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'note %', $1; RETURN $1; END $$;
CREATE SEQUENCE q;
-- Select lists: the hashed set is read whole at its first evaluation.
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a + 1) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, NOT EXISTS (SELECT 1 FROM w WHERE x = a) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, CASE WHEN EXISTS (SELECT 1 FROM w WHERE a = x) THEN 'y' ELSE 'n' END FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a + 1) FROM t ORDER BY a;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a) FROM t WHERE a > 100;
-- A row the condition never reaches reads nothing.
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, CASE WHEN a > 1 THEN EXISTS (SELECT 1 FROM w WHERE x = a) END FROM one;
-- Several equalities, constants and cross-type comparisons.
WITH w AS MATERIALIZED (SELECT note(g) AS x, g * 10 AS y FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a AND y = b) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x, g * 10 AS y FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE (x, y) = (a, b) AND y > 0) FROM one;
WITH w AS MATERIALIZED (SELECT note(g)::bigint AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a) FROM one;
WITH w AS MATERIALIZED (SELECT note(g)::numeric AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a) FROM one;
WITH w AS MATERIALIZED (SELECT note(g)::text AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a::varchar) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a AND b = 10) FROM t ORDER BY a;
-- Not converted: a type without a hashable equality, a non-equality, an
-- outer column beside an inner one, a volatile condition, an OFFSET, a
-- LIMIT that is not a positive constant, an aggregate or a set operation,
-- whose branches stop at the first row.
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x::money = a::money) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE '2020-01-01'::date + x = ('2020-01-01'::date + a)::timestamp) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x >= a) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a AND x * 10 >= b) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a + x - x) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a AND random() >= 0) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a OFFSET 0) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a LIMIT 1) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a LIMIT 0) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a LIMIT a) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT max(x) FROM w WHERE x = a) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT x FROM w WHERE x = a INTERSECT SELECT 1) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a UNION ALL SELECT 2) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a + 1 UNION ALL SELECT note(a + 10)) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a GROUP BY x ORDER BY x) FROM one;
-- WHERE: a top-level EXISTS is a semi or anti join; one under OR or one
-- that cannot be pulled up is a subplan.
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a FROM one WHERE EXISTS (SELECT 1 FROM w WHERE x = a);
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a FROM one WHERE NOT EXISTS (SELECT 1 FROM w WHERE x = a);
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a FROM one WHERE EXISTS (SELECT 1 FROM w WHERE x = a) OR b = 0;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a FROM one WHERE EXISTS (SELECT 1 FROM w WHERE x = a OFFSET 0);
SELECT a FROM one WHERE EXISTS (WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT 1 FROM w WHERE x = a);
SELECT a, EXISTS (WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT 1 FROM w WHERE x = a) FROM one;
-- HAVING, and an enclosing query's aggregate as the compared value.
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT b FROM one GROUP BY b HAVING EXISTS (SELECT 1 FROM w WHERE x * 10 = b);
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT b, EXISTS (SELECT 1 FROM w WHERE x = count(a)) FROM one GROUP BY b;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT b FROM one GROUP BY b HAVING EXISTS (SELECT 1 FROM w WHERE x = sum(a));
-- Sequence values and errors past the first match.
WITH w AS MATERIALIZED (SELECT nextval('q') AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a) FROM one;
SELECT currval('q');
WITH w AS MATERIALIZED (SELECT nextval('q') AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x >= a) FROM one;
SELECT currval('q');
SELECT a, EXISTS (SELECT 1 WHERE a = 1 UNION ALL SELECT nextval('q')) FROM one;
SELECT currval('q');
SELECT a, EXISTS (SELECT 1 WHERE a = 1 UNION ALL SELECT 1 / (a - 1)) FROM one;
SELECT a, EXISTS (SELECT 1 WHERE a = 2 UNION ALL SELECT 1 / (a - 1)) FROM one;
WITH w AS MATERIALIZED (SELECT 10 / (3 - g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a + 4) FROM one;
WITH w AS MATERIALIZED (SELECT 10 / (3 - g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x >= a + 4) FROM one;
WITH w AS MATERIALIZED (SELECT g AS x FROM generate_series(0, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x > 0 AND 10 / x = a * 10) FROM one;
WITH w AS MATERIALIZED (SELECT g AS x FROM generate_series(0, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE 10 / x = a * 10) FROM one;
-- NULLs: EXISTS is never NULL.
WITH w AS MATERIALIZED (SELECT x FROM (VALUES (1), (NULL)) v(x)) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a), NOT EXISTS (SELECT 1 FROM w WHERE x = a) FROM (VALUES (1), (2), (NULL)) o(a) ORDER BY a;
WITH w AS MATERIALIZED (SELECT x, y FROM (VALUES (1, 1), (2, NULL)) v(x, y)) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a AND y = a) FROM (VALUES (1), (2), (NULL)) o(a) ORDER BY a;
-- A hashed set too large for hash_mem is not considered.
SET work_mem = '64kB';
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5000) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a) FROM one;
EXPLAIN (COSTS OFF) WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5000) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a), EXISTS (SELECT 1 FROM w WHERE x = a + 1 LIMIT 1) FROM one;
RESET work_mem;
-- Views and SQL functions.
CREATE VIEW v AS WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a + 1) AS e FROM one;
SELECT * FROM v;
SELECT pg_get_viewdef('v');
CREATE FUNCTION f(int) RETURNS boolean LANGUAGE sql AS $$ WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT EXISTS (SELECT 1 FROM w WHERE x = $1) $$;
SELECT f(1);
CREATE FUNCTION g(int) RETURNS SETOF boolean LANGUAGE sql AS $$ WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT EXISTS (SELECT 1 FROM w WHERE x = a + $1) FROM one $$;
SELECT g(1);
-- EXPLAIN shows the plan that runs.
EXPLAIN (COSTS OFF) WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a + 1) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a + 1), (SELECT 1 FROM w WHERE x = a + 2) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, EXISTS (SELECT 1 FROM t t2 WHERE t2.b = t.a * 10 AND t2.a = t.a) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, NOT EXISTS (SELECT 1 FROM t t2 WHERE t2.b = t.a * 10 AND t2.a > 1) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, CASE WHEN EXISTS (SELECT 1 FROM t t2 WHERE t2.b = t.a * 10) THEN 'y' ELSE 'n' END FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a FROM t WHERE EXISTS (SELECT 1 FROM t t2 WHERE t2.b = t.a * 10) OR a = 5;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, EXISTS (SELECT 1 FROM t t2 WHERE t2.b = t.a * 10 LIMIT 1) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, EXISTS (SELECT 1 FROM t t2 WHERE t2.b::numeric = t.a) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, EXISTS (SELECT 1 FROM t t2 WHERE t2.b::int8 = t.a) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT b FROM t GROUP BY b HAVING EXISTS (SELECT 1 FROM t t2 WHERE t2.a = t.b / 10);
EXPLAIN (COSTS OFF, VERBOSE) SELECT b, EXISTS (SELECT 1 FROM t t2 WHERE t2.a = count(t.a)) FROM t GROUP BY b;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, EXISTS (SELECT 1 FROM t t2 WHERE t2.a = t.a AND t2.b > t.b) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, EXISTS (SELECT 1 FROM t t2 WHERE t2.a = t.a AND t2.b = 10 AND t.b = 10) FROM t;
-- A conjunct reading only the enclosing row gates the scan once per row:
-- a stored table's, a WITH query's, a function's or a subquery's. A scan
-- whose gate fails does not run.
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, EXISTS (SELECT 1 FROM t t2 WHERE t2.a > t.a AND t.b = 10 AND (SELECT true)) FROM t;
EXPLAIN (COSTS OFF) SELECT a, (SELECT 1 FROM t t2 WHERE t2.a = t.a AND t.b = 10) FROM t;
EXPLAIN (COSTS OFF) SELECT a, (SELECT max(t2.a) FROM t t2 WHERE t2.a < t.a AND t.b = 20) FROM t;
SELECT a, (SELECT max(note(t2.a)) FROM t t2 WHERE t2.a < t.a AND t.b = 20) FROM t ORDER BY a;
EXPLAIN (COSTS OFF) WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a AND b = 10) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, EXISTS (SELECT 1 FROM w WHERE x = a AND b = 10) FROM one;
WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT a, (SELECT count(*) FROM w WHERE x <= a AND b = 20) FROM t ORDER BY a;
EXPLAIN (COSTS OFF) SELECT a, (SELECT count(*) FROM generate_series(1, 3) g WHERE g < a AND b = 20) FROM t;
SELECT a, (SELECT count(*) FROM generate_series(1, note(3)) g WHERE g < a AND b = 20) FROM t ORDER BY a;
EXPLAIN (COSTS OFF) SELECT a, (SELECT max(s.x) FROM (SELECT g AS x FROM generate_series(1, 3) g OFFSET 0) s WHERE s.x < a AND b = 20) FROM t;
SELECT a, (SELECT max(s.x) FROM (SELECT note(g) AS x FROM generate_series(1, 3) g OFFSET 0) s WHERE s.x < a AND b = 20) FROM t ORDER BY a;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, EXISTS (SELECT 1 FROM (VALUES (1), (2)) v(x) WHERE x = a AND b = 10) FROM t;
SELECT count(*) FROM generate_series(1, note(3)) WHERE false;
-- The select list folds before the one-time filter runs.
SELECT CASE WHEN a > 1 THEN 1 ELSE 2147483647 + 1 END FROM t WHERE 100 / 0.0 > 0;
SELECT a, EXISTS (SELECT g FROM generate_series(1, note(3)) g WHERE a = 2) FROM one;
CREATE FUNCTION gate_note(value int) RETURNS boolean LANGUAGE plpgsql STABLE AS $$
BEGIN
  RAISE NOTICE 'gate %', value;
  RETURN value = 10;
END
$$;
SELECT (SELECT count(*) FROM generate_series(1, 3) g WHERE gate_note(one.b)) FROM one;
CREATE ROLE gated_reader;
SET ROLE gated_reader;
SELECT count(*) FROM t WHERE false;
RESET ROLE;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, EXISTS (SELECT 1 FROM t t2 WHERE (t2.a, t2.b) = (t.a, t.b)), EXISTS (SELECT 1 FROM t t3 WHERE t3.b = t.b) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, EXISTS (SELECT 1 FROM t t2 WHERE t2.a = t.a OFFSET 0) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, EXISTS (SELECT 1 FROM t t2 WHERE t2.a = t.a AND t2.b = (SELECT 10)) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, EXISTS (SELECT 1 FROM t t2 WHERE t2.a = t.a + (SELECT 1)) FROM t;
EXPLAIN (COSTS OFF) SELECT a, EXISTS (WITH w AS MATERIALIZED (SELECT note(g) AS x FROM generate_series(1, 5) g) SELECT 1 FROM w WHERE x = a) FROM one;
EXPLAIN (COSTS OFF) SELECT * FROM v;
-- Subqueries over UNION ALL or VALUES read their branches as far as their
-- reader needs: EXISTS to the first row, a scalar subquery to its second,
-- IN, ANY and ALL run per row to the first deciding comparison, and a
-- hashed IN reads all.
SELECT EXISTS (SELECT 1 UNION ALL SELECT note(2));
SELECT EXISTS (SELECT 1, 2 UNION ALL SELECT 3, 4);
SELECT EXISTS (VALUES (1), (note(2)));
SELECT a, EXISTS (VALUES (a), (note(2))) FROM one;
SELECT a, EXISTS (SELECT note(a) UNION SELECT note(a + 1)) FROM one;
SELECT a, EXISTS (SELECT note(a) UNION ALL SELECT note(a + 1) ORDER BY 1) FROM one;
SELECT a, EXISTS (SELECT note(a) UNION ALL SELECT note(a + 1) OFFSET 1) FROM one;
SELECT a, EXISTS (SELECT note(a) UNION ALL SELECT note(a + 1) LIMIT 1) FROM one;
SELECT a, (SELECT note(a) UNION ALL SELECT note(a + 1) UNION ALL SELECT note(a + 2)) FROM one;
SELECT (SELECT note(1) UNION ALL SELECT note(2) UNION ALL SELECT note(3));
SELECT (VALUES (note(1)), (note(2)), (note(3)));
SELECT (SELECT 1 UNION ALL SELECT note(2) LIMIT 1);
SELECT a, (SELECT note(g) FROM generate_series(1, 3) g) FROM one;
SELECT a, (SELECT note(t.a) FROM t WHERE t.a >= one.a) FROM one;
SELECT a, ARRAY(SELECT note(a) UNION ALL SELECT note(a + 1) LIMIT 1) FROM one;
SELECT a, a IN (SELECT note(a) UNION ALL SELECT note(a + 1)) FROM one;
SELECT a, a = ANY (SELECT note(a) UNION ALL SELECT note(a + 1)) FROM one;
SELECT a, a < ANY (SELECT note(a + 1) UNION ALL SELECT note(a + 2)) FROM one;
SELECT a, a IN (SELECT note(a) UNION ALL SELECT note(a + 1) INTERSECT SELECT note(a + 2)) FROM one;
SELECT a, a IN (SELECT note(g) FROM generate_series(a, 3) g) FROM one;
SELECT a, a NOT IN (SELECT note(g) FROM generate_series(a, 3) g) FROM one;
SELECT a, a <> ALL (SELECT note(g) FROM generate_series(a, 3) g) FROM one;
SELECT a, (a, a) IN (SELECT note(g), g FROM generate_series(a, 3) g) FROM one;
SELECT a, NULL::int IN (SELECT note(g) FROM generate_series(a, 3) g) FROM one;
SELECT a, a IN (SELECT note(g) FROM generate_series(a, 3) g ORDER BY 1) FROM one;
SELECT a, a IN (SELECT note(g) FROM generate_series(a, 3) g LIMIT 2) FROM one;
SELECT a, a IN (SELECT max(note(g)) FROM generate_series(a, 3) g) FROM one;
SELECT a, a IN (SELECT note(g) FROM generate_series(1, 3) g) FROM one;
SELECT a, note(a) IN (SELECT note(g) FROM generate_series(5, 7) g) FROM one;
SELECT 1 IN (SELECT note(1) UNION ALL SELECT note(2));
SELECT a, a IN (SELECT 1 WHERE a = 1 UNION ALL SELECT 1 / (a - 1)) FROM one;
SELECT a, a IN (SELECT a UNION ALL SELECT nextval('q')) FROM one;
SELECT currval('q');
SELECT (values) FROM (SELECT 1 AS values) s;
