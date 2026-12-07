-- A WITH query a write reads more than once runs once, each row computed
-- when a reader first pulls it: the INSERT writes each row its source
-- returns before the source pulls the next, so a function the WITH query
-- calls sees the rows written before it, and a later reader (an aggregate,
-- a filter, a grouping) reads the rows the first one computed.
CREATE TABLE s (k int);
INSERT INTO s VALUES (1), (2), (3);
CREATE TABLE t (n int);
CREATE TABLE t2 (k int, n int);
CREATE TABLE u (n int PRIMARY KEY, hits int DEFAULT 0);
CREATE SEQUENCE q;
CREATE FUNCTION f() RETURNS int LANGUAGE sql VOLATILE AS $$ SELECT count(*)::int FROM t $$;
CREATE FUNCTION f2() RETURNS int LANGUAGE sql VOLATILE AS $$ SELECT count(*)::int FROM t2 $$;
CREATE FUNCTION fu() RETURNS int LANGUAGE sql VOLATILE AS $$ SELECT count(*)::int FROM u $$;
CREATE FUNCTION g() RETURNS int LANGUAGE sql VOLATILE AS $$ SELECT coalesce(sum(n), 0)::int FROM t2 $$;
CREATE FUNCTION fs() RETURNS int LANGUAGE sql STABLE AS $$ SELECT count(*)::int FROM t $$;
CREATE FUNCTION fp() RETURNS int LANGUAGE plpgsql VOLATILE AS $$ BEGIN RAISE NOTICE 'fp sees %', (SELECT count(*) FROM t); RETURN (SELECT count(*) FROM t); END $$;
CREATE FUNCTION fk(x int) RETURNS int LANGUAGE plpgsql VOLATILE AS $$ BEGIN RAISE NOTICE 'fk(%) sees % rows, sum %', x, (SELECT count(*) FROM t2), (SELECT sum(n) FROM t2); RETURN x; END $$;
CREATE FUNCTION cnt() RETURNS int LANGUAGE plpgsql VOLATILE AS $$ BEGIN RAISE NOTICE 'cnt sees %', (SELECT count(*) FROM t2); RETURN (SELECT count(*) FROM t2); END $$;
CREATE FUNCTION boom(int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN IF $1 > 2 THEN RAISE EXCEPTION 'boom %', $1; END IF; RETURN $1; END $$;
-- A row reader, then an aggregate that reads the rows it computed. (A
-- sorted later reader is covered by the library tests: with object storage
-- on, a retained reader does not sort, and the source still materializes.)
WITH c AS (SELECT f() AS n FROM s) INSERT INTO t SELECT n FROM c UNION ALL SELECT count(*) FROM c;
SELECT n FROM t ORDER BY n;
TRUNCATE t;
WITH c AS (SELECT fp() AS n FROM s) INSERT INTO t SELECT n FROM c UNION ALL SELECT count(*) FROM c;
SELECT n FROM t ORDER BY n;
TRUNCATE t;
-- A stable function sees the statement's snapshot.
WITH c AS (SELECT fs() AS n FROM s) INSERT INTO t SELECT n FROM c UNION ALL SELECT count(*) FROM c;
SELECT n FROM t ORDER BY n;
TRUNCATE t;
-- The aggregate first computes every row before anything is written.
WITH c AS (SELECT f() AS n FROM s) INSERT INTO t SELECT count(*) FROM c UNION ALL SELECT n FROM c;
SELECT n FROM t ORDER BY n;
TRUNCATE t;
-- A limited reader, and RETURNING.
WITH c AS (SELECT f() AS n FROM s) INSERT INTO t (SELECT n FROM c LIMIT 1) UNION ALL SELECT sum(n) FROM c;
SELECT n FROM t ORDER BY n;
TRUNCATE t;
WITH c AS (SELECT f() AS n FROM s) INSERT INTO t SELECT n FROM c UNION ALL SELECT count(*) FROM c RETURNING n;
TRUNCATE t;
-- Several readers, filters and groups.
WITH c AS (SELECT k, g() + k AS n FROM s) INSERT INTO t2 SELECT k, n FROM c UNION ALL SELECT 0, sum(n) FROM c;
SELECT * FROM t2 ORDER BY k, n;
TRUNCATE t2;
WITH c AS (SELECT k, f2() AS n FROM s) INSERT INTO t2 SELECT k, n FROM c UNION ALL SELECT k + 10, n FROM c UNION ALL SELECT 0, max(n) FROM c;
SELECT * FROM t2 ORDER BY k, n;
TRUNCATE t2;
WITH c AS (SELECT k, f2() AS n FROM s) INSERT INTO t2 SELECT k, n FROM c WHERE k <> 2 UNION ALL SELECT 0, count(*) FROM c;
SELECT * FROM t2 ORDER BY k, n;
TRUNCATE t2;
WITH c AS (SELECT k, f() AS n FROM s) INSERT INTO t SELECT n FROM c WHERE k > 1 UNION ALL SELECT max(n) FROM c GROUP BY k % 2 UNION ALL SELECT n * 10 FROM c;
SELECT n FROM t ORDER BY n;
TRUNCATE t;
-- Sequence values, parameters, conflicts, failures and savepoints.
WITH c AS (SELECT f() * 100 + nextval('q')::int AS n FROM s) INSERT INTO t SELECT n FROM c UNION ALL SELECT count(*) FROM c;
SELECT n FROM t ORDER BY n;
TRUNCATE t;
WITH c AS (SELECT boom(k) + f() AS n FROM s) INSERT INTO t SELECT n FROM c UNION ALL SELECT count(*) FROM c;
SELECT count(*) FROM t;
PREPARE p(int) AS WITH c AS (SELECT f() + $1 AS n FROM s) INSERT INTO t SELECT n FROM c UNION ALL SELECT count(*) + $1 FROM c;
EXECUTE p(100);
SELECT n FROM t ORDER BY n;
TRUNCATE t;
WITH c AS (SELECT fu() AS n FROM s) INSERT INTO u (n) SELECT n FROM c UNION ALL SELECT count(*) FROM c ON CONFLICT (n) DO UPDATE SET hits = u.hits + 1;
SELECT * FROM u ORDER BY n;
BEGIN;
WITH c AS (SELECT f() AS n FROM s) INSERT INTO t SELECT n FROM c UNION ALL SELECT count(*) FROM c;
SAVEPOINT a;
WITH c AS (SELECT f() AS n FROM s) INSERT INTO t SELECT n FROM c UNION ALL SELECT count(*) FROM c;
ROLLBACK TO a;
SELECT n FROM t ORDER BY n;
COMMIT;
TRUNCATE t;
-- Row triggers fire between the rows.
CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'trigger % sees %', NEW.n, (SELECT count(*) FROM t); RETURN NEW; END $$;
CREATE TRIGGER t_before BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg();
WITH c AS (SELECT fp() AS n FROM s) INSERT INTO t SELECT n FROM c UNION ALL SELECT count(*) FROM c;
SELECT n FROM t ORDER BY n;
DROP TRIGGER t_before ON t;
TRUNCATE t;
CREATE FUNCTION trga() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'after % sees %', NEW.n, (SELECT count(*) FROM t); RETURN NULL; END $$;
CREATE TRIGGER t_after AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION trga();
WITH c AS (SELECT fp() AS n FROM s) INSERT INTO t SELECT n FROM c UNION ALL SELECT count(*) FROM c;
DROP TRIGGER t_after ON t;
TRUNCATE t;
-- UPDATE ... FROM and DELETE ... USING read the WITH query whole before
-- they change a row, as a hash or merge join does; MERGE likewise.
INSERT INTO t2 VALUES (1, 10), (2, 20), (3, 30);
WITH c AS (SELECT k, fk(k) AS n FROM s) UPDATE t2 SET n = t2.n + c.n FROM c WHERE t2.k = c.k;
SELECT * FROM t2 ORDER BY k;
WITH c AS (SELECT k, fk(k) AS n FROM s) UPDATE t2 SET n = c.n FROM c WHERE t2.k = c.k AND cnt() >= 0 RETURNING t2.*, (SELECT sum(n) FROM c);
WITH c AS (SELECT k, fk(k) AS n FROM s) DELETE FROM t2 USING c WHERE t2.k = c.k AND c.k < 3;
SELECT * FROM t2 ORDER BY k;
TRUNCATE t2;
INSERT INTO t2 VALUES (1, 10), (2, 20), (3, 30);
WITH c AS (SELECT k, fk(k) AS n FROM s) MERGE INTO t2 USING c ON t2.k = c.k WHEN MATCHED THEN UPDATE SET n = t2.n + c.n;
WITH c AS (SELECT k + 2 AS k, fk(k) AS n FROM s) MERGE INTO t2 USING c ON t2.k = c.k WHEN MATCHED THEN UPDATE SET n = t2.n + c.n WHEN NOT MATCHED THEN INSERT VALUES (c.k, c.n);
SELECT * FROM t2 ORDER BY k;
TRUNCATE t2;
-- A data-modifying WITH query reads another WITH query row by row.
WITH c AS (SELECT k, cnt() AS n FROM s), w AS (INSERT INTO t2 SELECT k, n FROM c RETURNING n) SELECT * FROM w;
TRUNCATE t2;
WITH c AS (SELECT k, cnt() AS n FROM s), w AS (INSERT INTO t2 SELECT k, n FROM c UNION ALL SELECT 9, count(*) FROM c RETURNING n) SELECT n FROM w ORDER BY n;
SELECT * FROM t2 ORDER BY k, n;
TRUNCATE t2;
-- Rules that rewrite a statement with a WITH list into several queries.
CREATE TABLE r (n int);
CREATE RULE r_log AS ON INSERT TO r DO ALSO INSERT INTO t VALUES (NEW.n + 1000);
WITH c AS (SELECT f() AS n FROM s) INSERT INTO r SELECT n FROM c UNION ALL SELECT count(*) FROM c;
WITH c AS (SELECT 1 AS n) INSERT INTO r SELECT n FROM c;
SELECT count(*) FROM r;
SELECT count(*) FROM t;
DROP RULE r_log ON r;
CREATE RULE r_cond AS ON INSERT TO r WHERE NEW.n > 5 DO INSTEAD INSERT INTO t VALUES (NEW.n);
WITH c AS (SELECT 1 AS n) INSERT INTO r SELECT n FROM c;
DROP RULE r_cond ON r;
CREATE RULE r_instead AS ON INSERT TO r DO INSTEAD INSERT INTO t VALUES (NEW.n + 2000);
WITH c AS (SELECT 1 AS n) INSERT INTO r SELECT n FROM c;
DROP RULE r_instead ON r;
CREATE RULE r_nothing AS ON INSERT TO r DO INSTEAD NOTHING;
WITH c AS (SELECT 1 AS n) INSERT INTO r SELECT n FROM c;
DROP RULE r_nothing ON r;
CREATE RULE r_notify AS ON INSERT TO r DO ALSO NOTIFY r_channel;
WITH c AS (SELECT 1 AS n) INSERT INTO r SELECT n FROM c;
DROP RULE r_notify ON r;
CREATE RULE r_both AS ON UPDATE TO r DO ALSO DELETE FROM t WHERE n = OLD.n;
WITH c AS (SELECT 1 AS n) UPDATE r SET n = c.n FROM c;
DROP RULE r_both ON r;
SELECT n FROM r ORDER BY n;
SELECT n FROM t ORDER BY n;
