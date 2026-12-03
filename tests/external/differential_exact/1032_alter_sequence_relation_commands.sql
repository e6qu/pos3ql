-- ALTER SEQUENCE takes ALTER TABLE's subcommands and refuses all but SET
-- LOGGED and SET UNLOGGED (42809); a missing name is a missing relation,
-- and another kind of relation is not a sequence.
CREATE SCHEMA sequence_commands;
SET search_path = sequence_commands;
CREATE SEQUENCE sq;
CREATE TABLE tq (a int);
CREATE VIEW vq AS SELECT 1 AS x;
ALTER SEQUENCE nosuchs DISABLE RULE r;
ALTER SEQUENCE IF EXISTS nosuchs DISABLE RULE r;
ALTER SEQUENCE nosuchs INCREMENT 2;
ALTER SEQUENCE IF EXISTS nosuchs INCREMENT 2;
ALTER SEQUENCE nosuchs RENAME TO other;
ALTER SEQUENCE nosuchs SET LOGGED;
ALTER SEQUENCE IF EXISTS nosuchs SET SCHEMA public;
ALTER SEQUENCE sq DISABLE RULE r;
ALTER SEQUENCE sq ENABLE TRIGGER ALL;
ALTER SEQUENCE sq ADD COLUMN x int;
ALTER SEQUENCE sq SET (fillfactor = 10);
ALTER SEQUENCE sq RESET (fillfactor);
ALTER SEQUENCE sq SET WITHOUT CLUSTER;
ALTER SEQUENCE sq ALTER COLUMN x SET STATISTICS 5;
ALTER SEQUENCE sq SET TABLESPACE pg_default;
ALTER SEQUENCE sq REPLICA IDENTITY FULL;
ALTER SEQUENCE sq NO INHERIT tq;
ALTER SEQUENCE sq SET UNLOGGED, ADD COLUMN y int;
ALTER SEQUENCE sq SET UNLOGGED, SET LOGGED;
SELECT relpersistence FROM pg_class WHERE relname = 'sq';
ALTER SEQUENCE sq SET UNLOGGED;
SELECT relpersistence FROM pg_class WHERE relname = 'sq';
ALTER SEQUENCE tq INCREMENT 2;
ALTER SEQUENCE vq INCREMENT 2;
ALTER SEQUENCE tq SET LOGGED;
ALTER SEQUENCE tq DISABLE RULE r;
ALTER TABLE tq SET UNLOGGED, SET LOGGED;
-- The invalid type formats as `-`, as a dropped column's type does.
SELECT format_type(0, -1), format_type(0, NULL);
ALTER TABLE tq ADD COLUMN gone int;
ALTER TABLE tq DROP COLUMN gone;
SELECT attnum, attisdropped, format_type(atttypid, atttypmod) FROM pg_attribute
 WHERE attrelid = 'tq'::regclass AND attnum > 0 ORDER BY attnum;
RESET search_path;
DROP SCHEMA sequence_commands CASCADE;
