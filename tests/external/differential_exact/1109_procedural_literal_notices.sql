-- Notices a PL/pgSQL statement's literals raise: assignments (subscripted
-- targets too), declarations, SELECT INTO, a function's RETURN value
-- conversion and dynamic SQL.
\set SHOW_CONTEXT always
DO $$ DECLARE v int; BEGIN v := 'x'; END $$;
DO $$ DECLARE v tsquery; BEGIN v := ''; END $$;
DO $$ DECLARE v tsquery := ''; BEGIN END $$;
DO $$ DECLARE v tsquery; BEGIN v := ''::tsquery; END $$;
DO $$ DECLARE v tsquery; BEGIN SELECT '' INTO v; END $$;
DO $$ DECLARE v tsquery; BEGIN v := (SELECT ''); END $$;
DO $$ DECLARE v tsquery[]; BEGIN v[1] := ''; END $$;
DO $$ BEGIN PERFORM ''::tsquery; END $$;
CREATE FUNCTION g() RETURNS tsquery LANGUAGE plpgsql AS $$ BEGIN RETURN ''; END $$;
SELECT g();
DO $$ BEGIN EXECUTE 'SELECT ''''::tsquery'; END $$;
CREATE FUNCTION pf() RETURNS void LANGUAGE plpgsql AS $$ BEGIN PERFORM 'x'::int, ''::tsquery; END $$;
SELECT pf();
CREATE FUNCTION pg() RETURNS void LANGUAGE plpgsql AS $$ BEGIN PERFORM ''::tsquery; RAISE NOTICE 'after'; END $$;
SELECT pg();
