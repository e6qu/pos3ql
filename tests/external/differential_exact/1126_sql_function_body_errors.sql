-- An error PostgreSQL raises analysing a SQL function's body at a call is
-- positioned in the body, which it reports as the internal query, and names
-- the function in its context as PostgreSQL's callbacks choose: `during
-- startup` while the body is parsed, `statement N` while statement N is
-- prepared (after the statements before it ran) or runs, and `during
-- inlining` while the planner tries to inline the call. An IMMUTABLE
-- function called with constants runs at plan time; any other one-statement
-- quoted body is analysed while the planner inlines it; a set-returning
-- function in FROM is inlined unless it is volatile, strict or ordinal. A
-- qualified operator is looked up in its schema only.
CREATE DOMAIN posint AS int CHECK (VALUE > 0);
CREATE TABLE lk (k int, k2 int);
CREATE TABLE lk2 (k int);
CREATE TABLE t (a int);
INSERT INTO t VALUES (1);
INSERT INTO lk VALUES (1, 1);
INSERT INTO lk2 VALUES (1);
CREATE FUNCTION lkf(int) RETURNS int LANGUAGE sql AS 'SELECT $1';
CREATE FUNCTION pos(int) RETURNS int IMMUTABLE LANGUAGE sql AS $$SELECT $1::posint$$;
CREATE FUNCTION cnt(int) RETURNS bigint IMMUTABLE LANGUAGE sql AS $$SELECT count(*) FROM lk$$;
CREATE FUNCTION fn(int) RETURNS int LANGUAGE sql AS $$SELECT lkf($1)$$;
CREATE FUNCTION multi(int) RETURNS bigint LANGUAGE sql AS $$SELECT 1;
SELECT count(*) FROM lk$$;
CREATE FUNCTION stdret(int) RETURNS int LANGUAGE sql RETURN $1::posint;
CREATE FUNCTION nest(int) RETURNS bigint LANGUAGE sql AS $$SELECT public.cnt($1) + 0 FROM public.lk2$$;
CREATE FUNCTION upper_rel(int) RETURNS bigint LANGUAGE sql AS $$SELECT count(*) FROM LK$$;
CREATE FUNCTION quoted_rel(int) RETURNS bigint LANGUAGE sql AS $$SELECT count(*) FROM "lk"$$;
CREATE FUNCTION utype(int) RETURNS int LANGUAGE sql AS $$SELECT $1::PosInt$$;
CREATE FUNCTION spos(int) RETURNS int STRICT IMMUTABLE LANGUAGE sql AS $$SELECT $1::posint$$;
CREATE FUNCTION sdpos(int) RETURNS int SECURITY DEFINER LANGUAGE sql AS $$SELECT $1::posint$$;
CREATE FUNCTION vpos(int) RETURNS int LANGUAGE sql AS $$SELECT $1::posint$$;
CREATE FUNCTION pos2(int) RETURNS int LANGUAGE sql AS $$SELECT $1::posint$$;
CREATE FUNCTION nestin(int) RETURNS int LANGUAGE sql AS $$SELECT public.pos2($1)$$;
CREATE FUNCTION nestin2(int) RETURNS int LANGUAGE sql AS $$SELECT public.pos2($1) FROM public.lk2$$;
CREATE FUNCTION inner_rel(int) RETURNS bigint LANGUAGE sql AS $$SELECT count(*) FROM lk$$;
CREATE FUNCTION outer_rel(int) RETURNS bigint LANGUAGE sql AS $$SELECT 1; SELECT public.inner_rel($1)$$;
CREATE FUNCTION outer_rel1(int) RETURNS bigint LANGUAGE sql AS $$SELECT public.inner_rel($1)$$;
CREATE FUNCTION lazy(int) RETURNS bigint LANGUAGE sql AS $$SELECT 1 / ($1 - 1); SELECT count(*) FROM lk$$;
CREATE FUNCTION lazy2(int) RETURNS bigint LANGUAGE sql AS $$SELECT count(*) FROM lk; SELECT 1 / ($1 - 1)$$;
CREATE FUNCTION lazyi(int) RETURNS bigint LANGUAGE sql AS $$INSERT INTO public.lk VALUES (1/($1 - 1)); SELECT count(*) FROM lk$$;
CREATE FUNCTION srfrel(int) RETURNS SETOF int STABLE LANGUAGE sql AS $$SELECT k FROM lk$$;
CREATE FUNCTION srfrels(int) RETURNS SETOF int STABLE STRICT LANGUAGE sql AS $$SELECT k FROM lk$$;
CREATE FUNCTION srfmulti(int) RETURNS SETOF int STABLE LANGUAGE sql AS $$SELECT 1; SELECT k FROM lk$$;
CREATE FUNCTION srfdiv(int) RETURNS SETOF int STABLE LANGUAGE sql AS $$SELECT k / $1 FROM public.lk$$;
CREATE FUNCTION srfdivv(int) RETURNS SETOF int LANGUAGE sql AS $$SELECT k / $1 FROM public.lk$$;
CREATE FUNCTION divz(int) RETURNS int LANGUAGE sql AS $$SELECT 1; SELECT 1 / ($1 - 1)$$;
CREATE FUNCTION divz1(int) RETURNS int LANGUAGE sql AS $$SELECT 1 / ($1 - 1)$$;
CREATE FUNCTION divzs(int) RETURNS int LANGUAGE sql RETURN 1 / ($1 - 1);
CREATE FUNCTION divza(int) RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1; SELECT 1 / ($1 - 1); END;
CREATE FUNCTION domf(int) RETURNS int LANGUAGE sql AS $$SELECT 1; SELECT $1::posint$$;
CREATE FUNCTION nestd(int) RETURNS int LANGUAGE sql AS $$SELECT public.divz($1) + k FROM public.lk2$$;
-- A qualified operator outside pg_catalog, and an unknown schema.
SELECT 1 OPERATOR(public.+) 1;
SELECT 1 OPERATOR(pg_catalog.+) 'a'::text;
SELECT 1 OPERATOR(nosuch.+) 1;
SELECT OPERATOR(public.-) 1;
CREATE FUNCTION op(int) RETURNS int LANGUAGE sql AS $$SELECT $1 OPERATOR(public.+) 1$$;
SET check_function_bodies = off;
CREATE FUNCTION op(int) RETURNS int LANGUAGE sql AS $$SELECT $1 OPERATOR(public.+) 1$$;
CREATE FUNCTION col(int) RETURNS int LANGUAGE sql AS $$SELECT nosuch FROM public.lk$$;
CREATE FUNCTION colx(int) RETURNS int LANGUAGE sql AS $$SELECT $1 + nosuch$$;
CREATE FUNCTION op2(int) RETURNS int LANGUAGE sql AS $$SELECT $1 + 'a'::text$$;
CREATE FUNCTION amb(int) RETURNS int LANGUAGE sql AS $$SELECT k FROM public.lk, public.lk2 LIMIT 1$$;
CREATE FUNCTION multi3(int) RETURNS int LANGUAGE sql AS $$
  SELECT 1;
  SELECT 2;
  SELECT nosuch FROM public.lk$$;
CREATE FUNCTION lazy3(int) RETURNS int LANGUAGE sql AS $$SELECT 1 / ($1 - 1); SELECT nosuch FROM public.lk$$;
CREATE FUNCTION qbody(int) RETURNS int LANGUAGE sql AS 'SELECT ''x''::posint + $1';
CREATE FUNCTION synerr(int) RETURNS int LANGUAGE sql AS $$SELECT 1; SELEC 2$$;
CREATE FUNCTION synerr1(int) RETURNS int LANGUAGE sql AS $$SELEC 2$$;
CREATE FUNCTION nores(int) RETURNS int LANGUAGE sql AS $$SELECT 1; SELECT 'a'::text$$;
CREATE FUNCTION nores1(int) RETURNS int LANGUAGE sql AS $$SELECT 'a'::text$$;
RESET check_function_bodies;
-- Missing column, function, operator and an ambiguous column.
SELECT col(1);
SELECT col(a) FROM t;
SELECT colx(1);
SELECT colx(a) FROM t;
SELECT op(1);
SELECT op(a) FROM t;
SELECT op2(1);
SELECT amb(1);
SELECT amb(a) FROM t;
SELECT qbody(1);
SELECT qbody(a) FROM t;
-- A later statement is analysed once the statements before it ran.
SELECT multi3(1);
SELECT lazy3(1);
SELECT lazy3(2);
SELECT synerr(1);
SELECT synerr1(1);
SELECT nores(1);
SELECT nores1(1);
SELECT nores1(a) FROM t;
SET search_path = pg_catalog;
SELECT public.pos(1);
SELECT public.cnt(1);
SELECT public.pos(a) FROM public.t;
SELECT public.cnt(a) FROM public.t;
SELECT public.fn(1);
SELECT public.fn(a) FROM public.t;
SELECT public.multi(1);
SELECT public.stdret(1);
SELECT public.nest(1);
SELECT public.upper_rel(1);
SELECT public.quoted_rel(1);
SELECT public.utype(1);
SELECT public.utype(a) FROM public.t;
SELECT public.spos(NULL);
SELECT public.spos(1);
SELECT public.spos(a) FROM public.t;
SELECT public.sdpos(1);
SELECT public.sdpos(a) FROM public.t;
SELECT public.lazy(1);
SELECT public.lazy2(1);
SELECT public.lazyi(1);
-- Nested functions add a context line each.
SELECT public.nestin(1);
SELECT public.nestin(a) FROM public.t;
SELECT public.nestin2(1);
SELECT public.outer_rel(1);
SELECT public.outer_rel1(1);
SELECT public.outer_rel1(a) FROM public.t;
-- Set-returning functions in FROM and in the target list.
SELECT * FROM public.srfrel(1);
SELECT * FROM public.srfrels(1);
SELECT * FROM public.srfmulti(1);
SELECT * FROM public.t, public.srfrel(a);
SELECT * FROM public.srfrel(1) WITH ORDINALITY;
SELECT public.srfrel(1);
RESET search_path;
SELECT * FROM srfdiv(0);
SELECT * FROM srfdivv(0);
SELECT srfdiv(0);
-- Errors raised running the body.
SELECT divz(1);
SELECT divz(a) FROM t;
SELECT divz1(1);
SELECT divz1(a) FROM t;
SELECT divzs(1);
SELECT divzs(a) FROM t;
SELECT divza(1);
SELECT divza(a) FROM t;
SELECT domf(-1);
SELECT domf(a - 2) FROM t;
SELECT nestd(1);
SELECT nestd(a) FROM t;
-- Calls from defaults, CHECK constraints, triggers and PL/pgSQL. A quoted
-- body keeps no dependency on the domain it names, which can be dropped.
CREATE TABLE d (a int, b int DEFAULT public.vpos(-1));
INSERT INTO d (a) VALUES (1);
CREATE TABLE c (a int CHECK (public.vpos(a) > 0));
INSERT INTO c VALUES (-1);
CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN NEW.a := public.vpos(NEW.a); RETURN NEW; END$$;
CREATE TABLE tr (a int);
CREATE TRIGGER tr_b BEFORE INSERT ON tr FOR EACH ROW EXECUTE FUNCTION trg();
INSERT INTO tr VALUES (-5);
CREATE FUNCTION plf(int) RETURNS int LANGUAGE plpgsql AS $$BEGIN RETURN public.vpos($1); END$$;
SELECT plf(-1);
SET search_path = pg_catalog;
INSERT INTO public.d (a) VALUES (1);
INSERT INTO public.c VALUES (1);
RESET search_path;
CREATE DOMAIN gone AS int CHECK (VALUE > 0);
CREATE FUNCTION vgone(int) RETURNS int LANGUAGE sql AS $$SELECT $1::gone$$;
DROP DOMAIN gone;
CREATE FUNCTION trg_gone() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN NEW.a := vgone(NEW.a); RETURN NEW; END$$;
CREATE TABLE tr_gone (a int);
CREATE TRIGGER tr_gone_b BEFORE INSERT ON tr_gone FOR EACH ROW EXECUTE FUNCTION trg_gone();
INSERT INTO tr_gone VALUES (1);
CREATE FUNCTION plf_gone(int) RETURNS int LANGUAGE plpgsql AS $$BEGIN RETURN vgone($1); END$$;
SELECT plf_gone(1);
CREATE FUNCTION plq_gone(int) RETURNS bigint LANGUAGE plpgsql AS $$BEGIN RETURN (SELECT vgone($1) + count(*) FROM lk); END$$;
SELECT plq_gone(1);
-- Index expressions are planned when the index is built.
CREATE TABLE ix (a int);
INSERT INTO ix VALUES (1), (2);
CREATE INDEX ix_pos ON ix (pos(a));
INSERT INTO ix VALUES (-1);
BEGIN;
SET LOCAL search_path = pg_catalog;
CREATE INDEX ON public.ix (public.cnt(a));
ROLLBACK;
