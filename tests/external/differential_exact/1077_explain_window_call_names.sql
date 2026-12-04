-- EXPLAIN VERBOSE prints a window function `OVER` its clause's name
-- (`w1`, ...) wherever it appears: inside an expression, in a sort key
-- above the windows, and read by an upper window from a lower one, in
-- parentheses. A window's integer constant is an expression, not an
-- output position.
CREATE TABLE ew (a int, b int);
INSERT INTO ew VALUES (1, 2), (3, 4), (5, 4);
EXPLAIN (VERBOSE, COSTS OFF) SELECT row_number() OVER (ORDER BY a) + 1 FROM ew;
EXPLAIN (VERBOSE, COSTS OFF)
  SELECT row_number() OVER (ORDER BY a), rank() OVER (ORDER BY a) * 2 FROM ew;
EXPLAIN (VERBOSE, COSTS OFF)
  SELECT sum(b) OVER (PARTITION BY a) - b, lag(b) OVER (ORDER BY b) FROM ew;
EXPLAIN (VERBOSE, COSTS OFF)
  SELECT coalesce(sum(b) OVER win, 0) FROM ew WINDOW win AS (ORDER BY a);
EXPLAIN (VERBOSE, COSTS OFF) SELECT a FROM ew ORDER BY row_number() OVER (ORDER BY a) + 1;
EXPLAIN (VERBOSE, COSTS OFF)
  SELECT * FROM (SELECT a, row_number() OVER (ORDER BY a) + 1 AS r FROM ew) s WHERE r > 2;
EXPLAIN (VERBOSE, COSTS OFF)
  SELECT count(*) FILTER (WHERE a > 0) OVER (ORDER BY a) + 1 FROM ew;
EXPLAIN (VERBOSE, COSTS OFF) SELECT row_number() OVER ();
EXPLAIN (VERBOSE, COSTS OFF) SELECT a, (SELECT row_number() OVER ()) FROM ew;
EXPLAIN (VERBOSE, COSTS OFF)
  SELECT a, (SELECT b + row_number() OVER () FROM ew x WHERE x.a = ew.a) FROM ew;
EXPLAIN (VERBOSE, COSTS OFF)
  SELECT 1 + rank() OVER (PARTITION BY b ORDER BY a), a FROM ew
  ORDER BY 1 + rank() OVER (PARTITION BY b ORDER BY a);
EXPLAIN (VERBOSE, COSTS OFF)
  SELECT sum(a) OVER (ORDER BY b) * count(*) OVER (ORDER BY b) FROM ew;
EXPLAIN (VERBOSE, COSTS OFF)
  SELECT sum(a) OVER w1, sum(a) OVER (ORDER BY b) + 1 FROM ew WINDOW w1 AS (PARTITION BY a);
SELECT a, rank() OVER (ORDER BY 1) FROM ew ORDER BY a;
SELECT a, count(*) OVER (PARTITION BY 2) FROM ew ORDER BY a;
SELECT a, b, rank() OVER (ORDER BY 2) AS r FROM ew ORDER BY a;
SELECT a, rank() OVER (ORDER BY b), rank() OVER (ORDER BY 2) FROM ew ORDER BY 1;
SELECT a, (SELECT row_number() OVER (ORDER BY a) + 1) FROM ew ORDER BY a;
-- A window key reading the enclosing query's column, also over external runs.
SELECT a, (SELECT row_number() OVER (ORDER BY a)) FROM ew ORDER BY a;
SELECT a, (SELECT a + row_number() OVER ()) FROM ew ORDER BY a;
SELECT a, (SELECT sum(v + a) OVER (ORDER BY v) FROM (VALUES (1)) x(v)) FROM ew ORDER BY a;
SELECT a, (SELECT sum(b) OVER (PARTITION BY ew.a) FROM ew y WHERE y.a = ew.a) FROM ew ORDER BY a;
