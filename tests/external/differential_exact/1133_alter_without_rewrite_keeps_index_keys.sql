-- An ALTER TABLE PostgreSQL does not rewrite computes no index key: adding a
-- column with a constant default, dropping a column, a binary-coercible
-- retype, NOT NULL and CHECK validation leave every index as it is, so a key
-- function that now fails is not called, also after the transaction updated
-- a row. A rewrite (a volatile or checked default, a stored generated
-- column, a retype that changes values, a persistence change) builds every
-- index again in OID order and fails at the first failing one; the table
-- stays as it was. A binary-coercible retype builds again only the
-- expression and partial indexes over the retyped column. The key functions
-- are SECURITY DEFINER, which PostgreSQL never inlines into the index
-- expressions it caches, so each replacement takes effect at once.
CREATE FUNCTION ka(v int) RETURNS int LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT v $$;
CREATE FUNCTION kb(v int) RETURNS int LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT v $$;
CREATE FUNCTION kt(v text) RETURNS text LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT v $$;
CREATE FUNCTION kp(v int) RETURNS boolean LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT v > 0 $$;
CREATE DOMAIN plain_int AS int;
CREATE DOMAIN checked_int AS int CHECK (VALUE > 0);
CREATE TABLE t (id int, a int, b int, c varchar(10), w text, z int, p int);
INSERT INTO t VALUES (1, 1, 10, 'x', 'p', 1, 1), (2, 2, 20, 'y', 'q', 2, 2),
  (3, 3, 30, 'z', 'r', 3, 3);
CREATE INDEX t_b ON t (kb(b));
CREATE INDEX t_a ON t (ka(a));
CREATE UNIQUE INDEX t_id ON t (id);
CREATE OR REPLACE FUNCTION ka(v int) RETURNS int LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT v / (v - v) $$;
CREATE OR REPLACE FUNCTION kb(v int) RETURNS int LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT ('b' || repeat('', v))::int $$;

-- No rewrite: no key is computed, so nothing fails.
ALTER TABLE t ADD COLUMN d int DEFAULT 5;
ALTER TABLE t ADD COLUMN e int;
ALTER TABLE t ADD COLUMN f plain_int DEFAULT 7;
ALTER TABLE t ADD COLUMN g int GENERATED ALWAYS AS (a * 2) VIRTUAL;
ALTER TABLE t DROP COLUMN z;
ALTER TABLE t ALTER COLUMN w TYPE varchar;
ALTER TABLE t ALTER COLUMN w TYPE text;
ALTER TABLE t ALTER COLUMN c TYPE varchar(20);
ALTER TABLE t ALTER COLUMN e TYPE plain_int;
ALTER TABLE t ALTER COLUMN p TYPE int USING p;
ALTER TABLE t ALTER COLUMN a SET NOT NULL;
ALTER TABLE t ALTER COLUMN a DROP NOT NULL;
ALTER TABLE t ALTER COLUMN d SET DEFAULT 6;
ALTER TABLE t ADD CONSTRAINT t_a_positive CHECK (a > 0);
ALTER TABLE t ADD CONSTRAINT t_id_key UNIQUE (id);
ALTER TABLE t RENAME COLUMN d TO dd;
ALTER TABLE t ADD COLUMN h int DEFAULT 1, DROP COLUMN e, ALTER COLUMN b SET NOT NULL;
BEGIN;
ALTER TABLE t ADD COLUMN i int DEFAULT 2;
ALTER TABLE t DROP COLUMN i;
CREATE OR REPLACE FUNCTION ka(v int) RETURNS int LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT v $$;
CREATE OR REPLACE FUNCTION kb(v int) RETURNS int LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT v $$;
UPDATE t SET dd = dd + 1 WHERE id = 1;
CREATE OR REPLACE FUNCTION ka(v int) RETURNS int LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT v / (v - v) $$;
CREATE OR REPLACE FUNCTION kb(v int) RETURNS int LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT ('b' || repeat('', v))::int $$;
ALTER TABLE t ADD COLUMN j text DEFAULT 'j';
COMMIT;
SELECT id, a, b, c, w, p, dd, f, g, h, j FROM t ORDER BY id;

-- A rewrite computes every key; the index with the older OID fails first.
ALTER TABLE t ADD COLUMN k float8 DEFAULT random();
ALTER TABLE t ADD COLUMN k checked_int;
ALTER TABLE t ADD COLUMN k int GENERATED ALWAYS AS (a + 1) STORED;
ALTER TABLE t ADD COLUMN k int GENERATED ALWAYS AS IDENTITY;
ALTER TABLE t ADD COLUMN k serial;
ALTER TABLE t ALTER COLUMN p TYPE bigint;
ALTER TABLE t ALTER COLUMN p TYPE int USING p + 0;
ALTER TABLE t ALTER COLUMN p TYPE checked_int;
ALTER TABLE t ALTER COLUMN c TYPE varchar(5);
ALTER TABLE t ALTER COLUMN w TYPE varchar(20);
ALTER TABLE t SET UNLOGGED;
ALTER TABLE t ADD COLUMN k int DEFAULT 1, ALTER COLUMN p TYPE bigint;
SELECT count(*) FROM pg_attribute WHERE attrelid = 't'::regclass AND attname = 'k';
SELECT relpersistence FROM pg_class WHERE relname = 't';

