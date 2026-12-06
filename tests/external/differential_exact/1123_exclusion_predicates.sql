-- An exclusion constraint's WHERE predicate is checked as an index
-- predicate: it must be boolean and call only immutable functions, after
-- SQL functions are inlined, and it limits the constraint to the rows it
-- selects.
CREATE FUNCTION positive(i int) RETURNS bool LANGUAGE sql VOLATILE AS 'SELECT $1 > 0';
CREATE TABLE e (a int, b int, EXCLUDE USING btree (a WITH =) WHERE (random() > 0));
CREATE TABLE e (a int, b int, EXCLUDE USING btree (a WITH =) WHERE (b));
CREATE TABLE e (a int, b int, EXCLUDE USING btree (a WITH =) WHERE (now() > '2000-01-01'));
CREATE TABLE e (a int, b int, EXCLUDE USING btree (a WITH =) WHERE (positive(b)));
INSERT INTO e VALUES (1, 1), (1, -1), (1, 0);
INSERT INTO e VALUES (1, 2);
SELECT a, b FROM e ORDER BY b;
ALTER TABLE e ADD EXCLUDE USING btree (b WITH =) WHERE (random() < 2);
ALTER TABLE e ADD EXCLUDE USING btree (b WITH =) WHERE (a::text);
ALTER TABLE e ADD EXCLUDE USING btree (b WITH =) WHERE (abs(a) > 0);
INSERT INTO e VALUES (2, 1);
SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint
  WHERE conrelid = 'e'::regclass ORDER BY conname;
-- An untyped literal predicate is read as a boolean: a true one leaves the
-- constraint whole.
CREATE TABLE e2 (a int, EXCLUDE USING btree (a WITH =) WHERE ('yes'));
CREATE TABLE e3 (a int, EXCLUDE USING btree (a WITH =) WHERE (NULL));
CREATE TABLE e4 (a int, EXCLUDE USING btree (a WITH =) WHERE ('x'));
INSERT INTO e2 VALUES (1);
INSERT INTO e2 VALUES (1);
INSERT INTO e3 VALUES (1), (1);
SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint
  WHERE conrelid IN ('e2'::regclass, 'e3'::regclass) ORDER BY conname;
