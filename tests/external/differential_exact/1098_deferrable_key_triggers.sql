-- The internal unique_key_recheck triggers of deferrable PRIMARY KEY, UNIQUE
-- and exclusion constraints: their pg_trigger rows, definitions and
-- descriptions, the trigger switches that leave them firing, and their
-- removal with their constraint.
CREATE TABLE ut (a int PRIMARY KEY DEFERRABLE, b int UNIQUE DEFERRABLE INITIALLY DEFERRED, c int, d int UNIQUE,
  EXCLUDE USING btree (c WITH =) DEFERRABLE);
SELECT tgname ~ '^(PK|Unique)_ConstraintTrigger_\d+$' AS named,
  tgname = (CASE WHEN c.contype = 'p' THEN 'PK' ELSE 'Unique' END) || '_ConstraintTrigger_' || t.oid AS oid_named,
  tgfoid::regproc, tgtype, tgenabled, tgisinternal, tgconstrrelid, tgconstrindid = c.conindid AS index_matches,
  c.conname, tgdeferrable, tginitdeferred, tgnargs, tgargs, tgattr, tgqual IS NULL, tgparentid
FROM pg_trigger t JOIN pg_constraint c ON c.oid = t.tgconstraint WHERE tgrelid = 'ut'::regclass ORDER BY c.conname;
SELECT regexp_replace(pg_get_triggerdef(t.oid), '\d+', 'N')
FROM pg_trigger t JOIN pg_constraint c ON c.oid = t.tgconstraint WHERE tgrelid = 'ut'::regclass ORDER BY c.conname;
SELECT regexp_replace(pg_get_triggerdef(t.oid, true), '\d+', 'N')
FROM pg_trigger t JOIN pg_constraint c ON c.oid = t.tgconstraint WHERE tgrelid = 'ut'::regclass ORDER BY c.conname;
SELECT regexp_replace(pg_describe_object('pg_trigger'::regclass, t.oid, 0), '\d+', 'N'),
  (pg_identify_object('pg_trigger'::regclass, t.oid, 0)).type
FROM pg_trigger t JOIN pg_constraint c ON c.oid = t.tgconstraint WHERE tgrelid = 'ut'::regclass ORDER BY c.conname;
ALTER TABLE ut ENABLE TRIGGER ALL;
ALTER TABLE ut DISABLE TRIGGER USER;
ALTER TABLE ut ENABLE TRIGGER USER;
SELECT tgenabled, count(*) FROM pg_trigger WHERE tgrelid = 'ut'::regclass GROUP BY 1;
CREATE TABLE fk (a int REFERENCES ut);
SELECT regexp_replace(pg_get_triggerdef(oid), '\d+', 'N', 'g') FROM pg_trigger
WHERE tgrelid IN ('ut'::regclass, 'fk'::regclass) AND tgname LIKE 'RI%' ORDER BY tgname ~ '_a_', tgtype;
SELECT count(*) FROM pg_trigger WHERE tgrelid = 'ut'::regclass;
ALTER TABLE ut DROP CONSTRAINT ut_b_key;
SELECT count(*) FROM pg_trigger WHERE tgrelid = 'ut'::regclass;
