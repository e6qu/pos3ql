-- Foreign-data metadata is derived from the catalog without a remote connection.
CREATE ROLE metadata_owner;
CREATE ROLE metadata_reader;
CREATE ROLE metadata_member;
CREATE ROLE metadata_maintainer;
CREATE ROLE metadata_catalog_reader;
GRANT metadata_owner TO metadata_member;
GRANT pg_read_all_data TO metadata_catalog_reader;
CREATE FOREIGN DATA WRAPPER metadata_wrapper NO HANDLER NO VALIDATOR OPTIONS (label 'wrapper');
GRANT USAGE ON FOREIGN DATA WRAPPER metadata_wrapper TO metadata_owner;
CREATE SCHEMA metadata AUTHORIZATION metadata_owner;
SET ROLE metadata_owner;
CREATE SERVER metadata_server TYPE 'fixture' VERSION '1'
  FOREIGN DATA WRAPPER metadata_wrapper OPTIONS (label 'server');
CREATE FOREIGN TABLE metadata.sample (
  shown integer OPTIONS (label 'shown'),
  hidden integer OPTIONS (label 'hidden'),
  plain integer
) SERVER metadata_server OPTIONS (label 'table');
CREATE USER MAPPING FOR metadata_reader SERVER metadata_server OPTIONS (label 'private');
CREATE USER MAPPING FOR PUBLIC SERVER metadata_server OPTIONS (label 'public');
GRANT USAGE ON FOREIGN SERVER metadata_server TO metadata_reader;
GRANT SELECT (shown) ON metadata.sample TO metadata_reader;
GRANT MAINTAIN ON metadata.sample TO metadata_maintainer;
RESET ROLE;

SELECT foreign_data_wrapper_catalog = current_database(), foreign_data_wrapper_name,
       fdwowner = 'postgres'::regrole, fdwoptions, authorization_identifier,
       foreign_data_wrapper_language, pg_typeof(foreign_data_wrapper_name)::text
  FROM information_schema._pg_foreign_data_wrappers WHERE foreign_data_wrapper_name = 'metadata_wrapper';
SELECT foreign_data_wrapper_language FROM information_schema.foreign_data_wrappers
 WHERE foreign_data_wrapper_name = 'metadata_wrapper';
SELECT foreign_server_catalog = current_database(), foreign_server_name, srvoptions,
       foreign_data_wrapper_name, foreign_server_type, foreign_server_version, authorization_identifier
  FROM information_schema._pg_foreign_servers WHERE foreign_server_name = 'metadata_server';
SELECT foreign_table_catalog = current_database(), foreign_table_schema, foreign_table_name,
       ftoptions, foreign_server_name, authorization_identifier
  FROM information_schema._pg_foreign_tables WHERE foreign_table_schema = 'metadata';
SELECT nspname, relname, attname, attfdwoptions FROM information_schema._pg_foreign_table_columns
 WHERE nspname = 'metadata' ORDER BY attname;
SELECT authorization_identifier, umuser = 0, umoptions, srvowner
  FROM information_schema._pg_user_mappings WHERE foreign_server_name = 'metadata_server'
 ORDER BY authorization_identifier;
SELECT usename, umoptions FROM pg_user_mappings WHERE srvname = 'metadata_server' ORDER BY usename;

SET ROLE metadata_reader;
SELECT foreign_table_name FROM information_schema.foreign_tables WHERE foreign_table_schema = 'metadata';
SELECT option_name, option_value FROM information_schema.foreign_table_options WHERE foreign_table_schema = 'metadata';
SELECT column_name, option_name, option_value FROM information_schema.column_options
 WHERE table_schema = 'metadata' ORDER BY column_name, option_name;
SELECT authorization_identifier, option_name, option_value FROM information_schema.user_mapping_options
 WHERE foreign_server_name = 'metadata_server' ORDER BY authorization_identifier, option_name;
SELECT usename, umoptions FROM pg_user_mappings WHERE srvname = 'metadata_server' ORDER BY usename;
SELECT count(*) FROM pg_user_mapping;
SELECT count(*) FROM information_schema._pg_foreign_table_columns;
SELECT count(*) FROM information_schema._pg_foreign_data_wrappers;
SELECT count(*) FROM information_schema._pg_foreign_servers;
SELECT count(*) FROM information_schema._pg_foreign_tables;
SELECT count(*) FROM information_schema._pg_user_mappings;
RESET ROLE;

SET ROLE metadata_owner;
SELECT authorization_identifier, option_value FROM information_schema.user_mapping_options
 WHERE foreign_server_name = 'metadata_server' ORDER BY authorization_identifier;
SELECT usename, umoptions FROM pg_user_mappings WHERE srvname = 'metadata_server' ORDER BY usename;
RESET ROLE;
SET ROLE metadata_member;
SELECT authorization_identifier, option_value FROM information_schema.user_mapping_options
 WHERE foreign_server_name = 'metadata_server' ORDER BY authorization_identifier;
SELECT usename, umoptions FROM pg_user_mappings WHERE srvname = 'metadata_server' ORDER BY usename;
RESET ROLE;
SET ROLE metadata_maintainer;
SELECT count(*) FROM information_schema.foreign_tables WHERE foreign_table_schema = 'metadata';
RESET ROLE;
SET ROLE metadata_catalog_reader;
SELECT has_table_privilege('pg_user_mapping', 'SELECT'),
       has_table_privilege('information_schema._pg_foreign_table_columns', 'SELECT');
SELECT count(*) FROM pg_user_mapping m JOIN pg_foreign_server s ON s.oid = m.umserver
 WHERE s.srvname = 'metadata_server';
SELECT count(*) FROM information_schema._pg_foreign_table_columns WHERE nspname = 'metadata';
RESET ROLE;

BEGIN;
ALTER SERVER metadata_server OPTIONS (SET label 'changed');
ALTER FOREIGN TABLE metadata.sample DROP COLUMN plain;
SELECT srvoptions FROM information_schema._pg_foreign_servers WHERE foreign_server_name = 'metadata_server';
SELECT attname, attfdwoptions FROM information_schema._pg_foreign_table_columns
 WHERE nspname = 'metadata' AND relname = 'sample' ORDER BY attname;
ROLLBACK;
SELECT srvoptions FROM information_schema._pg_foreign_servers WHERE foreign_server_name = 'metadata_server';
SELECT attname, attfdwoptions FROM information_schema._pg_foreign_table_columns
 WHERE nspname = 'metadata' AND relname = 'sample' ORDER BY attname;

DROP FOREIGN TABLE metadata.sample;
DROP USER MAPPING FOR metadata_reader SERVER metadata_server;
DROP USER MAPPING FOR PUBLIC SERVER metadata_server;
DROP SERVER metadata_server;
DROP FOREIGN DATA WRAPPER metadata_wrapper;
DROP SCHEMA metadata;
DROP ROLE metadata_reader, metadata_member, metadata_maintainer, metadata_catalog_reader, metadata_owner;
