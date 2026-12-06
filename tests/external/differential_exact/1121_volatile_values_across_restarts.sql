-- A statement that runs again for a PL/pgSQL call (a CHECK constraint, a
-- select list, an argument) keeps the volatile values it computed before:
-- each is computed once, from the generator state PostgreSQL computes it
-- from, so random() after setseed gives PostgreSQL's values.
CREATE FUNCTION k(i bigint) RETURNS bigint LANGUAGE plpgsql IMMUTABLE
  AS $$ BEGIN RAISE NOTICE 'k(%)', i; RETURN i; END $$;
CREATE FUNCTION ck(i int) RETURNS bool LANGUAGE plpgsql IMMUTABLE
  AS $$ BEGIN RAISE NOTICE 'ck(%)', i; RETURN i > 0; END $$;
CREATE TABLE v (a int CHECK (ck(a)), d float DEFAULT random());
SELECT setseed(0.25);
INSERT INTO v (a) VALUES (1);
INSERT INTO v (a) VALUES (2), (3);
INSERT INTO v (a) SELECT g FROM generate_series(4, 5) g;
INSERT INTO v VALUES (6, random()), (7, random());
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
