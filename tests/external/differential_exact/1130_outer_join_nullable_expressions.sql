-- An expression of a relation an outer join null-extends reads that
-- relation's columns as NULL above the join: coalesce(b, 3) is 3 there.
-- A subquery's output is NULL in a null-extended row whatever it computes.
CREATE TABLE mj1 (a int);
CREATE TABLE mj2 (b int);
CREATE TABLE mj3 (c int);
INSERT INTO mj1 VALUES (1), (2);
INSERT INTO mj2 VALUES (2), (3);
INSERT INTO mj3 VALUES (3), (4);
SELECT * FROM mj1 FULL JOIN mj2 ON a = b JOIN mj3 ON c = coalesce(b, 3) ORDER BY 1, 2;
ANALYZE mj1;
ANALYZE mj2;
ANALYZE mj3;
SELECT * FROM mj1 FULL JOIN mj2 ON a = b JOIN mj3 ON c = coalesce(b, 3) ORDER BY 1, 2;
SELECT a, b, c FROM mj1 FULL JOIN mj2 ON a = b JOIN mj3 ON c = coalesce(b, 3) ORDER BY 1, 2;
SELECT count(*) FROM mj1 FULL JOIN mj2 ON a = b JOIN mj3 ON c = coalesce(b, 3);
SELECT * FROM mj1 LEFT JOIN mj2 ON a = b JOIN mj3 ON c = coalesce(b, 3) ORDER BY 1;
SELECT * FROM mj1 LEFT JOIN mj2 ON a = b WHERE coalesce(b, 3) = 3 ORDER BY 1;
SELECT a, coalesce(b, 3) FROM mj1 LEFT JOIN mj2 ON a = b ORDER BY 1;
SELECT * FROM mj1 LEFT JOIN (SELECT b, coalesce(b, 3) AS x FROM mj2) s ON a = b ORDER BY 1;
SELECT * FROM mj1 LEFT JOIN (SELECT b, coalesce(b, 3) AS x FROM mj2) s ON a = b
  JOIN mj3 ON c = s.x ORDER BY 1;
SELECT * FROM mj1 LEFT JOIN (SELECT b, coalesce(b, 3) AS x FROM mj2) s ON a = b
  JOIN mj3 ON c = coalesce(s.b, 3) ORDER BY 1;
-- An expression that fails over the NULLs fails once a row is null-extended,
-- and only then.
SELECT * FROM mj1 FULL JOIN mj2 ON a = b
  JOIN mj3 ON c + 1 = coalesce(b, 0) / coalesce(b, 0) ORDER BY 1, 2;
SELECT * FROM mj1 JOIN mj2 ON a = b
  JOIN mj3 ON c - 1 = coalesce(b, 0) / coalesce(b, 0) ORDER BY 1, 2;
SELECT * FROM mj2 LEFT JOIN mj1 ON a = b
  JOIN mj3 ON c + 1 = coalesce(a, 0) / coalesce(a, 0) ORDER BY 1, 2;
-- Joins and unique keys by numeric, interval and time-with-zone values that
-- are equal under different representations.
CREATE TABLE nk (n numeric, i interval, t timetz);
CREATE UNIQUE INDEX nk_n ON nk (n);
CREATE UNIQUE INDEX nk_i ON nk (i);
INSERT INTO nk VALUES (1.0, '1 day', '10:00+02'), (2.50, '1 mon', '10:00+00');
INSERT INTO nk VALUES (1.000, '2 days', '11:00+02');
INSERT INTO nk VALUES (3, '30 days', '12:00+02');
SELECT x.n, y.n FROM nk x JOIN (VALUES (1::numeric), (2.5)) y(n) ON x.n = y.n ORDER BY 1;
SELECT x.i, y.i FROM nk x JOIN (VALUES ('24 hours'::interval), ('30 days')) y(i)
  ON x.i = y.i ORDER BY 1;
SELECT x.t, y.t FROM nk x JOIN (VALUES ('08:00+00'::timetz), ('10:00+02')) y(t)
  ON x.t = y.t ORDER BY 1;
SELECT n, count(*) FROM (VALUES (1.0), (1.00), (2.5), (2.500)) v(n) GROUP BY n ORDER BY 1;
DROP TABLE mj1, mj2, mj3, nk;
