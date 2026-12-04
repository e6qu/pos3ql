-- Sorted queries cut by LIMIT and OFFSET return the rows a full sort puts
-- first.
CREATE TABLE t476 (a int, b int);
INSERT INTO t476 SELECT g % 10, g FROM generate_series(1, 100) g;
CREATE TABLE u476 (a int, c text);
INSERT INTO u476 SELECT g, 'x' || g FROM generate_series(1, 20) g;
ANALYZE t476;
ANALYZE u476;
-- The bounded sort returns the rows a full sort puts first.
SELECT b FROM t476 ORDER BY a DESC, b LIMIT 3 OFFSET 2;
SELECT a, count(*) FROM t476 GROUP BY a ORDER BY count(*) DESC, a LIMIT 2;
SELECT a FROM t476 UNION SELECT a FROM u476 ORDER BY 1 DESC LIMIT 3;
