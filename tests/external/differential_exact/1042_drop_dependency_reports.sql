-- DROP describes its dependents through the pg_depend walk, as PostgreSQL's
-- reportDependentObjects does: casts, operator classes and families,
-- policies, triggers, rules, indexes, exclusion constraints, DROP OWNED and
-- a column inheriting children drop together.
CREATE SCHEMA drop_reports;
SET search_path = drop_reports, public;
CREATE FUNCTION diag(query text) RETURNS TABLE (state text, message text, detail text, hint text)
LANGUAGE plpgsql AS $$
BEGIN
  EXECUTE query;
EXCEPTION WHEN OTHERS THEN
  GET STACKED DIAGNOSTICS state = RETURNED_SQLSTATE, message = MESSAGE_TEXT,
    detail = PG_EXCEPTION_DETAIL, hint = PG_EXCEPTION_HINT;
  RETURN NEXT;
END
$$;
CREATE TYPE dmt AS (a int);
CREATE FUNCTION dmt_int(dmt) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1.a';
CREATE CAST (dmt AS int) WITH FUNCTION dmt_int(dmt);
CREATE FUNCTION mycmp(int, int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT CASE WHEN $1 < $2 THEN -1 WHEN $1 > $2 THEN 1 ELSE 0 END';
CREATE OPERATOR FAMILY dmf USING btree;
CREATE OPERATOR CLASS dmc FOR TYPE int4 USING btree FAMILY dmf AS OPERATOR 1 <, OPERATOR 3 =, FUNCTION 1 mycmp(int, int);
CREATE TABLE dmo (a int);
CREATE INDEX dmo_i ON dmo (a dmc);
CREATE TABLE dmp (a int);
CREATE POLICY dmpol ON dmp USING (a > 0);
CREATE FUNCTION dmtrig() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
CREATE TRIGGER dmtr BEFORE INSERT ON dmp FOR EACH ROW EXECUTE FUNCTION dmtrig();
CREATE TABLE dmr (a int);
CREATE RULE dmrule AS ON INSERT TO dmr DO ALSO NOTIFY dmr;
CREATE VIEW dmv AS SELECT a FROM dmr;
CREATE TABLE dmi (a int PRIMARY KEY);
CREATE TABLE dmi_ref (a int REFERENCES dmi);
CREATE TABLE dmx2 (a int, b int, EXCLUDE (a WITH =));
CREATE TABLE ex1 (a int, b int, c int, EXCLUDE ((a + b) WITH =), EXCLUDE (c WITH =) WHERE (b > 0));
CREATE VIEW exv AS SELECT b FROM ex1;
CREATE FUNCTION exf(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1';
CREATE TABLE ex3 (a int, EXCLUDE ((exf(a)) WITH =));
CREATE TABLE dmpar (a int, b int);
CREATE TABLE dmchild () INHERITS (dmpar);
CREATE TABLE dmgrand () INHERITS (dmchild);
CREATE VIEW dmcv AS SELECT b FROM dmgrand;
CREATE ROLE drop_reports_role;
CREATE TABLE dmown (a int);
ALTER TABLE dmown OWNER TO drop_reports_role;
CREATE VIEW dmown_v AS SELECT a FROM dmown;
SELECT q, d.* FROM unnest(ARRAY[
  'DROP FUNCTION dmt_int(dmt)',
  'DROP CAST (dmt AS int) RESTRICT',
  'DROP FUNCTION mycmp(int, int)',
  'DROP OPERATOR CLASS dmc USING btree',
  'DROP OPERATOR FAMILY dmf USING btree',
  'DROP FUNCTION dmtrig()',
  'DROP TABLE dmp',
  'DROP TABLE dmr',
  'DROP INDEX dmi_pkey',
  'DROP INDEX dmx2_a_excl',
  'ALTER TABLE ex1 DROP COLUMN b',
  'DROP FUNCTION exf(int)',
  'ALTER TABLE dmpar DROP COLUMN b',
  'DROP OWNED BY drop_reports_role'
]) WITH ORDINALITY AS u(q, n), LATERAL diag(q) d ORDER BY n;
DROP CAST (dmt AS int) CASCADE;
DROP OPERATOR FAMILY dmf USING btree CASCADE;
SELECT count(*) FROM pg_indexes WHERE indexname = 'dmo_i';
ALTER TABLE ex1 DROP COLUMN b CASCADE;
DROP FUNCTION exf(int) CASCADE;
ALTER TABLE dmpar DROP COLUMN b CASCADE;
SELECT attrelid::regclass, attname FROM pg_attribute WHERE attrelid IN ('dmpar'::regclass, 'dmchild'::regclass, 'dmgrand'::regclass) AND attnum > 0 AND NOT attisdropped ORDER BY 1, 2;
DROP OWNED BY drop_reports_role CASCADE;
DROP ROLE drop_reports_role;
DROP SCHEMA drop_reports CASCADE;
