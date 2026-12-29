CREATE SCHEMA dependency_info;
CREATE ROLE dependency_owner;
CREATE ROLE dependency_member;
CREATE ROLE dependency_reader;
CREATE ROLE dependency_writer;
CREATE ROLE dependency_routine_owner;
GRANT dependency_owner TO dependency_member;
GRANT USAGE ON SCHEMA dependency_info TO PUBLIC;

CREATE FUNCTION dependency_info.inc(n integer) RETURNS integer
 LANGUAGE sql IMMUTABLE RETURN n + 1;
CREATE SEQUENCE dependency_info.serials;
CREATE DOMAIN dependency_info.nonnegative AS integer
 CONSTRAINT domain_bound CHECK (dependency_info.inc(VALUE) > 0);
CREATE TABLE dependency_info.records (
    id integer PRIMARY KEY,
    obsolete integer,
    amount integer,
    adjustment integer,
    total integer GENERATED ALWAYS AS (amount + adjustment + amount) STORED,
    CONSTRAINT record_bound CHECK (dependency_info.inc(amount) > 0)
);
ALTER TABLE dependency_info.records DROP COLUMN obsolete;
CREATE TABLE dependency_info.children (
    parent integer REFERENCES dependency_info.records (id)
);
CREATE VIEW dependency_info.report AS
 SELECT dependency_info.inc(amount) AS value FROM dependency_info.records;
CREATE FUNCTION dependency_info.bound() RETURNS bigint LANGUAGE sql
 BEGIN ATOMIC
   SELECT dependency_info.inc(amount) + nextval('dependency_info.serials')
     FROM dependency_info.records;
 END;
CREATE FUNCTION dependency_info.unbound() RETURNS integer LANGUAGE sql
 AS 'SELECT dependency_info.inc(amount) FROM dependency_info.records';
ALTER FUNCTION dependency_info.inc(integer) OWNER TO dependency_owner;
ALTER SEQUENCE dependency_info.serials OWNER TO dependency_owner;
ALTER TABLE dependency_info.records OWNER TO dependency_owner;

CREATE FUNCTION dependency_info.audit() RETURNS trigger LANGUAGE plpgsql
 AS 'BEGIN RETURN NEW; END';
CREATE TRIGGER z_second BEFORE UPDATE OF amount, adjustment ON dependency_info.records
 FOR EACH ROW WHEN (new.amount > old.amount) EXECUTE FUNCTION dependency_info.audit('second');
CREATE TRIGGER a_first BEFORE INSERT OR UPDATE OF amount ON dependency_info.records
 FOR EACH ROW WHEN (new.amount IS NOT NULL) EXECUTE FUNCTION dependency_info.audit();
CREATE TRIGGER m_statement BEFORE UPDATE ON dependency_info.records
 FOR EACH STATEMENT EXECUTE FUNCTION dependency_info.audit();
CREATE TRIGGER m_after AFTER UPDATE ON dependency_info.records
 REFERENCING OLD TABLE AS before_rows NEW TABLE AS after_rows
 FOR EACH STATEMENT EXECUTE FUNCTION dependency_info.audit();
CREATE TRIGGER t_truncate AFTER TRUNCATE ON dependency_info.records
 FOR EACH STATEMENT EXECUTE FUNCTION dependency_info.audit();
GRANT SELECT ON dependency_info.records TO dependency_reader;
GRANT UPDATE (amount) ON dependency_info.records TO dependency_writer;

SELECT constraint_name, split_part(specific_name, '_', 1) AS routine
  FROM information_schema.check_constraint_routine_usage
 WHERE constraint_schema = 'dependency_info' ORDER BY 1, 2;
SELECT c.conname, d.refclassid::regclass::text, d.deptype, count(*)
  FROM pg_constraint c JOIN pg_depend d
    ON d.classid = 'pg_constraint'::regclass AND d.objid = c.oid
 WHERE c.contypid = 'dependency_info.nonnegative'::regtype
 GROUP BY 1, 2, 3 ORDER BY 1, 2, 3;
SELECT table_name, column_name, dependent_column FROM information_schema.column_column_usage
 WHERE table_schema = 'dependency_info' ORDER BY 1, 2, 3;
SELECT routine_name, table_name, column_name FROM information_schema.routine_column_usage
 WHERE routine_schema = 'dependency_info' ORDER BY 1, 2, 3;
SELECT split_part(specific_name, '_', 1) AS caller,
       routine_name = ('inc_' || 'dependency_info.inc(integer)'::regprocedure::oid::text)::name AS callee
  FROM information_schema.routine_routine_usage WHERE specific_schema = 'dependency_info' ORDER BY 1, 2;
SELECT routine_name, sequence_name FROM information_schema.routine_sequence_usage
 WHERE routine_schema = 'dependency_info' ORDER BY 1, 2;
SELECT routine_name, table_name FROM information_schema.routine_table_usage
 WHERE routine_schema = 'dependency_info' ORDER BY 1, 2;
SELECT table_name, split_part(specific_name, '_', 1) AS routine
  FROM information_schema.view_routine_usage WHERE table_schema = 'dependency_info' ORDER BY 1, 2;
SELECT count(*) FROM information_schema.transforms WHERE udt_schema = 'dependency_info';

