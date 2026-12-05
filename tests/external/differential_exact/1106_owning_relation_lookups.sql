-- DROP TRIGGER and DROP POLICY look their object up on whatever relation is
-- named: a missing schema is 3F000, a missing relation 42P01, and IF EXISTS
-- skips each, naming the relation as written.
CREATE TABLE rt (a int);
CREATE VIEW rv AS SELECT a FROM rt;
DROP TRIGGER IF EXISTS nope ON public.rt;
DROP TRIGGER IF EXISTS nope ON nope_t;
DROP TRIGGER IF EXISTS nope ON public.nope_t;
DROP TRIGGER IF EXISTS nope ON nope_s.nope_t;
DROP TRIGGER IF EXISTS nope ON pg_class;
DROP TRIGGER IF EXISTS nope ON pg_catalog.pg_roles;
DROP TRIGGER nope ON nope_s.nope_t;
DROP TRIGGER nope ON public.nope_t;
DROP TRIGGER nope ON public.rt;
DROP TRIGGER nope ON pg_class;
DROP POLICY IF EXISTS nope ON public.rt;
DROP POLICY IF EXISTS nope ON rv;
DROP POLICY IF EXISTS nope ON nope_t;
DROP POLICY IF EXISTS nope ON nope_s.nope_t;
DROP POLICY IF EXISTS nope ON pg_class;
DROP POLICY nope ON nope_s.nope_t;
DROP POLICY nope ON public.nope_t;
DROP POLICY nope ON public.rt;
DROP POLICY nope ON rv;
CREATE POLICY p ON rv;
CREATE POLICY p ON pg_class;
CREATE POLICY p ON pg_roles;
CREATE POLICY p ON nope_s.nope_t;
CREATE TRIGGER nope AFTER INSERT ON nope_s.nope_t FOR EACH ROW EXECUTE FUNCTION suppress_redundant_updates_trigger();
ALTER TRIGGER nope ON nope_s.nope_t RENAME TO x;
ALTER TRIGGER nope ON public.nope_t RENAME TO x;
DROP VIEW rv;
DROP TABLE rt;
