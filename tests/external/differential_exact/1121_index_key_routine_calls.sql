-- PL/pgSQL index keys and predicates run once per row and index, in
-- PostgreSQL's order: INSERT and COPY per row, each index in OID order;
-- CREATE INDEX, REINDEX, VACUUM FULL, CLUSTER and ALTER TABLE rewrites index
-- by index, a partial index's predicate before its key.
CREATE FUNCTION k(i bigint) RETURNS bigint LANGUAGE plpgsql IMMUTABLE
  AS $$ BEGIN RAISE NOTICE 'k(%)', i; RETURN i; END $$;
CREATE FUNCTION p(i bigint) RETURNS bool LANGUAGE plpgsql IMMUTABLE
  AS $$ BEGIN RAISE NOTICE 'p(%)', i; RETURN i > 1; END $$;
CREATE FUNCTION g(i bigint) RETURNS bigint LANGUAGE plpgsql IMMUTABLE
  AS $$ BEGIN RAISE NOTICE 'g(%)', i; RETURN i; END $$;
CREATE FUNCTION kn(i bigint) RETURNS bigint LANGUAGE plpgsql IMMUTABLE
  AS $$ BEGIN RAISE NOTICE 'kn(%)', i; RETURN public.g(i) + 1; END $$;
CREATE FUNCTION k4(i int) RETURNS int LANGUAGE plpgsql IMMUTABLE
  AS $$ BEGIN RAISE NOTICE 'k4(%)', i; RETURN i; END $$;
CREATE TABLE t (a int, b int, c int);
INSERT INTO t VALUES (1, 1, 1), (2, 2, 2), (3, 3, 3);
CREATE INDEX ti ON t (k(a));
CREATE UNIQUE INDEX tu ON t (k(b));
CREATE INDEX tp ON t (k(c + 100)) WHERE p(c);
INSERT INTO t VALUES (4, 4, 4);
INSERT INTO t VALUES (5, 5, 0), (6, 6, 6);
UPDATE t SET a = 7 WHERE a = 6;
COPY t FROM stdin;
8	8	8
\.
REINDEX INDEX tp;
REINDEX TABLE t;
VACUUM FULL t;
ALTER TABLE t ALTER COLUMN c TYPE bigint;
ALTER TABLE t ALTER COLUMN a TYPE bigint USING a + 0;
CREATE INDEX t4 ON t (k4(b));
ALTER TABLE t ALTER COLUMN b TYPE bigint;
DROP INDEX t4;
-- A later index can take an earlier one's place in pos3ql's catalog; keys
-- still run in OID order.
DROP INDEX tu;
CREATE UNIQUE INDEX tv ON t (k(b + 10));
INSERT INTO t VALUES (9, 9, 9);
CREATE INDEX ta ON t (a);
CLUSTER t USING ta;
-- Nested routine calls and an engine-calling predicate.
CREATE TABLE n (a int, b int);
INSERT INTO n VALUES (1, 1), (2, 2), (3, 3);
CREATE INDEX tn ON n (kn(a)) WHERE p(b);
INSERT INTO n VALUES (4, 4), (0, 0);
REINDEX TABLE n;
SELECT a, b, c FROM t ORDER BY a;
-- A key's restart keeps the row's volatile values: each is computed once,
-- from the same generator state.
CREATE TABLE v (a int, d float DEFAULT random());
CREATE INDEX vi ON v (k(a));
SELECT setseed(0.25);
INSERT INTO v (a) VALUES (1);
INSERT INTO v (a) VALUES (2), (3);
INSERT INTO v (a) SELECT g FROM generate_series(4, 5) g;
CREATE INDEX vd ON v (k((d * 1000)::bigint % 7));
INSERT INTO v (a) VALUES (6), (7);
SELECT a, d FROM v ORDER BY a;
CREATE TABLE w (a int, d float);
SELECT setseed(0.5);
INSERT INTO w SELECT k(g), random() FROM generate_series(1, 3) g;
SELECT a, d FROM w ORDER BY a;
-- A volatile value computed beside a PL/pgSQL call is kept the same way.
CREATE FUNCTION f(i int) RETURNS int LANGUAGE plpgsql VOLATILE AS $$
BEGIN RAISE NOTICE 'f(%)', i; RETURN i; END $$;
SELECT setseed(0.5);
SELECT f(a), random() FROM w ORDER BY a;
SELECT setseed(0.5);
CREATE TABLE c AS SELECT a, random() r, f(a) FROM w ORDER BY a;
SELECT * FROM c ORDER BY a;
-- A replayed argument skips the values its function body kept.
CREATE FUNCTION fd(i float) RETURNS float LANGUAGE plpgsql VOLATILE AS $$
BEGIN RETURN i; END $$;
CREATE FUNCTION g() RETURNS float LANGUAGE sql VOLATILE AS $$ SELECT random() $$;
SELECT setseed(0.5);
SELECT a, random() r, fd(g()) FROM w ORDER BY a;
