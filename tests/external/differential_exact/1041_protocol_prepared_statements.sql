-- Statements prepared with the extended protocol's Parse share one namespace
-- with SQL PREPARE: pg_prepared_statements lists both with their source
-- text, parameter and result types (NULL for a statement returning no
-- rows), origin and plan counts; EXECUTE, DEALLOCATE and Close reach either.
CREATE SCHEMA prepared_catalog;
SET search_path = prepared_catalog, public;
CREATE TABLE pt (a int, b text);
SELECT $1::int + 1 AS x, $2::text \parse p_select
INSERT INTO pt VALUES ($1, $2) \parse p_insert
INSERT INTO pt VALUES ($1, $2) RETURNING a \parse p_returning
SELECT \parse p_empty
SELECT * FROM pt WHERE a = $1 \parse p_infer
SHOW search_path \parse p_show
PREPARE s_sql(int) AS SELECT $1;
SELECT name, statement, parameter_types, result_types, from_sql, generic_plans, custom_plans FROM pg_prepared_statements ORDER BY name;
\bind_named p_insert 1 one \g
\bind_named p_select 5 x \g
\bind_named p_select 6 y \g
\bind_named p_infer 1 \g
SELECT name, generic_plans, custom_plans FROM pg_prepared_statements ORDER BY name;
SELECT 1 \parse s_sql
PREPARE p_select AS SELECT 2;
EXECUTE p_select(1, 'a');
EXECUTE p_insert(2, 'two');
\bind_named s_sql 7 \g
DEALLOCATE p_insert;
\close_prepared s_sql
SELECT name, from_sql FROM pg_prepared_statements ORDER BY name;
DEALLOCATE ALL;
SELECT count(*) FROM pg_prepared_statements;
\bind_named p_select 5 x \g
DEALLOCATE nonesuch;
SELECT a, b FROM pt ORDER BY a;
DROP SCHEMA prepared_catalog CASCADE;
