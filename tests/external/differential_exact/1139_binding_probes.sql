-- Exclusion constraints over expressions or with a predicate, and NULL keys
-- of NULLS NOT DISTINCT unique indexes, find conflicting rows as
-- PostgreSQL's index does: a written row forms its key once, and the key of
-- each conflicting row the probe finds once. A key function that calls
-- nextval() shows each computation.
CREATE SEQUENCE sa;
CREATE SEQUENCE sp;
CREATE FUNCTION ca(v int) RETURNS int LANGUAGE sql IMMUTABLE
  AS $$ SELECT v % 100 + 0 * nextval('public.sa')::int $$;
CREATE FUNCTION cp(v int) RETURNS boolean LANGUAGE sql IMMUTABLE
  AS $$ SELECT v + 0 * nextval('public.sp')::int > 0 $$;
CREATE FUNCTION cr(v int, w int) RETURNS int4range LANGUAGE sql IMMUTABLE
  AS $$ SELECT int4range(v, w + 0 * nextval('public.sa')::int) $$;
CREATE VIEW calls AS SELECT
  (SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM sa) AS a,
  (SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM sp) AS p;

-- A btree exclusion constraint over an expression, with a predicate.
CREATE TABLE e (a int, b int);
INSERT INTO e SELECT g, g FROM generate_series(1, 20) g;
ALTER TABLE e ADD CONSTRAINT e_x EXCLUDE USING btree (ca(a) WITH =) WHERE (cp(b));
SELECT setval('sa', 100), setval('sp', 100);
INSERT INTO e VALUES (30, 30);
SELECT * FROM calls;
INSERT INTO e VALUES (105, 5);
SELECT * FROM calls;
INSERT INTO e VALUES (105, 0), (205, -1);
SELECT * FROM calls;
INSERT INTO e VALUES (31, 1), (131, 1);
SELECT * FROM calls;
INSERT INTO e VALUES (31, 31) ON CONFLICT ON CONSTRAINT e_x DO NOTHING;
SELECT * FROM calls;
INSERT INTO e VALUES (131, 31) ON CONFLICT ON CONSTRAINT e_x DO NOTHING;
SELECT * FROM calls;
INSERT INTO e VALUES (132, 32) ON CONFLICT DO NOTHING;
SELECT * FROM calls;
UPDATE e SET a = 33 WHERE a = 132;
SELECT * FROM calls;
UPDATE e SET a = 107 WHERE a = 33;
SELECT * FROM calls;
UPDATE e SET b = 1 WHERE a = 105;
SELECT * FROM calls;
UPDATE e SET b = 7 WHERE a = 205;
SELECT * FROM calls;
SELECT a, b FROM e WHERE a > 20 ORDER BY a, b;

-- A gist exclusion constraint: an expression equality element and an
-- overlapping range.
CREATE TABLE g (r int, lo int, hi int);
INSERT INTO g SELECT x % 4, x * 10, x * 10 + 5 FROM generate_series(1, 20) x;
SELECT setval('sa', 200), setval('sp', 200);
ALTER TABLE g ADD CONSTRAINT g_x EXCLUDE USING gist
  (int4range(r, r, '[]') WITH =, cr(lo, hi) WITH &&) WHERE (cp(r - 1));
SELECT * FROM calls;
INSERT INTO g VALUES (2, 1000, 1010);
SELECT * FROM calls;
INSERT INTO g VALUES (2, 1005, 1020);
SELECT * FROM calls;
INSERT INTO g VALUES (3, 1005, 1020), (3, 1020, 1030);
SELECT * FROM calls;
INSERT INTO g VALUES (1, 1005, 1020), (1, 1005, 1020);
SELECT * FROM calls;
INSERT INTO g VALUES (3, 1008, 1030), (3, 1006, 1007);
SELECT * FROM calls;
INSERT INTO g VALUES (2, 1008, 1030) ON CONFLICT DO NOTHING;
SELECT * FROM calls;
INSERT INTO g VALUES (NULL, 1000, 1010), (2, NULL, NULL);
SELECT * FROM calls;
SELECT r, lo, hi FROM g WHERE lo >= 1000 OR lo IS NULL ORDER BY r, lo;

-- NULLS NOT DISTINCT unique keys: a table constraint, and a partial
-- expression index over two columns.
CREATE TABLE n (a int, b int, c int, UNIQUE NULLS NOT DISTINCT (a, b));
INSERT INTO n SELECT g, CASE WHEN g <> 7 THEN g END, g FROM generate_series(1, 10) g;
CREATE UNIQUE INDEX n_cb ON n (ca(c), b) NULLS NOT DISTINCT WHERE cp(a);
SELECT setval('sa', 300), setval('sp', 300);
INSERT INTO n VALUES (7, NULL, 70);
INSERT INTO n VALUES (8, NULL, 70);
SELECT * FROM calls;
INSERT INTO n VALUES (9, NULL, 107);
SELECT * FROM calls;
INSERT INTO n VALUES (-9, NULL, 107);
SELECT * FROM calls;
INSERT INTO n VALUES (NULL, NULL, 50), (NULL, NULL, 51);
SELECT * FROM calls;
INSERT INTO n VALUES (11, NULL, 111), (12, NULL, 211);
SELECT * FROM calls;
INSERT INTO n VALUES (7, NULL, 99) ON CONFLICT (a, b) DO UPDATE SET c = 77;
SELECT * FROM calls;
INSERT INTO n VALUES (13, NULL, 270) ON CONFLICT (ca(c), b) WHERE cp(a) DO NOTHING;
SELECT * FROM calls;
INSERT INTO n VALUES (13, NULL, 270) ON CONFLICT (ca(c), b) WHERE cp(a)
  DO UPDATE SET a = 14, b = 14;
SELECT * FROM calls;
UPDATE n SET b = NULL WHERE a = 14;
SELECT * FROM calls;
SELECT a, b, c FROM n WHERE b IS NULL OR a > 10 ORDER BY a, c;

-- Deferrable constraints check their keys at commit.
CREATE TABLE d (a int, b int,
  CONSTRAINT d_x EXCLUDE USING btree (ca(a) WITH =) DEFERRABLE INITIALLY DEFERRED,
  CONSTRAINT d_u UNIQUE NULLS NOT DISTINCT (b) DEFERRABLE INITIALLY DEFERRED);
INSERT INTO d VALUES (1, NULL), (2, 2);
SELECT setval('sa', 400);
BEGIN;
INSERT INTO d VALUES (101, 3), (3, NULL);
SELECT * FROM calls;
UPDATE d SET a = 4 WHERE a = 101;
UPDATE d SET b = 5 WHERE a = 3;
COMMIT;
SELECT * FROM calls;
BEGIN;
INSERT INTO d VALUES (102, 6);
COMMIT;
SELECT * FROM calls;
BEGIN;
INSERT INTO d VALUES (6, NULL);
COMMIT;
SELECT a, b FROM d ORDER BY a;
DROP TABLE d, n, g, e;
DROP VIEW calls;
DROP FUNCTION ca(int), cp(int), cr(int, int);
DROP SEQUENCE sa, sp;
