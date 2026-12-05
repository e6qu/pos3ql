-- A window aggregate over a partially sorted input, cut by LIMIT, returns
-- the rows the full sort puts first.
CREATE TABLE t564 (a int, b int);
INSERT INTO t564 SELECT g % 4, g FROM generate_series(1, 200) g;
CREATE TABLE u564 (a int, b int);
INSERT INTO u564 SELECT CASE WHEN g <= 10 THEN 1 WHEN g <= 40 THEN 2 WHEN g <= 300 THEN 3 WHEN g <= 310 THEN 4 ELSE 5 + g % 3 END, g FROM generate_series(1, 700) g;
ANALYZE t564;
ANALYZE u564;
SELECT a, b, count(*) OVER (PARTITION BY a) FROM u564 WHERE a < 3 ORDER BY a, b DESC LIMIT 5;
