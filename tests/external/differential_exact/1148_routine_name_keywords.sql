-- A routine being created or called is named by PostgreSQL's func_name: a
-- bare name may be an unreserved or a type_func_name keyword but not a
-- col_name_keyword, and a qualified name starts with a ColId and continues
-- with any keyword. An existing routine may also be named by a bare ColId
-- without an argument list.
CREATE FUNCTION out(int) RETURNS int LANGUAGE sql AS 'SELECT 1';
CREATE FUNCTION int(int) RETURNS int LANGUAGE sql AS 'SELECT 1';
CREATE PROCEDURE between() LANGUAGE sql AS 'SELECT 1';
CREATE AGGREGATE out(int) (sfunc = int4pl, stype = int);
CREATE FUNCTION select(int) RETURNS int LANGUAGE sql AS 'SELECT 1';
CREATE FUNCTION left.f(int) RETURNS int LANGUAGE sql AS 'SELECT 1';
CREATE FUNCTION int.f(int) RETURNS int LANGUAGE sql AS 'SELECT 1';
CREATE FUNCTION public.out(int) RETURNS int LANGUAGE sql AS 'SELECT 11';
CREATE FUNCTION public.select(int) RETURNS int LANGUAGE sql AS 'SELECT 12';
CREATE FUNCTION "out"(text) RETURNS int LANGUAGE sql AS 'SELECT 13';
CREATE FUNCTION verbose(int) RETURNS int LANGUAGE sql AS 'SELECT 14';
CREATE PROCEDURE left() LANGUAGE sql AS 'SELECT 1';
CREATE AGGREGATE public.int(int) (sfunc = int4pl, stype = int);
SELECT public.out(1), public.select(1), "out"('x'), verbose(1), public.int(g) FROM generate_series(1, 2) g GROUP BY 1, 2, 3, 4;
CALL left();
CALL public.left();
CALL out();
DROP FUNCTION out(int);
ALTER FUNCTION out(int) RENAME TO o;
ALTER FUNCTION public.out(int) RENAME TO o;
ALTER FUNCTION public.o(int) RENAME TO out;
ALTER AGGREGATE int(int) RENAME TO i;
DROP AGGREGATE public.int(int);
DROP FUNCTION public.select(int), "out"(text), verbose;
DROP FUNCTION out;
DROP PROCEDURE left;
DROP FUNCTION select;