-- With the older index's key working, the next one in OID order fails.
CREATE OR REPLACE FUNCTION kb(v int) RETURNS int LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT v $$;
ALTER TABLE t ADD COLUMN k float8 DEFAULT random();
DROP INDEX t_a;
ALTER TABLE t ADD COLUMN k float8 DEFAULT random();
ALTER TABLE t SET UNLOGGED;
ALTER TABLE t SET LOGGED;
SELECT relpersistence FROM pg_class WHERE relname = 't';

-- A binary-coercible retype builds again only the expression and partial
-- indexes over the retyped column: their keys and predicates fail.
CREATE TABLE r (id int, c varchar(10), b int, n int);
INSERT INTO r VALUES (1, 'x', 1, 1), (2, 'y', 2, 2);
CREATE INDEX r_n ON r (n);
CREATE INDEX r_c ON r (kt(c));
CREATE INDEX r_p ON r (id) WHERE kp(b);
CREATE OR REPLACE FUNCTION kt(v text) RETURNS text LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT (v || 't')::int::text $$;
CREATE OR REPLACE FUNCTION kp(v int) RETURNS boolean LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT (v::text || 'p')::int > 0 $$;
ALTER TABLE r ALTER COLUMN c TYPE varchar(20);
ALTER TABLE r ALTER COLUMN c TYPE text;
ALTER TABLE r ALTER COLUMN b TYPE plain_int;
ALTER TABLE r ALTER COLUMN n TYPE plain_int;
ALTER TABLE r ADD COLUMN m int DEFAULT 0, DROP COLUMN n;
SELECT id, c, b, m FROM r ORDER BY id;

-- Indexes kept through those ALTERs still find every row, the unique ones
-- still refuse duplicates, and later writes maintain them.
CREATE OR REPLACE FUNCTION ka(v int) RETURNS int LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT v $$;
CREATE INDEX t_a ON t (ka(a));
SET enable_seqscan = off;
SELECT id FROM t WHERE kb(b) = 20;
SELECT id FROM t WHERE id = 3;
INSERT INTO t (id, a, b, c, w, p) VALUES (3, 4, 40, 'v', 's', 4);
INSERT INTO t (id, a, b, c, w, p) VALUES (4, 4, 40, 'v', 's', 4);
UPDATE t SET b = 50 WHERE id = 4;
SELECT id FROM t WHERE kb(b) = 50;
SELECT id FROM t WHERE kb(b) = 40;
DELETE FROM t WHERE id = 2;
SELECT id FROM t WHERE kb(b) = 20;
SELECT id FROM t WHERE c = 'z';
SELECT id FROM t WHERE ka(a) = 1;
RESET enable_seqscan;

-- The unique keys of rows the transaction already wrote stay as they are.
CREATE TABLE u (a int, b int);
INSERT INTO u VALUES (1, 10), (2, 20), (3, 30);
CREATE UNIQUE INDEX u_a ON u (ka(a));
BEGIN;
ALTER TABLE u ADD COLUMN c int DEFAULT 1;
UPDATE u SET b = 25 WHERE a = 2;
CREATE OR REPLACE FUNCTION ka(v int) RETURNS int LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT v / (v - v) $$;
ALTER TABLE u DROP COLUMN c, ALTER COLUMN b SET NOT NULL;
ALTER TABLE u ADD COLUMN d int DEFAULT 2;
COMMIT;
CREATE OR REPLACE FUNCTION ka(v int) RETURNS int LANGUAGE sql IMMUTABLE SECURITY DEFINER
  AS $$ SELECT v $$;
INSERT INTO u VALUES (2, 50);
SELECT a, b FROM u ORDER BY a;

-- A rewrite computes each key once per row, index by index in OID order.
CREATE SEQUENCE calls;
CREATE FUNCTION counted(v int) RETURNS int LANGUAGE sql IMMUTABLE
  AS $$ SELECT v + 0 * nextval('public.calls')::int $$;
CREATE TABLE q (a int, b int, z int);
INSERT INTO q VALUES (1, 1, 1), (2, 2, 2), (3, 3, 3);
CREATE INDEX q_a ON q (counted(a));
SELECT setval('calls', 100);
ALTER TABLE q ADD COLUMN c int DEFAULT 5, DROP COLUMN z, ALTER COLUMN b SET NOT NULL;
SELECT last_value FROM calls;
ALTER TABLE q ADD COLUMN d float8 DEFAULT random();
SELECT last_value FROM calls;
ALTER TABLE q ALTER COLUMN b TYPE bigint;
SELECT last_value FROM calls;
BEGIN;
ALTER TABLE q ADD COLUMN e int GENERATED ALWAYS AS (a * 2) STORED;
SELECT last_value FROM calls;
ROLLBACK;
SELECT last_value FROM calls;
SELECT a, b, c FROM q ORDER BY a;
