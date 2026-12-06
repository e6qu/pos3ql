-- PostgreSQL's planner analyses a one-statement SQL function body with the
-- call's arguments as it inlines the call: a `$n` no argument answers fails
-- there, positioned in the body and `during inlining`, for a polymorphic
-- function and for one created with check_function_bodies off. A body of
-- more statements fails at the statement that names it.
CREATE FUNCTION pf(anyelement) RETURNS anyelement LANGUAGE sql AS 'SELECT $2';
SET check_function_bodies = off;
CREATE FUNCTION cf(int) RETURNS int LANGUAGE sql AS 'SELECT $2';
CREATE FUNCTION cf2(int) RETURNS int LANGUAGE sql AS 'SELECT 1; SELECT $3';
CREATE FUNCTION pf2(anyelement) RETURNS SETOF anyelement LANGUAGE sql AS 'SELECT $2';
RESET check_function_bodies;
SELECT pf(1);
SELECT cf(1);
SELECT cf2(1);
SELECT * FROM pf2(1);
SELECT pf2(1);
SELECT x, pf(x) FROM (VALUES (1)) v(x);
CREATE TABLE t (a int);
INSERT INTO t VALUES (1);
SELECT pf(a) FROM t;
SELECT cf(a) FROM t;
CREATE FUNCTION sf(int) RETURNS int STRICT LANGUAGE sql AS 'SELECT 1';
SET check_function_bodies = off;
CREATE FUNCTION sn(int) RETURNS int STRICT LANGUAGE sql AS 'SELECT $2';
CREATE FUNCTION dn(int) RETURNS int SECURITY DEFINER LANGUAGE sql AS 'SELECT $2';
CREATE FUNCTION wn(int, int DEFAULT 2) RETURNS int LANGUAGE sql AS 'SELECT $3';
RESET check_function_bodies;
SELECT sn(NULL);
SELECT sn(1);
SELECT dn(1);
SELECT wn(1);
SELECT a, sn(a) FROM t;
