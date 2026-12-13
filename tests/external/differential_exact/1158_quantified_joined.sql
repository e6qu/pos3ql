CREATE TABLE quantified_join_left(n int, payload text);
INSERT INTO quantified_join_left
SELECT n, repeat('x', 45056) FROM generate_series(1, 3) AS n;
CREATE TABLE quantified_join_right(n int);
INSERT INTO quantified_join_right VALUES (1), (2), (3);
CREATE SEQUENCE quantified_join_calls;

-- The singleton inner relation makes the first two outer rows decisive.
-- A comparison must consume the next joined row before evaluating any
-- later projection that would call the sequence or fail.
SET enable_hashjoin = off;
SET enable_mergejoin = off;
SELECT a, a < ANY (
    SELECT CASE WHEN l.n = 3 THEN 10 / (l.n - 3)
                ELSE l.n + nextval('quantified_join_calls') * 0 END
    FROM quantified_join_left l CROSS JOIN quantified_join_right r WHERE r.n = 1)
FROM (VALUES (0), (1), (0)) AS probes(a);
SELECT currval('quantified_join_calls');

SELECT setval('quantified_join_calls', 1, false);
SELECT a, a >= ALL (
    SELECT CASE WHEN l.n = 3 THEN 10 / (l.n - 3)
                ELSE l.n + nextval('quantified_join_calls') * 0 END
    FROM quantified_join_left l JOIN quantified_join_right r ON l.n = r.n)
FROM (VALUES (0), (1), (0)) AS probes(a);
SELECT currval('quantified_join_calls');

-- A joined branch can decide the answer before the next branch evaluates
-- either its rows or its OFFSET.
SELECT 0 < ANY (
    SELECT 1 UNION ALL (
        SELECT l.n FROM quantified_join_left l JOIN quantified_join_right r USING (n)
        OFFSET 1 / (currval('quantified_join_calls') - 2)));

SELECT 0 < ANY (
    SELECT 1 UNION ALL (
        SELECT l.n FROM quantified_join_left l JOIN quantified_join_right r USING (n)
        ORDER BY l.n OFFSET 1 / (currval('quantified_join_calls') - 2)));

SELECT 3 > ANY ((SELECT l.n FROM quantified_join_left l JOIN quantified_join_right r USING (n)
                 ORDER BY l.n DESC)
                UNION ALL SELECT 1 / (currval('quantified_join_calls') - 2));

SELECT setval('quantified_join_calls', 1, false);
SET enable_material = off;
SELECT a, a < ANY (
    SELECT CASE WHEN l.n = 3 THEN 10 / (l.n - 3)
                ELSE l.n + nextval('quantified_join_calls') * 0 END
    FROM quantified_join_left l JOIN quantified_join_right r USING (n) ORDER BY l.n)
FROM (VALUES (0), (1), (0)) AS probes(a);
SELECT currval('quantified_join_calls');
RESET enable_material;
CHECKPOINT;

SELECT setval('quantified_join_calls', 1, false);
SELECT a, a < ANY (
    SELECT CASE WHEN l.n = 3 THEN 10 / (l.n - 3)
                ELSE l.n + nextval('quantified_join_calls') * 0 + length(l.payload) * 0 END
    FROM quantified_join_left l JOIN quantified_join_right r USING (n) ORDER BY l.n)
FROM (VALUES (0), (1), (0)) AS probes(a);
SELECT currval('quantified_join_calls');

-- Analysis executes the comparison and counts only the rows its subplan
-- returned. Here the second row's projection would raise division by zero.
SELECT setval('quantified_join_calls', 1, false);
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF)
SELECT 0 < ANY (SELECT CASE WHEN n = 1 THEN n + nextval('quantified_join_calls') * 0
                            ELSE 10 / (n - n) END FROM quantified_join_left);
SELECT currval('quantified_join_calls');

RESET enable_mergejoin;
RESET enable_hashjoin;
