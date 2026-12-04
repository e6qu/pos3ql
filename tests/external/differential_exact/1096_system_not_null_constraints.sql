-- The not-null constraints of the system catalogs, and the descriptions,
-- identities and addresses of system relations, their columns and row types.
SELECT count(*), min(oid), max(oid) FROM pg_constraint
WHERE contype = 'n' AND connamespace = 'pg_catalog'::regnamespace;
SELECT conrelid::regclass, conname, conkey, contype, conislocal, connoinherit, convalidated, condeferrable
FROM pg_constraint WHERE connamespace = 'pg_catalog'::regnamespace AND contype = 'n'
ORDER BY conrelid::regclass::text, conname LIMIT 12;
SELECT pg_get_constraintdef(oid), pg_describe_object('pg_constraint'::regclass, oid, 0)
FROM pg_constraint WHERE contype = 'n' AND connamespace = 11 ORDER BY oid LIMIT 4;
SELECT * FROM pg_identify_object('pg_constraint'::regclass, 10125, 0);
SELECT * FROM pg_identify_object_as_address('pg_constraint'::regclass, 10125, 0);
SELECT * FROM pg_get_object_address('table constraint', '{pg_catalog,pg_class,pg_class_oid_not_null}', '{}');
SELECT pg_describe_object('pg_class'::regclass, 'pg_class'::regclass, 0);
SELECT pg_describe_object('pg_class'::regclass, 'pg_class'::regclass, 1);
SELECT pg_describe_object('pg_class'::regclass, 'pg_tables'::regclass, 2);
SELECT * FROM pg_identify_object('pg_class'::regclass, 'pg_tables'::regclass, 0);
SELECT * FROM pg_identify_object_as_address('pg_class'::regclass, 'pg_class'::regclass, 2);
SELECT pg_describe_object('pg_type'::regclass, 'pg_class'::regtype, 0);
SELECT pg_describe_object('pg_type'::regclass, 'pg_class[]'::regtype, 0);
SELECT * FROM pg_identify_object('pg_type'::regclass, 'pg_class[]'::regtype, 0);
