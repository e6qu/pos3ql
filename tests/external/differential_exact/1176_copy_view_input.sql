CREATE TABLE copy_view_rows (id int PRIMARY KEY, label text);
CREATE TABLE copy_view_trace (step int GENERATED ALWAYS AS IDENTITY, event text);
CREATE VIEW copy_view_input AS SELECT id, label FROM copy_view_rows;
CREATE VIEW copy_view_refused AS SELECT id, label FROM copy_view_rows;
CREATE MATERIALIZED VIEW copy_view_snapshot AS SELECT id, label FROM copy_view_rows;
CREATE SEQUENCE copy_view_sequence;

-- Relation and option errors precede the start of copy-in.
COPY copy_view_refused (id, id) FROM STDIN;
\.
COPY copy_view_sequence (last_value, last_value) FROM STDIN;
\.
COPY copy_view_refused (id) FROM STDIN (FORMAT csv, FORCE_NULL (label));
\.
COPY copy_view_snapshot (id) FROM STDIN (FORMAT csv, FORCE_NOT_NULL (label));
\.
COPY copy_view_sequence (last_value) FROM STDIN (FORMAT csv, FORCE_NULL (is_called, log_cnt));
\.
COPY copy_view_refused (invalid_target) FROM STDIN WHERE missing = 1;
\.
COPY copy_view_sequence FROM STDIN WHERE missing = 1;
\.
COPY copy_view_refused FROM STDIN WHERE id = (SELECT 1);
\.
COPY copy_view_refused FROM STDIN;
\.
COPY copy_view_rows (id) TO STDOUT (FORMAT csv, FORCE_QUOTE (label));
COPY copy_view_rows FROM STDIN (FORMAT csv, FORCE_NULL (id, id));
\.
COPY (SELECT 1 AS "Id") TO STDOUT (FORMAT csv, FORCE_QUOTE ("Id", "Id"));
COPY (SELECT 1 AS "Id") TO STDOUT (FORMAT csv, FORCE_QUOTE (id));

CREATE FUNCTION copy_view_statement() RETURNS trigger LANGUAGE plpgsql
SECURITY DEFINER SET search_path = public, pg_catalog AS $$
BEGIN
  INSERT INTO copy_view_trace (event) VALUES (TG_WHEN);
  RETURN NULL;
END $$;
CREATE FUNCTION copy_view_insert() RETURNS trigger LANGUAGE plpgsql
SECURITY DEFINER SET search_path = public, pg_catalog AS $$
BEGIN
  INSERT INTO copy_view_trace (event) VALUES ('row ' || NEW.id::text);
  IF NEW.id <> 4 THEN
    INSERT INTO copy_view_rows VALUES (NEW.id, NEW.label);
  END IF;
  RETURN NULL;
END $$;
CREATE TRIGGER copy_before BEFORE INSERT ON copy_view_input
  FOR EACH STATEMENT EXECUTE FUNCTION copy_view_statement();
CREATE TRIGGER copy_after AFTER INSERT ON copy_view_input
  FOR EACH STATEMENT EXECUTE FUNCTION copy_view_statement();
CREATE TRIGGER copy_row INSTEAD OF INSERT ON copy_view_input
  FOR EACH ROW EXECUTE FUNCTION copy_view_insert();
ALTER VIEW copy_view_input ALTER COLUMN label SET DEFAULT 'fallback';

-- A WHERE condition sees omitted defaults. A NULL trigger return still counts.
COPY copy_view_input (id) FROM STDIN WHERE id > 1 AND label = 'fallback';
1
2
\.
COPY copy_view_input (label, id) FROM STDIN
  (FORMAT csv, HEADER MATCH, DEFAULT 'DEFAULT', FORCE_NULL (label),
   ON_ERROR ignore, LOG_VERBOSITY silent);
label,id
DEFAULT,3
"note",4
"",5
bad,invalid
\.

CREATE ROLE copy_view_loader;
GRANT INSERT (id) ON copy_view_input, copy_view_refused TO copy_view_loader;
GRANT INSERT (id) ON copy_view_rows TO copy_view_loader;
SET ROLE copy_view_loader;
COPY copy_view_input (id) FROM STDIN WHERE label IS NOT NULL;
\.
COPY copy_view_rows (id) FROM STDIN WHERE label IS NOT NULL;
\.
COPY copy_view_input (id) FROM STDIN;
6
\.
COPY copy_view_refused (id) FROM STDIN;
\.
RESET ROLE;

SET session_replication_role = replica;
COPY copy_view_input (id) FROM STDIN;
7
\.
RESET session_replication_role;
COPY copy_view_input (id) FROM STDIN;
\.
BEGIN;
COPY copy_view_input (id) FROM STDIN;
8
\.
ROLLBACK;
SELECT id, label FROM copy_view_rows ORDER BY id;
SELECT event FROM copy_view_trace ORDER BY step;

DROP VIEW copy_view_input, copy_view_refused;
DROP MATERIALIZED VIEW copy_view_snapshot;
DROP TABLE copy_view_rows, copy_view_trace;
DROP SEQUENCE copy_view_sequence;
DROP FUNCTION copy_view_statement(), copy_view_insert();
DROP ROLE copy_view_loader;
