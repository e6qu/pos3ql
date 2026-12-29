CREATE SCHEMA type_info;
CREATE ROLE type_info_reader;
CREATE ROLE type_info_member;
CREATE ROLE type_info_observer;
GRANT type_info_reader TO type_info_member;
GRANT USAGE ON SCHEMA type_info TO PUBLIC;

CREATE TYPE type_info.mood AS ENUM ('ready', 'busy');
CREATE DOMAIN type_info.label AS varchar(7) NOT NULL;
CREATE DOMAIN type_info.moods AS type_info.mood[];
CREATE TYPE type_info.message AS (
    label type_info.label,
    obsolete integer,
    tags text[] COLLATE "C",
    quantity numeric(6,2),
    wait interval day to second(2),
    history type_info.mood[]
);
ALTER TYPE type_info.message DROP ATTRIBUTE obsolete;
CREATE TABLE type_info.messages (
    payload type_info.message[],
    labels type_info.label[],
    domain_array type_info.moods,
    ranks integer[],
    caption varchar(10)
);
CREATE TABLE type_info.private_messages (payload type_info.message[]);
CREATE FUNCTION type_info.echo(input integer[]) RETURNS integer[]
    LANGUAGE sql AS 'SELECT $1';
CREATE FUNCTION type_info.secret(input text[]) RETURNS text[]
    LANGUAGE sql AS 'SELECT $1';
CREATE PROCEDURE type_info.record_values(input integer[])
    LANGUAGE plpgsql AS 'BEGIN NULL; END';
REVOKE EXECUTE ON FUNCTION type_info.secret(text[]) FROM PUBLIC;
REVOKE USAGE ON TYPE type_info.message FROM PUBLIC;
REVOKE USAGE ON DOMAIN type_info.moods FROM PUBLIC;
GRANT USAGE ON TYPE type_info.message TO type_info_reader WITH GRANT OPTION;
GRANT USAGE ON DOMAIN type_info.moods TO type_info_reader;
GRANT SELECT (payload, labels, domain_array) ON type_info.messages TO type_info_reader;

SELECT * FROM information_schema.attributes
 WHERE udt_schema = 'type_info' ORDER BY udt_name, ordinal_position;
SELECT * FROM information_schema.user_defined_types
 WHERE user_defined_type_schema = 'type_info' ORDER BY user_defined_type_name;
SELECT * FROM information_schema.udt_privileges
 WHERE udt_schema = 'type_info' ORDER BY udt_name, grantor, grantee;
SELECT * FROM information_schema.role_udt_grants
 WHERE udt_schema = 'type_info' ORDER BY udt_name, grantor, grantee;
SELECT domain_name, data_type, udt_schema, udt_name, dtd_identifier
  FROM information_schema.domains WHERE domain_schema = 'type_info' ORDER BY domain_name;
SELECT domain_name, udt_schema, udt_name FROM information_schema.domain_udt_usage
 WHERE domain_schema = 'type_info' ORDER BY domain_name;
SELECT object_type, split_part(object_name, '_', 1), dtd_identifier
  FROM information_schema.data_type_privileges
 WHERE object_schema = 'type_info' ORDER BY 1, 2, 3;
SELECT object_type, split_part(object_name, '_', 1), collection_type_identifier,
       data_type, collation_schema, collation_name, udt_schema, udt_name, dtd_identifier,
       character_maximum_length, numeric_precision
  FROM information_schema.element_types WHERE object_schema = 'type_info'
 ORDER BY 1, 2, 3;
SELECT character_set_name, character_repertoire, form_of_use, default_collate_catalog,
       (default_collate_schema IS NULL) = (default_collate_name IS NULL) AS collation_pair
  FROM information_schema.character_sets;

SET ROLE type_info_member;
SELECT attribute_name, ordinal_position, is_nullable FROM information_schema.attributes
 WHERE udt_schema = 'type_info' ORDER BY ordinal_position;
SELECT user_defined_type_name FROM information_schema.user_defined_types
 WHERE user_defined_type_schema = 'type_info' ORDER BY 1;
SELECT udt_name, grantee, is_grantable FROM information_schema.role_udt_grants
 WHERE udt_schema = 'type_info' ORDER BY 1, 2;
SELECT object_type, split_part(object_name, '_', 1), collection_type_identifier, udt_name
  FROM information_schema.element_types WHERE object_schema = 'type_info' ORDER BY 1, 2, 3;
RESET ROLE;

SET ROLE type_info_observer;
SELECT has_type_privilege(0::oid, 'USAGE') IS NULL AS missing_type;
SELECT has_type_privilege('information_schema.sql_identifier'::regtype, 'USAGE') AS builtin_domain;
SELECT domain_name FROM information_schema.domains
 WHERE domain_schema = 'information_schema' ORDER BY domain_name;
SELECT count(*) FROM information_schema.attributes WHERE udt_schema = 'type_info';
SELECT count(*) FROM information_schema.user_defined_types
 WHERE user_defined_type_schema = 'type_info';
SELECT udt_name, grantee FROM information_schema.udt_privileges
 WHERE udt_schema = 'type_info' ORDER BY 1, 2;
SELECT count(*) FROM information_schema.role_udt_grants WHERE udt_schema = 'type_info';
SELECT domain_name FROM information_schema.domains
 WHERE domain_schema = 'type_info' ORDER BY 1;
SELECT count(*) FROM information_schema.domain_udt_usage WHERE domain_schema = 'type_info';
SELECT object_type, split_part(object_name, '_', 1), dtd_identifier
  FROM information_schema.data_type_privileges WHERE object_schema = 'type_info' ORDER BY 1, 2, 3;
RESET ROLE;

BEGIN;
ALTER TYPE type_info.message ADD ATTRIBUTE extra integer[];
REVOKE USAGE ON TYPE type_info.message FROM type_info_reader;
SET LOCAL ROLE type_info_member;
SELECT count(*) FROM information_schema.attributes WHERE udt_schema = 'type_info';
ROLLBACK;
SET ROLE type_info_member;
SELECT attribute_name FROM information_schema.attributes
 WHERE udt_schema = 'type_info' ORDER BY ordinal_position;
RESET ROLE;

DROP TABLE type_info.messages, type_info.private_messages;
DROP PROCEDURE type_info.record_values(integer[]);
DROP FUNCTION type_info.echo(integer[]), type_info.secret(text[]);
DROP TYPE type_info.message;
DROP DOMAIN type_info.label, type_info.moods;
DROP TYPE type_info.mood;
DROP SCHEMA type_info;
DROP ROLE type_info_member, type_info_reader, type_info_observer;
