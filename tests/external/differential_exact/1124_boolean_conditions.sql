-- An index predicate, CHECK constraint, policy, rule or trigger WHEN
-- condition is coerced to boolean as PostgreSQL's coerce_to_boolean does:
-- another type is refused by name at the expression (a policy without a
-- position), NULL and a domain over boolean stand, and an untyped literal
-- is read as a boolean and kept as that constant; a true index predicate
-- leaves the index whole.
CREATE TABLE t (a int, b int);
CREATE DOMAIN db AS boolean;
CREATE TABLE d (a int, f db);
CREATE INDEX ON t (a) WHERE (b);
CREATE INDEX ON t (a) WHERE (a::text);
CREATE INDEX ON t (a) WHERE ('x');
CREATE INDEX i1 ON t (a) WHERE true;
CREATE INDEX i2 ON t (a) WHERE 't'::boolean;
CREATE INDEX i3 ON t (a) WHERE (1 = 1);
CREATE INDEX i4 ON t (a) WHERE NULL::boolean;
CREATE INDEX i5 ON t (a) WHERE (a > 0 AND 'yes');
CREATE INDEX i6 ON d (a) WHERE f;
CREATE INDEX i7 ON t (a) WHERE NULL;
CREATE INDEX i8 ON t (a) WHERE 'off';
SELECT indexrelid::regclass, pg_get_indexdef(indexrelid), indpred IS NULL
  FROM pg_index WHERE indrelid IN ('t'::regclass, 'd'::regclass) ORDER BY 1;
CREATE TABLE c (a int CHECK (a));
CREATE TABLE c (a int CHECK ('x'));
CREATE TABLE c2 (a int CHECK (NULL));
CREATE TABLE c3 (a int CHECK ('t'));
ALTER TABLE t ADD CHECK (a);
SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint
  WHERE conrelid IN ('c2'::regclass, 'c3'::regclass) ORDER BY 1;
CREATE POLICY po ON t USING (a);
CREATE POLICY po ON t WITH CHECK (a);
CREATE POLICY po ON t USING ('x');
CREATE POLICY pt ON t USING ('t') WITH CHECK (NULL);
CREATE POLICY pd ON d USING (f);
SELECT policyname, qual, with_check FROM pg_policies ORDER BY 1;
CREATE RULE r AS ON INSERT TO t WHERE (NEW.a) DO INSTEAD NOTHING;
CREATE RULE r AS ON INSERT TO t WHERE ('x') DO INSTEAD NOTHING;
CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RETURN NEW; END$$;
CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW WHEN (NEW.a) EXECUTE FUNCTION tf();
CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW WHEN ('x') EXECUTE FUNCTION tf();
CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW WHEN ('t') EXECUTE FUNCTION tf();
CREATE TRIGGER tn BEFORE INSERT ON t FOR EACH ROW WHEN (NULL) EXECUTE FUNCTION tf();
SELECT tgname, pg_get_triggerdef(oid) FROM pg_trigger
  WHERE tgrelid = 't'::regclass ORDER BY 1;
INSERT INTO t VALUES (1, 1);
SELECT count(*) FROM t;
