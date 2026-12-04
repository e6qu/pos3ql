-- A FROM subquery's outputs that the query reads nowhere are not computed,
-- as PostgreSQL's planner drops them: a division by zero in one never fails.
-- Outputs the subquery sorts, groups, partitions or picks DISTINCT ON rows
-- by, set-returning and volatile outputs, and every output under DISTINCT,
-- a set operation other than a same-typed UNION ALL, or a whole-row
-- reference still run.
CREATE TABLE ut (x int, v varchar(5));
INSERT INTO ut VALUES (0, 'a'), (2, 'b');
CREATE TABLE ue (x int);
SELECT * FROM ut WHERE EXISTS (SELECT 1 FROM (SELECT 10 / ut.x) s);
SELECT count(*) FROM (SELECT 10 / x AS q, x FROM ut) s;
SELECT x FROM (SELECT 10 / x AS q, x FROM ut OFFSET 0) s;
SELECT x FROM (SELECT DISTINCT 10 / x AS q, x FROM ut) s;
SELECT x FROM (SELECT x, 10 / x FROM ut GROUP BY x) s;
SELECT x FROM (SELECT x, sum(10 / x) FROM ut GROUP BY x) s;
SELECT x FROM (SELECT x, 10 / x AS q FROM ut ORDER BY q) s;
SELECT x FROM (SELECT x, 10 / x AS q FROM ut UNION ALL SELECT 1, 1) s;
SELECT x FROM (SELECT x, 10 / x AS q FROM ut UNION SELECT 1, 1) s;
SELECT x FROM (SELECT x, 10 / x AS q FROM ut LIMIT 5) s;
SELECT x FROM (SELECT x, 10 / x AS q, random() AS r FROM ut OFFSET 0) s;
SELECT x FROM (SELECT x, generate_series(1, 10 / x) AS q FROM ut OFFSET 0) s;
SELECT x FROM (SELECT x, row_number() OVER (), 10 / x FROM ut) s;
SELECT x FROM (SELECT DISTINCT ON (x) x, 10 / x FROM ut) s;
SELECT * FROM ut WHERE EXISTS (SELECT 1 FROM (SELECT 10 / ut.x OFFSET 0) s);
SELECT * FROM ut WHERE x IN (SELECT y FROM (SELECT ut.x AS y, 10 / ut.x AS z) s);
SELECT * FROM ut, LATERAL (SELECT 1 FROM (SELECT 10 / ut.x) s) l;
WITH w AS (SELECT x, 10 / x AS q FROM ut) SELECT x FROM w;
WITH w AS MATERIALIZED (SELECT x, 10 / x AS q FROM ut) SELECT x FROM w;
SELECT x FROM (SELECT x, (SELECT 10 / ut.x) AS q FROM ut OFFSET 0) s;
-- An implicitly grouped subquery still returns its one row.
SELECT 1 AS one FROM (SELECT count(*), sum(10 / x) FROM ut) s;
SELECT 1 AS one FROM (SELECT count(*), sum(10 / x) FROM ue) s;
SELECT 1 AS one FROM (SELECT sum(10 / x) FROM ut HAVING count(*) > 5) s;
SELECT n FROM (SELECT count(*) AS n, sum(10 / x) FROM ut) s;
-- UNION ALL branches are trimmed only when their types agree.
SELECT x FROM (SELECT x, 10 / x AS q FROM ut UNION ALL SELECT 1, 1.5) s;
SELECT x FROM (SELECT x, 10 / x AS q FROM ut UNION ALL SELECT 1, 1 UNION ALL SELECT 3, 3) s ORDER BY x;
SELECT x FROM (SELECT x, 10 / x AS q FROM ut UNION ALL SELECT x, 10 / x FROM ut ORDER BY 1) s;
SELECT x FROM (SELECT x, 10 / x AS q FROM ut INTERSECT ALL SELECT 1, 1) s;
-- Whole-row reads, reads elsewhere in the query, and kept sort keys.
SELECT s FROM (SELECT x, 10 / x AS q FROM ut OFFSET 0) s;
SELECT s.* FROM (SELECT x, 10 / x AS q FROM ut OFFSET 0) s;
SELECT s.x FROM (SELECT x, 10 / x AS q FROM ut OFFSET 0) s ORDER BY s.q;
SELECT x FROM (SELECT x, 10 / x AS q FROM ut OFFSET 0) s WHERE q > 0;
SELECT x FROM (SELECT x, 10 / x AS q FROM ut ORDER BY 2) s;
SELECT x FROM (SELECT x, 10 / x AS q FROM ut GROUP BY 1, 2) s;
SELECT x FROM (SELECT x, 10 / x AS q, row_number() OVER (PARTITION BY 10 / x) FROM ut) s;
SELECT x FROM (SELECT x, 10 / x AS q, row_number() OVER w FROM ut WINDOW w AS (ORDER BY 10 / x)) s;
SELECT x FROM (SELECT x, sum(x) OVER (ORDER BY x), 10 / x FROM ut) s;
SELECT a.x FROM (SELECT x, 10 / x AS q FROM ut OFFSET 0) a JOIN (SELECT x, 10 / x AS q FROM ut OFFSET 0) b USING (x);
SELECT x FROM (SELECT x, 10 / x AS q FROM ut OFFSET 0) a NATURAL JOIN (SELECT x, 5 AS q FROM ut OFFSET 0) b;
SELECT a.x FROM (SELECT x, 10 / x AS q FROM ut OFFSET 0) a JOIN ut b ON a.q = b.x;
SELECT x FROM (SELECT x, q FROM (SELECT x, 10 / x AS q FROM ut OFFSET 0) i OFFSET 0) o;
SELECT x, pg_typeof(v) FROM (SELECT x, v, 10 / x AS q FROM ut OFFSET 0) s;
SELECT * FROM ut u, LATERAL (SELECT u.x + 1 AS y, 10 / u.x AS z OFFSET 0) l ORDER BY 1;
SELECT x FROM (SELECT x, 10 / x AS q FROM ut OFFSET 0) s GROUP BY x ORDER BY x;
SELECT count(*) FROM (SELECT x, 10 / x AS q FROM ut OFFSET 0) s;
SELECT (SELECT count(*) FROM (SELECT 10 / u.x AS q OFFSET 0) s) FROM ut u ORDER BY x;
SELECT (SELECT max(q) FROM (SELECT 10 / u.x AS q OFFSET 0) s) FROM ut u ORDER BY x;
CREATE VIEW uv AS SELECT x, 10 / x AS q FROM ut OFFSET 0;
SELECT x FROM uv ORDER BY x;
SELECT q FROM uv;
DROP VIEW uv;
-- Routine calls: volatile ones still run, others do not.
CREATE FUNCTION uf(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 10 / $1';
SELECT x FROM (SELECT x, uf(x) AS q FROM ut OFFSET 0) s;
CREATE FUNCTION uvf(int) RETURNS int LANGUAGE plpgsql VOLATILE AS 'BEGIN RAISE NOTICE ''uvf %'', $1; RETURN $1; END';
SELECT x FROM (SELECT x, uvf(x) AS q FROM ut OFFSET 0) s;
CREATE FUNCTION usf(int) RETURNS int LANGUAGE plpgsql STABLE AS 'BEGIN RAISE NOTICE ''usf %'', $1; RETURN $1; END';
SELECT x FROM (SELECT x, usf(x) AS q FROM ut OFFSET 0) s;
DROP FUNCTION uf(int);
DROP FUNCTION uvf(int);
DROP FUNCTION usf(int);
-- A routine body's name reads the subquery's column before the parameter.
CREATE FUNCTION urf(x int) RETURNS int LANGUAGE sql AS 'SELECT urf.x + x FROM (SELECT x, 10 / x AS q FROM ut WHERE x = 2) AS source';
SELECT urf(40);
CREATE FUNCTION urs(x int) RETURNS int LANGUAGE sql AS 'SELECT urs.x + x FROM (VALUES (2)) AS urs(x)';
SELECT urs(40);
DROP FUNCTION urf(int);
DROP FUNCTION urs(int);
-- Grouping sets of only empty sets give one row each, read or not.
SELECT count(*) FROM (SELECT count(*) FROM ue GROUP BY GROUPING SETS ((), ())) s;
SELECT count(*) FROM (SELECT count(*) FROM ut GROUP BY GROUPING SETS ((), (), ())) s;
SELECT * FROM (SELECT 1 FROM ut GROUP BY GROUPING SETS ((), ())) s;
SELECT * FROM (SELECT 1 FROM ue GROUP BY ()) s;
SELECT * FROM (SELECT 1 FROM ut GROUP BY ()) s;
SELECT 1 FROM ut GROUP BY () FOR UPDATE;
SELECT 1 FROM ut GROUP BY GROUPING SETS ((), ()) FOR UPDATE;
DROP TABLE ut;
DROP TABLE ue;
