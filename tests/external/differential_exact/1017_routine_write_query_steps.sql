-- An INSERT ... SELECT reading a data-modifying WITH query writes each row
-- after the query's step that returned it, in a routine body as at top
-- level: PL/pgSQL static and dynamic statements, SQL functions, procedures,
-- triggers and DO blocks. A call in the query sees the rows written before.
CREATE SCHEMA routine_steps;
SET search_path = routine_steps, public;
CREATE TABLE t (tag text, a int);
CREATE TABLE s (g int);
INSERT INTO s VALUES (1), (2), (3);
CREATE FUNCTION n() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$BEGIN RETURN (SELECT count(*) FROM t); END$$;
CREATE FUNCTION body() RETURNS void LANGUAGE plpgsql AS $$BEGIN WITH w AS (INSERT INTO t SELECT 'body_w', n() FROM s RETURNING a) INSERT INTO t SELECT 'body_main', a FROM w; END$$;
CREATE FUNCTION dyn() RETURNS void LANGUAGE plpgsql AS $$BEGIN EXECUTE 'WITH w AS (INSERT INTO t SELECT ''dyn_w'', n() FROM s RETURNING a) INSERT INTO t SELECT ''dyn_main'', a FROM w'; END$$;
CREATE FUNCTION ret() RETURNS int LANGUAGE plpgsql AS $$DECLARE r int; BEGIN WITH w AS (INSERT INTO t SELECT 'ret_w', n() FROM s RETURNING a) INSERT INTO t SELECT 'ret_main', a FROM w LIMIT 1 RETURNING a INTO r; RETURN r; END$$;
CREATE FUNCTION sqlf() RETURNS void LANGUAGE sql AS $$WITH w AS (INSERT INTO t SELECT 'sql_w', n() FROM s RETURNING a) INSERT INTO t SELECT 'sql_main', a FROM w$$;
CREATE PROCEDURE proc() LANGUAGE plpgsql AS $$BEGIN WITH w AS (INSERT INTO t SELECT 'proc_w', n() FROM s RETURNING a) INSERT INTO t SELECT 'proc_main', a FROM w; END$$;
CREATE FUNCTION trig() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN WITH w AS (INSERT INTO t SELECT 'trig_w', n() FROM s RETURNING a) INSERT INTO t SELECT 'trig_main', a FROM w; RETURN NEW; END$$;
CREATE TABLE tt (a int);
CREATE TRIGGER tt_before BEFORE INSERT ON tt FOR EACH ROW EXECUTE FUNCTION trig();
CREATE FUNCTION var(k int) RETURNS void LANGUAGE plpgsql AS $$DECLARE off int := 1000; BEGIN WITH w AS (INSERT INTO t SELECT 'var_w', n() + k FROM s RETURNING a) INSERT INTO t SELECT 'var_main', a + off FROM w; END$$;
CREATE FUNCTION sqlret() RETURNS SETOF int LANGUAGE sql AS $$WITH w AS (INSERT INTO t SELECT 'sqlret_w', n() FROM s RETURNING a) INSERT INTO t SELECT 'sqlret_main', a FROM w RETURNING a$$;
CREATE FUNCTION filtered() RETURNS bigint LANGUAGE plpgsql AS $$DECLARE c bigint; BEGIN WITH w AS (INSERT INTO t SELECT 'where_w', n() FROM s RETURNING a) INSERT INTO t SELECT 'where_main', a FROM w WHERE a % 2 = 0; GET DIAGNOSTICS c = ROW_COUNT; RETURN c; END$$;
CREATE FUNCTION dynlim() RETURNS void LANGUAGE plpgsql AS $$BEGIN EXECUTE 'WITH w AS (INSERT INTO t SELECT ''dynlim_w'', n() FROM s RETURNING a) INSERT INTO t SELECT ''dynlim_main'', a FROM w LIMIT 1'; END$$;
CREATE FUNCTION sqllim() RETURNS SETOF int LANGUAGE sql AS $$WITH w AS (INSERT INTO t SELECT 'sqllim_w', n() FROM s RETURNING a) INSERT INTO t SELECT 'sqllim_main', a FROM w LIMIT 1 RETURNING a$$;
SELECT body();
SELECT dyn();
SELECT ret();
SELECT sqlf();
CALL proc();
INSERT INTO tt VALUES (1);
DO $$BEGIN WITH w AS (INSERT INTO t SELECT 'do_w', n() FROM s RETURNING a) INSERT INTO t SELECT 'do_main', a FROM w; END$$;
WITH w AS (INSERT INTO t SELECT 'top_w', n() FROM s RETURNING a) INSERT INTO t SELECT 'top_main', a FROM w;
SELECT var(5000);
SELECT * FROM sqlret();
SELECT filtered();
SELECT dynlim();
SELECT * FROM sqllim();
WITH w AS (INSERT INTO t SELECT 'toplim_w', n() FROM s RETURNING a) INSERT INTO t SELECT 'toplim_main', a FROM w LIMIT 1;
WITH w AS (INSERT INTO t SELECT 'topret_w', n() FROM s RETURNING a) INSERT INTO t SELECT 'topret_main', a FROM w RETURNING a;
SELECT tag, a FROM t ORDER BY tag, a;
DROP SCHEMA routine_steps CASCADE;
