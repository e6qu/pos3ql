-- Outer joins whose ON and WHERE conditions read one side or both: the
-- conditions keep or null-extend the rows SQL says, wherever the plan runs
-- them.
CREATE TABLE x432 (a int, b int);
CREATE TABLE y432 (a int, b int);
INSERT INTO x432 SELECT g, g FROM generate_series(1, 10) g;
INSERT INTO y432 SELECT g, g FROM generate_series(5, 200) g;
ANALYZE x432;
ANALYZE y432;
SELECT * FROM x432 RIGHT JOIN y432 ON x432.a = y432.a WHERE y432.b < 12 ORDER BY y432.a;
SELECT * FROM x432 RIGHT JOIN y432 ON x432.a = y432.a AND x432.b > 6 WHERE y432.b < 12 ORDER BY y432.a;
SELECT * FROM x432 RIGHT JOIN y432 ON x432.a = y432.a AND y432.b > 6 WHERE y432.b < 12 ORDER BY y432.a;
SELECT * FROM x432 RIGHT JOIN y432 ON x432.a = y432.a WHERE y432.b < 12 AND x432.b IS NULL ORDER BY y432.a;
SELECT * FROM y432 LEFT JOIN x432 ON x432.a = y432.a AND x432.b > 6 WHERE y432.b < 12 ORDER BY y432.a;
SELECT * FROM x432 FULL JOIN y432 ON x432.a = y432.a WHERE y432.b < 12 ORDER BY y432.a;
SELECT count(*), count(x432.a), count(y432.a) FROM y432 FULL JOIN x432 ON x432.a = y432.a AND y432.b > 6;
