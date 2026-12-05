-- information_schema's views and tables are pg_class relations with their row
-- types, columns and _RETURN rules; regclass, regtype, pg_views,
-- pg_get_viewdef and descriptions cover them.
SELECT relkind, count(*), count(*) FILTER (WHERE relacl IS NULL)
FROM pg_class WHERE relnamespace = 'information_schema'::regnamespace GROUP BY 1 ORDER BY 1;
SELECT oid, relname, relkind, reltype::regtype, relnatts, relhasrules, relacl
FROM pg_class WHERE relnamespace = 'information_schema'::regnamespace AND relkind = 'r' ORDER BY oid;
SELECT md5(string_agg(oid || ':' || relname || ':' || relkind::text || ':' || relnatts || ':' || coalesce(relacl::text, '-'), ',' ORDER BY oid))
FROM pg_class WHERE relnamespace = 'information_schema'::regnamespace;
SELECT typtype, typcategory, count(*) FROM pg_type
WHERE typnamespace = 'information_schema'::regnamespace GROUP BY 1, 2 ORDER BY 1, 2;
SELECT oid, typname, typtype, typrelid::regclass, typarray::regtype, typelem::regtype
FROM pg_type WHERE typrelid = 'information_schema.sql_features'::regclass
   OR typelem = 'information_schema.sql_features'::regtype ORDER BY oid;
SELECT 'information_schema.tables'::regclass::oid, 'information_schema.columns'::regtype::oid,
       'information_schema.columns[]'::regtype, 13381::regclass, 13383::regtype, 13382::regtype;
SELECT attnum, attname, atttypid::regtype, attlen, attnotnull
FROM pg_attribute WHERE attrelid = 'information_schema.sql_parts'::regclass ORDER BY attnum;
SELECT count(*), count(*) FILTER (WHERE attnum < 0)
FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
WHERE c.relnamespace = 'information_schema'::regnamespace;
SELECT count(*) FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
WHERE c.relnamespace = 'information_schema'::regnamespace AND c.relkind = 'v' AND a.attnum < 0;
SELECT r.rulename, r.ev_type, r.ev_enabled, r.is_instead, count(*)
FROM pg_rewrite r JOIN pg_class c ON c.oid = r.ev_class
WHERE c.relnamespace = 'information_schema'::regnamespace GROUP BY 1, 2, 3, 4 ORDER BY 1;
SELECT pg_describe_object('pg_rewrite'::regclass, 13384, 0);
SELECT * FROM pg_identify_object('pg_class'::regclass, 'information_schema.tables'::regclass, 0);
SELECT * FROM pg_identify_object('pg_type'::regclass, 'information_schema.tables'::regtype, 0);
SELECT pg_describe_object('pg_class'::regclass, 'information_schema.sql_sizing'::regclass, 0);
SELECT count(*), count(*) FILTER (WHERE definition LIKE ' SELECT%')
FROM pg_views WHERE schemaname = 'information_schema';
SELECT viewname, viewowner FROM pg_views WHERE schemaname = 'information_schema' ORDER BY 1 LIMIT 5;
SELECT pg_get_viewdef('information_schema.information_schema_catalog_name'::regclass);
SELECT pg_get_viewdef('information_schema.information_schema_catalog_name'::regclass, true);
SELECT md5(string_agg(pg_get_viewdef(c.oid, true), '' ORDER BY c.oid))
FROM pg_class c WHERE c.relnamespace = 'information_schema'::regnamespace AND c.relkind = 'v';
SELECT md5(string_agg(pg_get_ruledef(r.oid), '' ORDER BY r.oid))
FROM pg_rewrite r JOIN pg_class c ON c.oid = r.ev_class
WHERE c.relnamespace = 'information_schema'::regnamespace;
SELECT obj_description('information_schema.tables'::regclass, 'pg_class');
SELECT count(*), count(*) FILTER (WHERE is_supported = 'YES') FROM information_schema.sql_features;
SELECT sizing_id, sizing_name, supported_value FROM information_schema.sql_sizing ORDER BY 1 LIMIT 4;
SELECT * FROM information_schema.sql_parts ORDER BY feature_id;
SELECT implementation_info_id, implementation_info_name FROM information_schema.sql_implementation_info ORDER BY 1;
SELECT catalog_name = current_database() FROM information_schema.information_schema_catalog_name;
SELECT table_name, table_type FROM information_schema.tables
WHERE table_schema = 'information_schema' ORDER BY 1 LIMIT 6;
SELECT 'information_schema._sql_parts'::regtype::oid, to_regtype('information_schema.__pg_user_mappings'),
       to_regtype('tables'), to_regtype('information_schema._tables[]');
SET search_path = information_schema, public;
SELECT 'tables'::regtype::oid, '_tables'::regtype, 'tables[]'::regtype::oid, 'sql_sizing'::regtype;
RESET search_path;
SELECT * FROM pg_identify_object('pg_type'::regclass, 'information_schema.columns[]'::regtype, 0);
SELECT pg_describe_object('pg_type'::regclass, 'information_schema.sql_parts'::regtype, 0),
       pg_describe_object('pg_type'::regclass, 'information_schema._sql_parts'::regtype, 0);
SELECT * FROM pg_identify_object_as_address('pg_type'::regclass, 'information_schema.views'::regtype, 0);
