-- PREPARE types a parameter where its first use decides, including inside
-- a FROM subquery, before the subquery's output is described; a declared
-- parameter types the parameters it is combined with.
CREATE SCHEMA prepare_derived;
SET search_path = prepare_derived;
CREATE TABLE pt (a int, b text);
PREPARE p1 AS SELECT * FROM (SELECT $1 + 1 AS x) s;
EXECUTE p1(4);
PREPARE p2 AS SELECT x FROM (SELECT $1 AS x) s WHERE x = 3;
EXECUTE p2(3);
PREPARE p3 AS SELECT * FROM (SELECT a FROM pt WHERE a = $1) s, (SELECT $1 || 'x' AS y) q;
PREPARE p4 AS SELECT * FROM (SELECT $1) s(x) WHERE x > 2;
PREPARE p5(int) AS SELECT * FROM (SELECT $1 + $2 AS x) s;
PREPARE p6(int) AS SELECT $1 + $2;
PREPARE p7(int) AS SELECT * FROM (SELECT $2 + $1 AS x) s;
PREPARE p8 AS SELECT * FROM (SELECT $1::int + $2 AS x) s;
PREPARE p9(int) AS SELECT * FROM (SELECT $1 + $2 AS x) s WHERE x > $3;
PREPARE p10(int) AS SELECT * FROM (SELECT $1 + $2 AS x) s, LATERAL (SELECT $2 * 2) q;
PREPARE p11(int) AS WITH w AS (SELECT $1 + $2 AS x) SELECT * FROM w;
PREPARE p12(int) AS SELECT (SELECT $1 + $2);
EXECUTE p9(1, 2, 0);
SELECT name, parameter_types FROM pg_prepared_statements ORDER BY name;
DEALLOCATE ALL;
RESET search_path;
DROP SCHEMA prepare_derived CASCADE;
