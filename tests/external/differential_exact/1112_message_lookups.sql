-- REINDEX INDEX looks its name up as any relation; regclass literal
-- arguments, CONSTANT assignments, lexer-folded names, prepared assignments,
-- rules created inside routines, PL/pgSQL labels against row variables and
-- SQL function bodies whose earlier statements are utilities.
CREATE TABLE t (a int, b int);
CREATE SCHEMA s;
REINDEX INDEX nope;
REINDEX INDEX s.nope;
REINDEX INDEX t;
REINDEX INDEX nos.nope;
CREATE VIEW v AS SELECT 1;
REINDEX INDEX v;
SELECT nextval('nope');
SELECT 1 + nextval('nope');
SELECT currval('public.nope');
DO $$ DECLARE c CONSTANT int := 1; BEGIN c := 2; END $$;
DO $$ DECLARE c CONSTANT int := 1; BEGIN c = 2; END $$;
SELECT "NoSuchCol" FROM (SELECT 1 AS a) s;
SELECT NoSuchCol FROM (SELECT 1 AS a) s;
SELECT FOO.a FROM (SELECT 1 AS a) s;
CREATE TABLE t1 (c int, d text);
CREATE TABLE tc (c t1);
PREPARE p(t1) AS UPDATE tc SET c = $1;
PREPARE p2(int) AS UPDATE tc SET c = $1;
PREPARE p3(text) AS INSERT INTO tc VALUES ($1);
SELECT nope.x FROM (SELECT 1 AS a) s WHERE EXISTS (SELECT 1 FROM t1 nope);
SELECT nope.x FROM (SELECT 1 AS a) nope2 WHERE EXISTS (SELECT 1 FROM t1 nope);
CREATE TABLE r1 (a int);
CREATE TABLE r2 (a int);
CREATE FUNCTION mkrule() RETURNS void LANGUAGE plpgsql AS $$ BEGIN CREATE RULE rr AS ON UPDATE TO r1 DO ALSO INSERT INTO r2 VALUES (old.nope); END $$;
SELECT mkrule();
CREATE RULE rr2 AS ON UPDATE TO r1 DO ALSO INSERT INTO r2 VALUES (old.nope);
CREATE FUNCTION sf() RETURNS int LANGUAGE sql AS $$ CREATE TEMP TABLE IF NOT EXISTS z (a int); SELECT 'x' $$;
CREATE FUNCTION sf2() RETURNS int LANGUAGE sql AS $$ SET LOCAL work_mem = '64kB'; SELECT 'x'::text $$;
CREATE FUNCTION sf3() RETURNS int LANGUAGE sql AS $$ SELECT 1; SELECT 'x'::text $$;
DO $$ <<b>> DECLARE b record; BEGIN SELECT 1 AS x INTO b; RAISE NOTICE '%', b.x; END $$;
DO $$ <<o>> DECLARE r record; BEGIN SELECT 1 AS x INTO r; DECLARE o record; BEGIN SELECT 2 AS x INTO o; RAISE NOTICE '%', o.x; END; END $$;
DO $$ <<o>> DECLARE x int := 1; BEGIN DECLARE o record; BEGIN SELECT 2 AS x INTO o; RAISE NOTICE '%', o.x; END; END $$;
DO $$ DECLARE o record; BEGIN SELECT 2 AS x INTO o; <<o>> DECLARE x int := 5; BEGIN RAISE NOTICE '%', o.x; END; END $$;
