-- Grouping by sorted input (hash aggregation off) gives one row per group,
-- with or without ORDER BY and LIMIT.
CREATE TABLE t794 (a int, b int, c text, d numeric);
INSERT INTO t794 SELECT g, g % 7, 'v' || (g % 50), g / 3.0 FROM generate_series(1, 3000) g;
ANALYZE t794;
SET enable_hashagg = off;
SELECT b, count(*), sum(a) FROM t794 GROUP BY b;
SELECT c, b, count(*) FROM t794 WHERE a < 120 GROUP BY c, b ORDER BY b DESC LIMIT 12;
RESET enable_hashagg;
