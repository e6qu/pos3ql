-- pg_rewrite's built-in rules: every system view's _RETURN rule and
-- pg_settings' update rules, with their ev_qual and ev_action, rule and view
-- definitions in plain and pretty form, and their identities and addresses.
SELECT count(*), count(*) FILTER (WHERE rulename = '_RETURN')
FROM pg_rewrite r JOIN pg_class c ON c.oid = r.ev_class WHERE c.relnamespace = 'pg_catalog'::regnamespace;
SELECT c.relname FROM pg_class c WHERE c.relkind = 'v' AND c.relnamespace = 11
AND NOT EXISTS (SELECT FROM pg_rewrite r WHERE r.ev_class = c.oid) ORDER BY 1;
SELECT r.oid, rulename, ev_class::regclass, ev_type, ev_enabled, is_instead, ev_qual = '<>' AS unconditional
FROM pg_rewrite r WHERE ev_class = 'pg_settings'::regclass ORDER BY oid;
SELECT quote_literal(pg_get_expr(ev_qual, ev_class)) FROM pg_rewrite WHERE oid = 12109;
SELECT pg_get_ruledef(12108), pg_get_ruledef(12109);
SELECT pg_get_ruledef(12108, true), pg_get_ruledef(12109, true);
SELECT substr(pg_get_ruledef(12003), 1, 200);
SELECT substr(pg_get_ruledef(12003, true), 1, 200);
SELECT md5(string_agg(pg_get_ruledef(r.oid), '' ORDER BY r.oid)),
       md5(string_agg(pg_get_ruledef(r.oid, true), '' ORDER BY r.oid))
FROM pg_rewrite r JOIN pg_class c ON c.oid = r.ev_class WHERE c.relnamespace = 11;
SELECT md5(string_agg(pg_get_viewdef(oid, true), '' ORDER BY oid))
FROM pg_class WHERE relnamespace = 11 AND relkind = 'v';
SELECT pg_get_viewdef('pg_roles'::regclass, 0) = pg_get_viewdef('pg_roles'::regclass, true);
SET search_path = public;
SELECT substr(pg_get_ruledef(12017, true), 1, 60);
SELECT pg_get_ruledef(12108, true);
RESET search_path;
SELECT schemaname, tablename, rulename FROM pg_rules ORDER BY 1, 2, 3;
SELECT pg_describe_object('pg_rewrite'::regclass, 12108, 0);
SELECT * FROM pg_identify_object('pg_rewrite'::regclass, 12003, 0);
SELECT * FROM pg_identify_object_as_address('pg_rewrite'::regclass, 12109, 0);
SELECT pg_get_object_address('rule', '{pg_catalog,pg_settings,pg_settings_n}', '{}');
CREATE TABLE rt (a int);
CREATE RULE rr AS ON UPDATE TO rt WHERE old.a > 5 DO ALSO NOTHING;
CREATE VIEW rv AS SELECT a FROM rt;
SELECT rulename, ev_qual = '<>' AS unconditional, ev_action = '<>' AS nothing, ev_qual IS NULL, ev_action IS NULL
FROM pg_rewrite WHERE ev_class IN ('rt'::regclass, 'rv'::regclass) ORDER BY 1;
SELECT relname, relhasrules FROM pg_class
WHERE oid IN ('pg_settings'::regclass, 'pg_roles'::regclass, 'rt'::regclass) ORDER BY 1;
