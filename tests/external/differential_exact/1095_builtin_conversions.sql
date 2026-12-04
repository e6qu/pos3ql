-- pg_catalog's built-in conversions: their pg_conversion rows, shipped
-- descriptions, object identities and addresses, search-path visibility,
-- comments on them (rolled back, as they persist) and a refused DROP.
SELECT count(*), min(oid), max(oid) FROM pg_conversion WHERE oid < 16384;
SELECT conname, conforencoding, contoencoding, conproc, condefault, connamespace::regnamespace, conowner::regrole
FROM pg_conversion WHERE oid IN (4402, 4531) OR conname LIKE 'utf8_to_iso_8859_%' ORDER BY conname;
SELECT c.conname, d.description FROM pg_conversion c
JOIN pg_description d ON d.objoid = c.oid AND d.classoid = 'pg_conversion'::regclass
ORDER BY c.oid LIMIT 3;
SELECT pg_describe_object('pg_conversion'::regclass, 4402, 0);
SELECT * FROM pg_identify_object('pg_conversion'::regclass, 4402, 0);
SELECT * FROM pg_identify_object_as_address('pg_conversion'::regclass, 4402, 0);
SELECT * FROM pg_get_object_address('conversion', '{utf8_to_iso_8859_1}', '{}');
SELECT * FROM pg_get_object_address('conversion', '{nope}', '{}');
SELECT * FROM pg_get_object_address('conversion', '{nope,utf8_to_iso_8859_1}', '{}');
SELECT * FROM pg_get_object_address('conversion', '{a,b,c}', '{}');
SELECT pg_conversion_is_visible(4402), obj_description(4402, 'pg_conversion');
DROP CONVERSION utf8_to_iso_8859_1;
DROP CONVERSION pg_catalog.utf8_to_iso_8859_1;
BEGIN;
COMMENT ON CONVERSION utf8_to_iso_8859_1 IS 'mine';
SELECT obj_description(oid, 'pg_conversion') FROM pg_conversion WHERE conname = 'utf8_to_iso_8859_1';
COMMENT ON CONVERSION utf8_to_iso_8859_1 IS NULL;
SELECT obj_description(oid, 'pg_conversion') FROM pg_conversion WHERE conname = 'utf8_to_iso_8859_1';
ROLLBACK;
SELECT obj_description(oid, 'pg_conversion') FROM pg_conversion WHERE conname = 'utf8_to_iso_8859_1';
CREATE SCHEMA cs;
CREATE CONVERSION cs.utf8_to_iso_8859_1 FOR 'UTF8' TO 'LATIN1' FROM utf8_to_iso8859_1;
SELECT pg_conversion_is_visible(oid), connamespace::regnamespace FROM pg_conversion
WHERE conname = 'utf8_to_iso_8859_1' ORDER BY 2;
SET search_path = cs, pg_catalog;
SELECT pg_conversion_is_visible(oid), connamespace::regnamespace FROM pg_conversion
WHERE conname = 'utf8_to_iso_8859_1' ORDER BY 2;
DROP CONVERSION utf8_to_iso_8859_1;
RESET search_path;
DROP SCHEMA cs CASCADE;
SELECT collname, obj_description(oid, 'pg_collation') FROM pg_collation
WHERE oid IN (100, 950, 951) ORDER BY oid;
