-- EXPLAIN ANALYZE of windows over a join counts the plan PostgreSQL's join
-- search chose, whose nodes produce the windows' input. BUFFERS is on by
-- default under ANALYZE (PostgreSQL 18); a query reading no relation counts
-- none.
CREATE TABLE wa935 (x int, k int);
CREATE TABLE wb935 (y int, k int);
INSERT INTO wa935 SELECT g, g % 50 FROM generate_series(1, 600) g;
INSERT INTO wb935 SELECT g % 40, g FROM generate_series(1, 300) g;
ANALYZE wa935, wb935;
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) SELECT 1 + 1;
SELECT sum(wa935.x) OVER (ORDER BY wa935.x, wb935.k) FROM wa935, wb935 WHERE wa935.k = wb935.k
  ORDER BY 1 DESC LIMIT 3;
DROP TABLE wa935, wb935;
