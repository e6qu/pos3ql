-- EXPLAIN names the relations of the whole statement once, as
-- PostgreSQL's set_rtable_names does: the statement's own first, then each
-- subplan's by number, an inner subplan before the one holding it, so a
-- repeated name takes the first free suffix across subplans, WITH queries
-- and LATERAL items. VERBOSE prints the expressions it reads: a WITH query's
-- columns and the enclosing query's qualified, a removed subquery's outputs
-- parenthesized, a LATERAL item's conditions on its scan.
CREATE TABLE t (a int);
INSERT INTO t VALUES (1), (2);
CREATE TABLE u2 (b int);
INSERT INTO u2 VALUES (10), (20);
CREATE TABLE v3 (k int);
INSERT INTO v3 VALUES (1);
-- Recursive WITH queries in subplans, LATERAL items and EXISTS.
EXPLAIN (COSTS OFF) SELECT a, (WITH RECURSIVE w(x) AS (SELECT a UNION ALL SELECT x + 1 FROM w WHERE x < 3) SELECT sum(x) FROM w) FROM t;
EXPLAIN (COSTS OFF) SELECT a, (SELECT (WITH RECURSIVE w(x) AS (SELECT b UNION ALL SELECT x + a FROM w WHERE x < 25) SELECT sum(x) FROM w) FROM u2 LIMIT 1) FROM t;
EXPLAIN (COSTS OFF) SELECT a, d.c FROM t, LATERAL (WITH RECURSIVE w(x) AS (SELECT a UNION ALL SELECT x + 1 FROM w WHERE x < 3) SELECT count(*) AS c FROM w) d;
EXPLAIN (COSTS OFF) SELECT a FROM t WHERE EXISTS (WITH RECURSIVE w(x) AS (SELECT a UNION ALL SELECT x + 1 FROM w WHERE x < 3) SELECT 1 FROM w WHERE x = 3);
EXPLAIN (COSTS OFF) WITH RECURSIVE w(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM w WHERE x < 3) SELECT x, (SELECT count(*) FROM w w2 WHERE w2.x <= w.x) FROM w;
EXPLAIN (COSTS OFF) SELECT a, (SELECT count(*) FROM t WHERE a > 1), (SELECT max(b) FROM u2 t WHERE b > 1) FROM t;
-- A subquery without FROM reads a WITH query.
EXPLAIN (COSTS OFF) SELECT (WITH w(x) AS MATERIALIZED (SELECT 1) SELECT sum(x) FROM w);
SELECT (WITH RECURSIVE w(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM w WHERE x < 3) SELECT sum(x) FROM w);
-- VERBOSE outputs.
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, (WITH w(x) AS MATERIALIZED (SELECT a + 1) SELECT x FROM w) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, (WITH w AS MATERIALIZED (SELECT 5 AS x) SELECT x + a FROM w) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) WITH w(x) AS MATERIALIZED (SELECT 1 + 1) SELECT x FROM w;
EXPLAIN (COSTS OFF, VERBOSE) WITH RECURSIVE w(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM w WHERE x < 3) SELECT sum(x) FROM w;
EXPLAIN (COSTS OFF, VERBOSE) SELECT (WITH RECURSIVE w(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM w WHERE x < 3) SELECT sum(x) FROM w);
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, (WITH w AS MATERIALIZED (SELECT b AS x FROM u2) SELECT sum(x) FROM w) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT sum(a) FROM (SELECT a FROM t OFFSET 0) s;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, (WITH RECURSIVE w(x) AS (SELECT a UNION ALL SELECT x + 1 FROM w WHERE x < 3) SELECT sum(x) FROM w) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, d.c FROM t, LATERAL (WITH RECURSIVE w(x) AS (SELECT a UNION ALL SELECT x + 1 FROM w WHERE x < 3) SELECT count(*) AS c FROM w) d;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, d.c FROM t, LATERAL (SELECT count(*) AS c FROM u2 WHERE b > a) d;
EXPLAIN (COSTS OFF, VERBOSE) SELECT * FROM t, LATERAL (SELECT 5 AS c, count(*) AS n, true AS f, max(b) AS m FROM u2 WHERE b > a) d;
-- A LATERAL item's conditions: on its scan, pushed into it, or on its join.
EXPLAIN (COSTS OFF) SELECT * FROM t, LATERAL (SELECT count(*) AS c FROM u2 WHERE b > a) d WHERE t.a > 1;
EXPLAIN (COSTS OFF) SELECT * FROM t, LATERAL (SELECT count(*) AS c FROM u2 WHERE b > a) d WHERE d.c > 1;
EXPLAIN (COSTS OFF) SELECT * FROM t, LATERAL (SELECT count(*) AS c FROM u2 WHERE b > a) d WHERE d.c = t.a;
EXPLAIN (COSTS OFF) SELECT * FROM t, LATERAL (SELECT count(*) AS c FROM u2 WHERE b > a) d WHERE d.c < a + 5;
EXPLAIN (COSTS OFF) SELECT * FROM t JOIN LATERAL (SELECT count(*) AS c FROM u2 WHERE b > a) d ON d.c < t.a;
EXPLAIN (COSTS OFF) SELECT * FROM t LEFT JOIN LATERAL (SELECT count(*) AS c FROM u2 WHERE b > a) d ON d.c < t.a WHERE t.a > 0;
EXPLAIN (COSTS OFF) SELECT * FROM t, LATERAL generate_series(1, a) g WHERE g > t.a;
EXPLAIN (COSTS OFF) SELECT * FROM t, LATERAL (SELECT b FROM u2 WHERE b > a ORDER BY b LIMIT 1) d WHERE d.b < t.a + 30;
SELECT * FROM t, LATERAL (SELECT count(*) AS c FROM u2 WHERE b > a * 10) d WHERE d.c > 0 ORDER BY a;
SELECT * FROM t LEFT JOIN LATERAL (SELECT count(*) AS c FROM u2 WHERE b > a * 10) d ON d.c < t.a ORDER BY a;
SELECT * FROM t, LATERAL generate_series(1, a) g WHERE g > 1 ORDER BY a, g;
-- A correlated subquery reads the enclosing query's FROM items, whatever
-- they are: a subquery, a function, a WITH query, a join.
EXPLAIN (COSTS OFF) SELECT x, (SELECT count(*) FROM u2 WHERE b > x) FROM (SELECT a AS x FROM t OFFSET 0) s;
EXPLAIN (COSTS OFF) SELECT g, (SELECT count(*) FROM u2 WHERE b > g) FROM generate_series(1, 3) g;
EXPLAIN (COSTS OFF) WITH w AS MATERIALIZED (SELECT 1 AS x) SELECT x, (SELECT count(*) FROM u2 WHERE b > x) FROM w;
EXPLAIN (COSTS OFF) WITH w AS MATERIALIZED (SELECT 1 AS x) SELECT x, (SELECT count(*) FROM w w2 WHERE w2.x <= w.x) FROM w;
EXPLAIN (COSTS OFF) WITH w AS MATERIALIZED (SELECT 1 AS x) SELECT a, (SELECT count(*) FROM w WHERE x <= a) FROM t;
SET enable_mergejoin = off;
EXPLAIN (COSTS OFF) SELECT a, k, (SELECT count(*) FROM u2 WHERE b > a + k) FROM t LEFT JOIN v3 ON a = k;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a, k, (SELECT count(*) FROM u2 WHERE b > a + k) FROM t LEFT JOIN v3 ON a = k;
RESET enable_mergejoin;
SELECT a, k, (SELECT count(*) FROM u2 WHERE b > a + k) FROM t LEFT JOIN v3 ON a = k ORDER BY a;
SELECT g, (SELECT count(*) FROM u2 WHERE b > g * 8) FROM generate_series(1, 3) g ORDER BY g;
