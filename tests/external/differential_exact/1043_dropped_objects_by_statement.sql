-- pg_event_trigger_dropped_objects lists every object each DROP statement
-- removes, with its original and normal flags: an index dropped with its
-- column goes through an automatic dependency, DROP OWNED's targets are
-- original, and a rule has no schema of its own.
CREATE SCHEMA dropped_events;
SET search_path = dropped_events, public;
CREATE TABLE seen (n serial, tag text, object_type text, schema_name text, identity text, original bool, normal bool);
CREATE FUNCTION remember() RETURNS event_trigger LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO seen (tag, object_type, schema_name, identity, original, normal)
  SELECT tg_tag, object_type, schema_name, object_identity, original, normal
  FROM pg_event_trigger_dropped_objects()
  WHERE object_type NOT IN ('type', 'toast table');
END
$$;
CREATE EVENT TRIGGER remember_drops ON sql_drop EXECUTE FUNCTION remember();
CREATE TABLE et1 (a int PRIMARY KEY, b int CHECK (b > 0));
CREATE INDEX et1_b ON et1 (b);
CREATE VIEW et1v AS SELECT a FROM et1;
DROP TABLE et1 CASCADE;
CREATE TABLE et2 (a int, b int);
CREATE INDEX et2_b ON et2 (b);
ALTER TABLE et2 DROP COLUMN b;
CREATE POLICY et2p ON et2 USING (a > 0);
DROP POLICY et2p ON et2;
CREATE FUNCTION et2f() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
CREATE TRIGGER et2t BEFORE INSERT ON et2 FOR EACH ROW EXECUTE FUNCTION et2f();
DROP TRIGGER et2t ON et2;
CREATE RULE et2r AS ON INSERT TO et2 DO ALSO NOTIFY et2;
DROP RULE et2r ON et2;
DROP FUNCTION et2f();
CREATE TYPE et2ty AS (x int);
CREATE FUNCTION et2c(et2ty) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 1';
CREATE CAST (et2ty AS int) WITH FUNCTION et2c(et2ty);
DROP CAST (et2ty AS int);
CREATE INDEX et2_a ON et2 (a);
DROP INDEX et2_a;
ALTER TABLE et2 ADD CONSTRAINT et2_ck CHECK (a > 0);
ALTER TABLE et2 DROP CONSTRAINT et2_ck;
CREATE ROLE dropped_events_role;
CREATE TABLE etown (a int);
ALTER TABLE etown OWNER TO dropped_events_role;
DROP OWNED BY dropped_events_role;
DROP ROLE dropped_events_role;
DROP EVENT TRIGGER remember_drops;
SELECT tag, object_type, schema_name, identity, original, normal FROM seen ORDER BY n;
DROP SCHEMA dropped_events CASCADE;
