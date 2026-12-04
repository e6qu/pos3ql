-- Error codes PostgreSQL reports for these statement forms.
CREATE SCHEMA error_code_forms;
SET search_path = error_code_forms;
CREATE TABLE t (a int);
-- A set operation is no VALUES list an INSERT can take.
INSERT INTO t VALUES (1) UNION SELECT 2;
INSERT INTO t (VALUES (1) UNION SELECT 2);
SELECT a FROM t ORDER BY a;
-- A view's rules cannot be enabled or disabled.
CREATE VIEW v AS SELECT a FROM t;
CREATE RULE r AS ON INSERT TO v DO INSTEAD INSERT INTO t VALUES (new.a);
ALTER VIEW v DISABLE RULE r;
ALTER VIEW v ENABLE RULE r;
-- An anonymous row passed to a record parameter has only its own fields.
CREATE FUNCTION rf(r record) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN r.a; END $$;
SELECT rf(row(1));
SELECT rf(row(1, 2));
RESET search_path;
DROP SCHEMA error_code_forms CASCADE;
