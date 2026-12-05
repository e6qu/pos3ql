-- A $n above a routine's parameters fails parse analysis with 42P02: a SQL
-- function's at CREATE, BEGIN ATOMIC bodies and PL/pgSQL statements.
CREATE FUNCTION g1(integer) RETURNS integer LANGUAGE sql AS 'SELECT $1 + $2';
CREATE FUNCTION g2(integer) RETURNS integer LANGUAGE sql BEGIN ATOMIC SELECT $2; END;
CREATE FUNCTION g3(a integer, b integer) RETURNS integer LANGUAGE sql BEGIN ATOMIC SELECT a + $3; END;
CREATE PROCEDURE g4(integer) LANGUAGE sql AS 'SELECT 1 WHERE $5 > 0';
CREATE FUNCTION g5() RETURNS integer LANGUAGE sql AS 'SELECT 1; SELECT $1';
CREATE FUNCTION g6(integer) RETURNS SETOF integer LANGUAGE sql AS 'SELECT g FROM generate_series(1, $2) g';
SELECT proname FROM pg_proc WHERE proname ~ '^g[0-9]$' ORDER BY 1;
SET check_function_bodies = off;
CREATE FUNCTION i2(integer) RETURNS SETOF integer LANGUAGE sql AS 'SELECT $2';
RESET check_function_bodies;
SELECT * FROM i2(1);
CREATE TABLE pt (a integer);
INSERT INTO pt VALUES (1);
CREATE FUNCTION l1(integer) RETURNS void LANGUAGE plpgsql AS $$BEGIN UPDATE pt SET a = $3; END$$;
SELECT l1(1);
CREATE FUNCTION l2(integer) RETURNS integer LANGUAGE plpgsql AS $$BEGIN RETURN $2; END$$;
SELECT l2(1);
CREATE FUNCTION l3(integer) RETURNS integer LANGUAGE plpgsql AS $$
DECLARE x integer;
BEGIN
  x := $1 + $4;
  RETURN x;
END$$;
SELECT l3(1);
CREATE FUNCTION l4(integer) RETURNS void LANGUAGE plpgsql AS $$BEGIN PERFORM a FROM pt WHERE a = $2; END$$;
SELECT l4(1);
CREATE FUNCTION l5(integer) RETURNS SETOF integer LANGUAGE plpgsql AS $$BEGIN RETURN QUERY SELECT a FROM pt WHERE a > $2; END$$;
SELECT * FROM l5(1);
DO $$BEGIN PERFORM $1; END$$;
CREATE PROCEDURE cp(x integer) LANGUAGE plpgsql AS $$BEGIN END$$;
DO $$BEGIN CALL cp((SELECT nope FROM pg_class LIMIT 1)); END$$;
DO $$BEGIN CALL cp((SELECT 1/0)); END$$;
DO $$BEGIN CALL cp((SELECT a FROM pt)); END$$;
CREATE FUNCTION l6() RETURNS void LANGUAGE plpgsql AS $$BEGIN CALL cp(1 + (SELECT 1)); END$$;
SELECT l6();
SELECT a FROM pt ORDER BY a;