SELECT trigger_name, event_manipulation, action_order, action_condition, action_statement,
       action_orientation, action_timing, action_reference_old_table, action_reference_new_table,
       created IS NULL AS created_is_null
  FROM information_schema.triggers WHERE trigger_schema = 'dependency_info'
 ORDER BY event_object_table, event_manipulation, action_timing, action_orientation, action_order;
SELECT trigger_name, event_object_column FROM information_schema.triggered_update_columns
 WHERE trigger_schema = 'dependency_info' ORDER BY 1, 2;

SET ROLE dependency_member;
SELECT constraint_name FROM information_schema.check_constraint_routine_usage
 WHERE constraint_schema = 'dependency_info' ORDER BY 1;
SELECT routine_name, table_name FROM information_schema.routine_table_usage
 WHERE routine_schema = 'dependency_info' ORDER BY 1, 2;
SELECT trigger_name, event_manipulation, action_condition FROM information_schema.triggers
 WHERE trigger_schema = 'dependency_info' AND action_condition IS NOT NULL ORDER BY 1, 2;
RESET ROLE;

SET ROLE dependency_reader;
SELECT count(*) FROM information_schema.triggers WHERE trigger_schema = 'dependency_info';
SELECT count(*) FROM information_schema.triggered_update_columns WHERE trigger_schema = 'dependency_info';
SELECT count(*) FROM information_schema.column_column_usage WHERE table_schema = 'dependency_info';
SELECT count(*) FROM information_schema.routine_table_usage WHERE routine_schema = 'dependency_info';
SELECT count(*) FROM information_schema.check_constraint_routine_usage WHERE constraint_schema = 'dependency_info';
RESET ROLE;

SET ROLE dependency_writer;
SELECT trigger_name, event_manipulation, action_order, action_condition IS NULL AS condition_hidden
  FROM information_schema.triggers WHERE trigger_schema = 'dependency_info'
 ORDER BY 1, 2;
SELECT trigger_name, event_object_column FROM information_schema.triggered_update_columns
 WHERE trigger_schema = 'dependency_info' ORDER BY 1, 2;
RESET ROLE;

CREATE FUNCTION dependency_info.domain_check(n integer) RETURNS boolean
 LANGUAGE sql IMMUTABLE RETURN n >= 0;
CREATE FUNCTION dependency_info.domain_check(n text) RETURNS boolean
 LANGUAGE sql IMMUTABLE RETURN length(n) > 0;
CREATE SCHEMA dependency_moved;
SET search_path = dependency_info;
ALTER DOMAIN dependency_info.nonnegative
 ADD CONSTRAINT added_check CHECK (domain_check(VALUE) AND domain_check(VALUE::text));
RESET search_path;
ALTER FUNCTION dependency_info.domain_check(integer) RENAME TO renamed_check;
ALTER FUNCTION dependency_info.renamed_check(integer) SET SCHEMA dependency_moved;
ALTER FUNCTION dependency_moved.renamed_check(integer) OWNER TO dependency_routine_owner;
SELECT 4::dependency_info.nonnegative;
SELECT pg_get_constraintdef(oid) LIKE '%dependency_moved.renamed_check%'
  FROM pg_constraint WHERE contypid = 'dependency_info.nonnegative'::regtype
    AND conname = 'added_check';
SELECT constraint_name, split_part(specific_name, '_', 1)
  FROM information_schema.check_constraint_routine_usage
 WHERE constraint_schema = 'dependency_info' AND constraint_name = 'added_check'
 ORDER BY 1, 2;
BEGIN;
DROP FUNCTION dependency_moved.renamed_check(integer) CASCADE;
SELECT count(*) FROM information_schema.check_constraint_routine_usage
 WHERE constraint_schema = 'dependency_info' AND constraint_name = 'added_check';
ROLLBACK;
BEGIN;
DROP OWNED BY dependency_routine_owner CASCADE;
SELECT count(*) FROM information_schema.check_constraint_routine_usage
 WHERE constraint_schema = 'dependency_info' AND constraint_name = 'added_check';
ROLLBACK;
SELECT count(*) FROM information_schema.check_constraint_routine_usage
 WHERE constraint_schema = 'dependency_info' AND constraint_name = 'added_check';

BEGIN;
DROP TRIGGER a_first ON dependency_info.records;
SELECT trigger_name, action_order FROM information_schema.triggers
 WHERE trigger_schema = 'dependency_info' AND event_manipulation = 'UPDATE'
   AND action_orientation = 'ROW' ORDER BY 1;
ROLLBACK;
SELECT trigger_name, action_order FROM information_schema.triggers
 WHERE trigger_schema = 'dependency_info' AND event_manipulation = 'UPDATE'
   AND action_orientation = 'ROW' ORDER BY 1;

DROP VIEW dependency_info.report;
DROP FUNCTION dependency_info.bound(), dependency_info.unbound();
DROP TABLE dependency_info.children, dependency_info.records;
DROP FUNCTION dependency_info.audit();
DROP DOMAIN dependency_info.nonnegative;
DROP FUNCTION dependency_moved.renamed_check(integer);
DROP FUNCTION dependency_info.domain_check(text);
DROP FUNCTION dependency_info.inc(integer);
DROP SEQUENCE dependency_info.serials;
DROP SCHEMA dependency_moved;
DROP SCHEMA dependency_info;
DROP ROLE dependency_member, dependency_owner, dependency_reader, dependency_writer,
 dependency_routine_owner;
