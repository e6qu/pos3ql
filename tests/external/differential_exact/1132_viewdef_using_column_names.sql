-- The column names pg_get_viewdef and pg_get_ruledef print, chosen as
-- ruleutils' set_using_names, set_relation_column_names and
-- set_join_column_names choose them. A USING column's name is pushed down
-- to the input columns it merges. When an unaliased join merges a column
-- into a new value (a FULL join's COALESCE, or a coerced input), every
-- other column of the query level named as any USING column is renamed
-- with the first free _N suffix, and its item prints the new names as a
-- column alias list. An aliased join numbers its repeated names; a
-- relation's alias list prints only when it changes a name; a subquery's
-- repeated output names are numbered. Sort keys that would read back as an
-- output column of another value are qualified.
CREATE TABLE vu1 (a int, d int);
CREATE TABLE vu2 (a int, d int);
CREATE TABLE vu3 (a int, d int);
CREATE TABLE vu4 (a int, d int);
CREATE TABLE vub (a bigint, d int);
CREATE TABLE vuc (a int, c int);
CREATE TABLE vud (c int, e int);
CREATE TABLE vux (a int, d int, e int);
ALTER TABLE vux DROP COLUMN d;
CREATE TABLE vul (aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa int, z int);
CREATE TABLE vum (aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa int, y int);
INSERT INTO vu1 VALUES (1, 10), (2, 20);
INSERT INTO vu2 VALUES (2, 200), (3, 300);
INSERT INTO vu3 VALUES (1, 1000), (3, 3000);
INSERT INTO vub VALUES (1, 5), (4, 6);
INSERT INTO vux VALUES (7, 8);
-- A FULL join's merged column: other columns named a are renamed.
CREATE VIEW vw01 AS SELECT vu1.a AS a1, vu3.a AS a3, vu3.d FROM vu1 FULL JOIN vu2 USING (a), vu3 WHERE vu3.a > 0;
CREATE VIEW vw02 AS SELECT vu1.a AS a1, vu3.a AS a3 FROM vu1 FULL JOIN vu2 USING (a), vu3 FULL JOIN vub USING (a);
CREATE VIEW vw03 AS SELECT vu3.a, vu1.d FROM vu1 FULL JOIN vu2 USING (a), vu3;
CREATE VIEW vw04 AS SELECT u.a, vu3.a AS a3 FROM vu1 FULL JOIN vu2 USING (a) AS u, vu3;
CREATE VIEW vw05 AS SELECT vu1.d AS d1, vu3.d AS d3, vu3.a AS a3 FROM vu1 FULL JOIN vu2 USING (a, d), vu3;
CREATE VIEW vw06 AS SELECT a, vu1.d FROM vu1 FULL JOIN vu2 USING (a) FULL JOIN vu3 USING (a);
CREATE VIEW vw07 AS SELECT a FROM vu1 FULL JOIN vu2 USING (a) FULL JOIN vu3 USING (a) FULL JOIN vub USING (a);
SELECT pg_get_viewdef('vw01'::regclass);
SELECT pg_get_viewdef('vw02'::regclass);
SELECT pg_get_viewdef('vw03'::regclass);
SELECT pg_get_viewdef('vw04'::regclass);
SELECT pg_get_viewdef('vw05'::regclass);
SELECT pg_get_viewdef('vw06'::regclass);
SELECT pg_get_viewdef('vw07'::regclass);
SELECT * FROM vw01 ORDER BY 1, 2;
SELECT * FROM vw02 ORDER BY 1, 2;
SELECT * FROM vw07 ORDER BY 1;
-- Coerced inputs: a LEFT join's coerced left side is a new value; an
-- inner join reads its uncoerced side, and a LEFT join a preserved side
-- that needs no coercion.
CREATE VIEW vw08 AS SELECT vu1.a AS a1, vu3.a AS a3 FROM vu1 LEFT JOIN vub USING (a), vu3;
CREATE VIEW vw09 AS SELECT vu1.a AS a1, vu3.a AS a3 FROM vu1 JOIN vub USING (a), vu3;
CREATE VIEW vw10 AS SELECT vu1.a AS a1, vu3.a AS a3 FROM vub LEFT JOIN vu1 USING (a), vu3;
SELECT pg_get_viewdef('vw08'::regclass);
SELECT pg_get_viewdef('vw09'::regclass);
SELECT pg_get_viewdef('vw10'::regclass);
-- Joins over the merged column: ON conditions, later USING joins, NATURAL
-- joins and joins of other columns.
CREATE VIEW vw11 AS SELECT vu1.a AS a1, vu3.a AS a3 FROM vu1 FULL JOIN vu2 USING (a) JOIN vu3 ON vu3.a = vu1.a;
CREATE VIEW vw12 AS SELECT vu1.a AS a1, vu3.a AS a3, x.a AS ax FROM (vu1 FULL JOIN vu2 USING (a)) FULL JOIN vu3 USING (a), vu3 x;
CREATE VIEW vw13 AS SELECT vu1.a AS a1 FROM vu1 NATURAL FULL JOIN vu2, vu3;
CREATE VIEW vw14 AS SELECT vu1.a AS a1, u.a AS ua FROM vu1 FULL JOIN vu2 USING (a), vu3 JOIN vub USING (a) AS u;
CREATE VIEW vw15 AS SELECT vu1.a AS a1, vu3.a AS a3, vud.c AS dc FROM vu1 FULL JOIN vuc USING (a) JOIN vud USING (c), vu3;
CREATE VIEW vw16 AS SELECT c, vuc.a AS ac, vu1.a AS a1, vud.c AS dc FROM vuc FULL JOIN vud USING (c) JOIN vu1 USING (a);
SELECT pg_get_viewdef('vw11'::regclass);
SELECT pg_get_viewdef('vw12'::regclass);
SELECT pg_get_viewdef('vw13'::regclass);
SELECT pg_get_viewdef('vw14'::regclass);
SELECT pg_get_viewdef('vw15'::regclass);
SELECT pg_get_viewdef('vw16'::regclass);
-- Aliased joins: repeated names are numbered, a column alias of a merged
-- column is pushed down to its inputs, and an aliased join is not
-- renamed from outside.
CREATE VIEW vw17 AS SELECT j.a, vu3.a AS a3 FROM (vu1 FULL JOIN vu2 USING (a)) j, vu3;
CREATE VIEW vw18 AS SELECT 1 AS one FROM (vu1 CROSS JOIN vu2) j;
CREATE VIEW vw19 AS SELECT j.x FROM (vu1 JOIN vu2 USING (a)) j(x);
CREATE VIEW vw20 AS SELECT j.x, vu3.a AS a3 FROM (vu1 FULL JOIN vu2 USING (a)) j(x), vu3;
CREATE VIEW vw21 AS SELECT j.a, x.a AS ax FROM (vu1 FULL JOIN vu2 USING (a)) j FULL JOIN vu3 USING (a), vu3 x;
CREATE VIEW vw22 AS SELECT k.a, x.a AS ax FROM ((vu1 FULL JOIN vu2 USING (a)) j FULL JOIN vu3 USING (a)) k, vu3 x;
CREATE VIEW vw23 AS SELECT j.p, j.q FROM (vu1 JOIN vu3 ON vu1.a = vu3.a) j(p, q);
SELECT pg_get_viewdef('vw17'::regclass);
SELECT pg_get_viewdef('vw18'::regclass);
SELECT pg_get_viewdef('vw19'::regclass);
SELECT pg_get_viewdef('vw20'::regclass);
SELECT pg_get_viewdef('vw21'::regclass);
SELECT pg_get_viewdef('vw22'::regclass);
SELECT pg_get_viewdef('vw23'::regclass);
SELECT * FROM vw17 ORDER BY 1, 2;
SELECT * FROM vw20 ORDER BY 1, 2;
-- Other FROM items in a renaming level: functions, column definition
-- lists, JSON_TABLE, VALUES, subqueries, WITH queries, views, LATERAL
-- subqueries, dropped columns, aliases and quoted names.
CREATE VIEW vw24 AS SELECT vu1.a AS a1, g.a AS g FROM vu1 FULL JOIN vu2 USING (a), generate_series(1, 2) g(a);
CREATE VIEW vw25 AS SELECT vu1.a AS a1, r.a AS ra FROM vu1 FULL JOIN vu2 USING (a), json_to_record('{"a": 1}') AS r(a int, b text);
CREATE VIEW vw26 AS SELECT vu1.a AS a1, jt.a AS ja FROM vu1 FULL JOIN vu2 USING (a), JSON_TABLE('[1]'::jsonb, '$[*]' COLUMNS (a int PATH '$')) jt;
CREATE VIEW vw27 AS SELECT vu1.a AS a1, v.a AS va FROM vu1 FULL JOIN vu2 USING (a), (VALUES (1, 2)) v(a, b);
CREATE VIEW vw28 AS SELECT vu1.a AS a1, s.a AS s FROM vu1 FULL JOIN vu2 USING (a), (SELECT a FROM vu3) s;
CREATE VIEW vw29 AS WITH c AS (SELECT 1 AS a) SELECT vu1.a AS a1, c.a AS c FROM vu1 FULL JOIN vu2 USING (a), c;
CREATE VIEW vw30 AS SELECT vu1.a AS a1, vw01.a3, vw01.a1 AS v FROM vu1 FULL JOIN vu2 USING (a), vw01;
CREATE VIEW vw31 AS SELECT vu1.a AS a1, s.b FROM vu1 FULL JOIN vu2 USING (a), LATERAL (SELECT vu3.a + vu1.a AS b FROM vu3) s;
CREATE VIEW vw32 AS SELECT vu1.a AS a1, vux.a AS ax, vux.e FROM vu1 FULL JOIN vu2 USING (a), vux;
CREATE VIEW vw33 AS SELECT vu1.a AS a1 FROM vu1 FULL JOIN vu2 USING (a), vu3 x(a_1, a);
CREATE VIEW vw34 AS SELECT vu1.a AS a1, a.a AS aa FROM vu1 FULL JOIN vu2 USING (a), vu3 a;
CREATE VIEW vw35 AS SELECT vu1.a AS a1, "T"."a" AS a3 FROM vu1 FULL JOIN vu2 USING (a), vu3 AS "T";
CREATE VIEW vw36 AS SELECT vul.z, vum.y FROM vul FULL JOIN vum USING (aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa), vu3 x(aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa);
CREATE VIEW vw37 AS SELECT vu1.a AS a1, x.p FROM vu1 FULL JOIN vu2 USING (a), vu3 x(p);
SELECT pg_get_viewdef('vw24'::regclass);
SELECT pg_get_viewdef('vw25'::regclass);
SELECT pg_get_viewdef('vw26'::regclass);
SELECT pg_get_viewdef('vw27'::regclass);
SELECT pg_get_viewdef('vw28'::regclass);
SELECT pg_get_viewdef('vw29'::regclass);
SELECT pg_get_viewdef('vw30'::regclass);
SELECT pg_get_viewdef('vw31'::regclass);
SELECT pg_get_viewdef('vw32'::regclass);
SELECT pg_get_viewdef('vw33'::regclass);
SELECT pg_get_viewdef('vw34'::regclass);
SELECT pg_get_viewdef('vw35'::regclass);
SELECT pg_get_viewdef('vw36'::regclass);
SELECT pg_get_viewdef('vw37'::regclass);
SELECT * FROM vw30 ORDER BY 1, 2, 3;
SELECT * FROM vw32 ORDER BY 1, 2;
-- Renamed columns read everywhere: star expansions, whole rows, ROW(),
-- WHERE subqueries, GROUP BY, HAVING, windows, DISTINCT ON, ORDER BY and
-- locking clauses; a subquery or WITH query is its own level.
CREATE VIEW vw38 AS SELECT vu3.*, vu1.a AS a1 FROM vu1 FULL JOIN vu2 USING (a), vu3;
CREATE VIEW vw39 AS SELECT vu3 AS r, (ROW(vu3.*) IS NULL) AS w, row_to_json(vu3) AS j, vu1.a AS a1 FROM vu1 FULL JOIN vu2 USING (a), vu3;
CREATE VIEW vw40 AS SELECT vu1.a AS a1 FROM vu1 FULL JOIN vu2 USING (a), vu3 WHERE EXISTS (SELECT 1 FROM vu4 WHERE vu4.a = vu3.a);
CREATE VIEW vw41 AS SELECT count(*) AS n FROM vu1 FULL JOIN vu2 USING (a), vu3 GROUP BY vu3.a HAVING vu3.a > 1;
CREATE VIEW vw42 AS SELECT vu1.a AS a1, sum(vu3.d) OVER (PARTITION BY vu3.a ORDER BY vu3.d) AS s FROM vu1 FULL JOIN vu2 USING (a), vu3 WINDOW w AS (PARTITION BY vu3.a);
CREATE VIEW vw43 AS SELECT DISTINCT ON (vu3.a) vu3.a, vu1.d FROM vu1 FULL JOIN vu2 USING (a), vu3 ORDER BY vu3.a, vu1.d;
CREATE VIEW vw44 AS SELECT vu1.a AS a1, vu3.a AS a3 FROM vu1 FULL JOIN vu2 USING (a), vu3 FOR UPDATE OF vu3;
CREATE VIEW vw45 AS SELECT a1 FROM (SELECT vu1.a AS a1 FROM vu1 FULL JOIN vu2 USING (a), vu3) s, vu3;
CREATE VIEW vw46 AS WITH w AS (SELECT vu3.a AS a3, vu1.a AS a1 FROM vu1 FULL JOIN vu2 USING (a), vu3) SELECT * FROM w;
CREATE VIEW vw47 AS SELECT vu3.a AS a3, (SELECT count(*) FROM vu1 FULL JOIN vu2 USING (a) WHERE vu3.a > 0) AS n FROM vu3;
CREATE VIEW vw48 AS SELECT vu1.a AS a1, vu3.a AS a3 FROM vu1 FULL JOIN vu2 USING (a), vu3 UNION ALL SELECT 1, 2;
CREATE VIEW vw49 AS SELECT vu3.d AS a, vu1.a AS d FROM vu1 FULL JOIN vu2 USING (a), vu3 ORDER BY a;
SELECT pg_get_viewdef('vw38'::regclass);
SELECT pg_get_viewdef('vw39'::regclass);
SELECT pg_get_viewdef('vw40'::regclass);
SELECT pg_get_viewdef('vw41'::regclass);
SELECT pg_get_viewdef('vw42'::regclass);
SELECT pg_get_viewdef('vw43'::regclass);
SELECT pg_get_viewdef('vw44'::regclass);
SELECT pg_get_viewdef('vw45'::regclass);
SELECT pg_get_viewdef('vw46'::regclass);
SELECT pg_get_viewdef('vw47'::regclass);
SELECT pg_get_viewdef('vw48'::regclass);
SELECT pg_get_viewdef('vw49'::regclass);
SELECT * FROM vw38 ORDER BY 1, 2, 3;
SELECT * FROM vw39 ORDER BY 4, 3::text;
-- Without a join: a relation's alias list prints when it changes a name,
-- a subquery's repeated names are numbered, a WITH query keeps its written
-- alias, and a sort key that would read as another output column is
-- qualified.
CREATE VIEW vw50 AS SELECT x.a FROM vu3 x(a, d);
CREATE VIEW vw51 AS SELECT x.p FROM vu3 x(p);
CREATE VIEW vw52 AS SELECT * FROM (SELECT 1 AS a, 2 AS a) s(x);
CREATE VIEW vw53 AS SELECT 1 AS one FROM (SELECT 1 AS a, 2 AS a) s;
CREATE VIEW vw54 AS WITH w AS (SELECT 1 AS a) SELECT w.a FROM w w;
CREATE VIEW vw55 AS SELECT d AS a, a AS d FROM vu3 ORDER BY a, d;
CREATE VIEW vw56 AS SELECT d AS a, a AS b FROM vu3 GROUP BY a, d ORDER BY a;
CREATE VIEW vw57 AS SELECT d + 1 AS a FROM vu3 ORDER BY vu3.a;
CREATE VIEW vw58 AS SELECT d AS a, a AS d FROM vu3 ORDER BY a NULLS FIRST, d DESC;
CREATE VIEW vw59 AS SELECT d AS a, sum(a) OVER (ORDER BY a) AS s FROM vu3;
CREATE VIEW vw60 AS SELECT DISTINCT ON (a) d AS a FROM vu3 ORDER BY a;
CREATE VIEW vw61 AS SELECT 1 AS one FROM ROWS FROM (generate_series(1, 2), generate_series(3, 4)) r;
SELECT pg_get_viewdef('vw50'::regclass);
SELECT pg_get_viewdef('vw51'::regclass);
SELECT pg_get_viewdef('vw52'::regclass);
SELECT pg_get_viewdef('vw53'::regclass);
SELECT pg_get_viewdef('vw54'::regclass);
SELECT pg_get_viewdef('vw55'::regclass);
SELECT pg_get_viewdef('vw56'::regclass);
SELECT pg_get_viewdef('vw57'::regclass);
SELECT pg_get_viewdef('vw58'::regclass);
SELECT pg_get_viewdef('vw59'::regclass);
SELECT pg_get_viewdef('vw60'::regclass);
SELECT pg_get_viewdef('vw61'::regclass);
SELECT * FROM vw55;
SELECT * FROM vw58;
-- Pretty printing, a wrap column, \d+ and a materialized view.
SELECT pg_get_viewdef('vw02'::regclass, true);
SELECT pg_get_viewdef('vw20'::regclass, true);
SELECT pg_get_viewdef('vw22'::regclass, true);
SELECT pg_get_viewdef('vw49'::regclass, true);
SELECT pg_get_viewdef('vw01'::regclass, 20);
\d+ vw14
CREATE MATERIALIZED VIEW vm1 AS SELECT vu1.a AS a1, vu3.a AS a3 FROM vu1 FULL JOIN vu2 USING (a), vu3;
SELECT pg_get_viewdef('vm1'::regclass);
SELECT pg_get_viewdef('vm1'::regclass, true);
SELECT * FROM vm1 ORDER BY 1, 2;
-- Rules: OLD, NEW and an UPDATE or DELETE target share the action's level;
-- a renamed target prints its alias, not its columns.
CREATE RULE vr1 AS ON INSERT TO vu3 DO ALSO INSERT INTO vu4 SELECT vu1.a, new.a FROM vu1 FULL JOIN vu2 USING (a);
CREATE RULE vr2 AS ON UPDATE TO vu3 DO ALSO UPDATE vu4 SET d = vu1.d + new.a FROM vu1 FULL JOIN vu2 USING (a) WHERE vu4.a = vu1.a;
CREATE RULE vr3 AS ON DELETE TO vu3 DO ALSO DELETE FROM vu4 USING vu1 FULL JOIN vu2 USING (a) WHERE vu4.a = old.a;
CREATE RULE vr4 AS ON UPDATE TO vu4 DO ALSO UPDATE vub AS vub SET d = new.a;
CREATE RULE vr5 AS ON INSERT TO vu1 DO ALSO SELECT vu2.a, new.a AS n FROM vu2 FULL JOIN vu3 USING (a);
CREATE RULE vr6 AS ON DELETE TO vu1 DO INSTEAD DELETE FROM vu4 USING vu2 FULL JOIN vu3 USING (a), vu1 z WHERE vu4.a = z.a RETURNING vu4.*;
SELECT rulename, pg_get_ruledef(oid) FROM pg_rewrite WHERE rulename LIKE 'vr_' ORDER BY rulename;
SELECT rulename, pg_get_ruledef(oid, true) FROM pg_rewrite WHERE rulename LIKE 'vr_' ORDER BY rulename;
DROP RULE vr1 ON vu3;
DROP RULE vr2 ON vu3;
DROP RULE vr3 ON vu3;
DROP RULE vr4 ON vu4;
DROP RULE vr5 ON vu1;
DROP RULE vr6 ON vu1;
DROP MATERIALIZED VIEW vm1;
DROP VIEW vw30;
DROP VIEW vw01, vw02, vw03, vw04, vw05, vw06, vw07, vw08, vw09, vw10, vw11, vw12, vw13, vw14, vw15;
DROP VIEW vw16, vw17, vw18, vw19, vw20, vw21, vw22, vw23, vw24, vw25, vw26, vw27, vw28, vw29, vw31;
DROP VIEW vw32, vw33, vw34, vw35, vw36, vw37, vw38, vw39, vw40, vw41, vw42, vw43, vw44, vw45, vw46;
DROP VIEW vw47, vw48, vw49, vw50, vw51, vw52, vw53, vw54, vw55, vw56, vw57, vw58, vw59, vw60, vw61;
-- An aliased join hides its members, which its own conditions still name.
CREATE VIEW vw62 AS SELECT j.p, j.q FROM (vu1 JOIN vu3 ON vu1.a = vu3.a) j(p, q);
CREATE VIEW vw63 AS SELECT j.p FROM (vu1 JOIN vud ON vu1.a = vud.c) j(p, q, r, s);
CREATE VIEW vw64 AS SELECT 1 AS one FROM (vu1 JOIN vu3 ON vu1.a = vu3.a) j;
CREATE VIEW vw65 AS SELECT k.p FROM ((vu1 JOIN vu3 ON vu1.a = vu3.a) j(p, q, r, s) JOIN vud ON j.s = vud.c) k(p);
CREATE VIEW vw66 AS SELECT k.a FROM ((vu1 JOIN vu3 USING (a)) JOIN vud ON vu1.d = vud.c AND vu3.d = vud.e) k;
CREATE VIEW vw67 AS SELECT k.a FROM ((vu1 JOIN vu3 USING (a) AS u) JOIN vud ON u.a = vud.c) k;
CREATE VIEW vw68 AS SELECT k.x, vud.e FROM (vu1 FULL JOIN vu3 ON vu1.a = vu3.a) k(x) LEFT JOIN vud ON k.x = vud.c;
SELECT pg_get_viewdef('vw62'::regclass);
SELECT pg_get_viewdef('vw63'::regclass);
SELECT pg_get_viewdef('vw64'::regclass);
SELECT pg_get_viewdef('vw65'::regclass);
SELECT pg_get_viewdef('vw66'::regclass);
SELECT pg_get_viewdef('vw67'::regclass);
SELECT pg_get_viewdef('vw68'::regclass);
DROP VIEW vw62, vw63, vw64, vw65, vw66, vw67, vw68;
-- Join conditions are analysed before the output list, as when the query runs.
CREATE VIEW vwe AS SELECT k.a FROM (vu1 FULL JOIN vu3 ON vu1.a = vu3.a) k(a) LEFT JOIN vud ON k.a = vud.c;
CREATE VIEW vwe AS SELECT a FROM vu1 JOIN vu3 ON a = 1;
CREATE TABLE vue AS SELECT a FROM vu1 JOIN vu3 ON a = 1;
PREPARE vup AS SELECT zz FROM vu1 JOIN vu3 ON yy = 1;
DROP TABLE vu1, vu2, vu3, vu4, vub, vuc, vud, vux, vul, vum;
