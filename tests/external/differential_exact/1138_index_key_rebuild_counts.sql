-- PostgreSQL forms each index's key once per row it stores or builds
-- (`FormIndexDatum`), and a partial index's predicate once per row it tests.
-- A key function that calls nextval() shows each computation: pos3ql
-- computes keys again (a build's later passes, its value bindings,
-- recovery), and those computations change no sequence.
CREATE SEQUENCE sa;
CREATE SEQUENCE sb;
CREATE SEQUENCE sp;
CREATE FUNCTION ca(v int) RETURNS int LANGUAGE sql IMMUTABLE
  AS $$ SELECT v + 0 * nextval('public.sa')::int $$;
CREATE FUNCTION cb(v int) RETURNS int LANGUAGE sql IMMUTABLE
  AS $$ SELECT v + 0 * nextval('public.sb')::int $$;
CREATE FUNCTION cp(v int) RETURNS boolean LANGUAGE sql IMMUTABLE
  AS $$ SELECT v + 0 * nextval('public.sp')::int > 1 $$;
CREATE VIEW calls AS SELECT
  (SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM sa) AS a,
  (SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM sb) AS b,
  (SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM sp) AS p;
CREATE TABLE q (a int, b int, c int);
INSERT INTO q VALUES (1, 1, 1), (2, 2, 2), (3, 3, 3);

-- A build computes each key once per row; a partial index tests its
-- predicate on every row and computes the key of each it admits.
CREATE INDEX q_a ON q (ca(a));
SELECT * FROM calls;
CREATE INDEX q_b ON q (cb(b)) WHERE cp(a);
SELECT * FROM calls;
CREATE UNIQUE INDEX q_ua ON q (ca(a));
SELECT * FROM calls;
CREATE INDEX q_c ON q (c);
SELECT * FROM calls;

-- Each rebuild builds every index it names once.
REINDEX INDEX q_a;
SELECT * FROM calls;
REINDEX INDEX q_b;
SELECT * FROM calls;
REINDEX INDEX q_ua;
SELECT * FROM calls;
REINDEX TABLE q;
SELECT * FROM calls;
REINDEX INDEX CONCURRENTLY q_ua;
SELECT * FROM calls;
VACUUM FULL q;
SELECT * FROM calls;
CLUSTER q USING q_c;
SELECT * FROM calls;
CLUSTER q;
SELECT * FROM calls;
ALTER TABLE q SET UNLOGGED;
SELECT * FROM calls;
ALTER TABLE q SET LOGGED;
SELECT * FROM calls;

-- A rewrite rebuilds every index; an ALTER PostgreSQL does not rewrite
-- computes no key.
ALTER TABLE q ADD COLUMN d float8 DEFAULT random();
SELECT * FROM calls;
ALTER TABLE q ADD COLUMN e int DEFAULT 5, DROP COLUMN d;
SELECT * FROM calls;

-- A written row forms each index's key once; an UPDATE of an indexed
-- column forms the new row's keys, and a DELETE none.
INSERT INTO q (a, b, c) VALUES (4, 4, 4);
SELECT * FROM calls;
UPDATE q SET b = 5 WHERE a = 4;
SELECT * FROM calls;
UPDATE q SET a = 0, b = 6 WHERE a = 4;
SELECT * FROM calls;
DELETE FROM q WHERE a = 0;
SELECT * FROM calls;
BEGIN;
INSERT INTO q (a, b, c) VALUES (6, 6, 6);
SELECT * FROM calls;
ALTER TABLE q ADD COLUMN f int DEFAULT 1;
SELECT * FROM calls;
COMMIT;
SELECT * FROM calls;
SELECT a, b, c, e, f FROM q ORDER BY a;

-- ON CONFLICT forms an arbiter's key to search it, and the key of the row
-- it finds; storing the row forms the keys again. Each UPDATE here changes
-- an indexed column, so PostgreSQL forms the new row's keys.
INSERT INTO q (a, b, c) VALUES (7, 7, 7) ON CONFLICT (ca(a)) DO NOTHING;
SELECT * FROM calls;
INSERT INTO q (a, b, c) VALUES (7, 8, 8) ON CONFLICT (ca(a)) DO NOTHING;
SELECT * FROM calls;
INSERT INTO q (a, b, c) VALUES (7, 8, 8) ON CONFLICT (ca(a)) DO UPDATE SET b = 9;
SELECT * FROM calls;
INSERT INTO q (a, b, c) VALUES (8, 8, 8) ON CONFLICT DO NOTHING;
SELECT * FROM calls;
INSERT INTO q (a, b, c) VALUES (8, 9, 9) ON CONFLICT DO NOTHING;
SELECT * FROM calls;
INSERT INTO q (a, b, c) VALUES (8, 9, 9);
SELECT * FROM calls;
SELECT a, b, c FROM q WHERE a > 6 ORDER BY a;

-- An exclusion constraint's build forms its keys, then checks the built
-- index forming them again; VACUUM FULL does not check it.
CREATE TABLE e (a int, b int);
INSERT INTO e VALUES (1, 1), (2, 2), (3, 3);
SELECT setval('sa', 100), setval('sp', 100);
ALTER TABLE e ADD CONSTRAINT e_x EXCLUDE USING btree (ca(a) WITH =) WHERE (cp(b));
SELECT * FROM calls;
INSERT INTO e VALUES (4, 4);
SELECT * FROM calls;
INSERT INTO e VALUES (5, 0);
SELECT * FROM calls;
UPDATE e SET a = 6 WHERE a = 4;
SELECT * FROM calls;
REINDEX TABLE e;
SELECT * FROM calls;
VACUUM FULL e;
SELECT * FROM calls;
CREATE UNIQUE INDEX e_u ON e (ca(b));
SELECT * FROM calls;
DROP TABLE e;
DROP TABLE q;
DROP VIEW calls;
DROP FUNCTION ca(int), cb(int), cp(int);
DROP SEQUENCE sa, sb, sp;
