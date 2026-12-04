-- ALTER TABLE ... ENABLE/DISABLE [REPLICA|ALWAYS] TRIGGER sets the internal
-- recheck triggers of deferrable keys and exclusion constraints; a recheck
-- that does not fire keeps a conflicting row, as in PostgreSQL.
CREATE TABLE ut (a int, b int, c int,
  CONSTRAINT ut_pk PRIMARY KEY (a) DEFERRABLE,
  CONSTRAINT ut_b UNIQUE (b) DEFERRABLE INITIALLY DEFERRED,
  CONSTRAINT ut_x EXCLUDE USING btree (c WITH =) DEFERRABLE);
CREATE FUNCTION states() RETURNS TABLE (conname name, tgenabled "char")
LANGUAGE sql AS $$
  SELECT c.conname, t.tgenabled FROM pg_trigger t JOIN pg_constraint c ON c.oid = t.tgconstraint
  WHERE t.tgrelid = 'ut'::regclass ORDER BY 1
$$;
ALTER TABLE ut DISABLE TRIGGER ALL;
SELECT * FROM states();
INSERT INTO ut VALUES (1, 1, 1), (1, 1, 1);
SELECT a, b, c, count(*) FROM ut GROUP BY 1, 2, 3 ORDER BY 1;
ALTER TABLE ut ENABLE TRIGGER ALL;
SELECT * FROM states();
INSERT INTO ut VALUES (2, 2, 2), (2, 3, 3);
INSERT INTO ut VALUES (2, 2, 2), (3, 2, 3);
BEGIN;
INSERT INTO ut VALUES (2, 2, 2), (3, 2, 3);
COMMIT;
INSERT INTO ut VALUES (2, 2, 2), (3, 3, 2);
DELETE FROM ut;
CREATE PROCEDURE switch(how text, key name) LANGUAGE plpgsql AS $$
DECLARE name text;
BEGIN
  FOR name IN SELECT t.tgname FROM pg_trigger t JOIN pg_constraint c ON c.oid = t.tgconstraint
    WHERE t.tgrelid = 'ut'::regclass AND c.conname LIKE key ORDER BY c.conname
  LOOP
    EXECUTE format('ALTER TABLE ut %s TRIGGER %I', how, name);
  END LOOP;
END
$$;
CALL switch('DISABLE', 'ut_pk');
SELECT * FROM states();
INSERT INTO ut VALUES (5, 5, 5), (5, 6, 6);
INSERT INTO ut VALUES (7, 5, 7);
SELECT a, b, c FROM ut ORDER BY 1, 2;
DELETE FROM ut;
ALTER TABLE ut ENABLE REPLICA TRIGGER ALL;
CALL switch('ENABLE REPLICA', '%');
SELECT * FROM states();
INSERT INTO ut VALUES (1, 1, 1), (1, 1, 1);
SET session_replication_role = replica;
INSERT INTO ut VALUES (2, 2, 2), (2, 2, 2);
INSERT INTO ut VALUES (3, 3, 3), (4, 3, 4);
RESET session_replication_role;
SELECT a, b, c, count(*) FROM ut GROUP BY 1, 2, 3 ORDER BY 1;
DELETE FROM ut;
CALL switch('ENABLE ALWAYS', 'ut_b');
SELECT * FROM states();
INSERT INTO ut VALUES (3, 3, 3), (3, 4, 4);
SET session_replication_role = replica;
INSERT INTO ut VALUES (3, 3, 3), (3, 4, 4);
INSERT INTO ut VALUES (6, 6, 6), (6, 7, 7);
RESET session_replication_role;
CALL switch('ENABLE', '%');
SELECT * FROM states();
SET session_replication_role = replica;
INSERT INTO ut VALUES (4, 4, 4), (4, 4, 4);
RESET session_replication_role;
SELECT a, b, c, count(*) FROM ut GROUP BY 1, 2, 3 ORDER BY 1;
DELETE FROM ut;
ALTER TABLE ut DISABLE TRIGGER USER;
INSERT INTO ut VALUES (8, 8, 8), (8, 9, 9);
ALTER TABLE ut ENABLE TRIGGER USER;
SELECT * FROM states();
DROP TABLE ut;
DROP FUNCTION states();
DROP PROCEDURE switch(text, name);
