-- A volatile call in a grouped or windowed query's WHERE runs once per input
-- row, as PostgreSQL reads the input once; a WHERE runs its cheap conditions
-- before its routine calls; and a WITH query an INSERT source reads more than
-- once runs its calls as its first reader pulls each row, the later readers
-- reading the same rows.
CREATE SCHEMA single_read;
SET search_path = single_read, public;
CREATE TABLE s (g int, h int);
INSERT INTO s VALUES (1, 10), (2, 20), (3, 30), (3, 31);
CREATE TABLE t (tag text, a bigint);
CREATE TABLE seen (tag text, a bigint);
CREATE FUNCTION n() RETURNS bigint LANGUAGE plpgsql AS $$BEGIN RETURN (SELECT count(*) FROM t); END$$;
CREATE FUNCTION obs(tag text) RETURNS boolean LANGUAGE plpgsql AS $$BEGIN INSERT INTO seen VALUES (tag, (SELECT count(*) FROM t)); RETURN true; END$$;
CREATE FUNCTION odd(x int) RETURNS boolean LANGUAGE plpgsql AS $$BEGIN INSERT INTO seen VALUES ('odd', (SELECT count(*) FROM t)); RETURN x % 2 = 1; END$$;
SELECT max(h) FROM s WHERE obs('select') GROUP BY g ORDER BY 1;
INSERT INTO t SELECT 'max', max(h) FROM s WHERE obs('insert') GROUP BY g;
INSERT INTO t SELECT 'keys', g FROM s WHERE obs('keys') GROUP BY g;
SELECT g, count(*) FROM s WHERE obs('sets') GROUP BY GROUPING SETS ((g), ()) ORDER BY 1, 2;
SELECT g, count(*) OVER () FROM s WHERE obs('window') ORDER BY g;
SELECT count(*) FROM s a JOIN s b ON a.g = b.g WHERE obs('join') GROUP BY a.g ORDER BY 1;
SELECT g FROM s WHERE g > 1 AND obs('mixed') GROUP BY g ORDER BY g;
SELECT g FROM s WHERE obs('cheap') AND h = 20;
SELECT g FROM s x WHERE x.g IN (SELECT y.g FROM s y WHERE y.h = x.h AND obs('in')) ORDER BY g;
INSERT INTO t SELECT 'in', g FROM s x WHERE x.g IN (SELECT y.g FROM s y WHERE y.h = x.h AND obs('insert in'));
WITH c AS (SELECT n() AS v FROM s) INSERT INTO t SELECT 'c1', v FROM c UNION ALL SELECT 'c2', v FROM c;
WITH c AS (SELECT g FROM s WHERE obs('cte')) INSERT INTO t SELECT 'w1', g FROM c UNION ALL SELECT 'w2', g + 100 FROM c WHERE g > 1;
WITH c AS (SELECT g, n() AS v FROM s WHERE odd(g)) INSERT INTO t SELECT 'o1', v FROM c UNION ALL SELECT 'o2', g FROM c UNION ALL SELECT 'o3', v FROM c;
SELECT tag, a FROM t ORDER BY tag, a;
SELECT tag, a, count(*) FROM seen GROUP BY tag, a ORDER BY tag, a;
DROP SCHEMA single_read CASCADE;
