-- ON CONFLICT checks its arbiter indexes in index OID order, as
-- ExecCheckIndexConstraints does: for each it tests a partial index's
-- predicate on the proposed row, computes the proposed row's key once, and
-- computes an existing row's key only for rows the index finds under that
-- key, stopping at the first conflict. Indexes that are not arbiters are not
-- consulted. A row without a conflict is then inserted, computing every
-- index's key. Notices from the key and predicate functions show each call.
CREATE FUNCTION k(i int) RETURNS int LANGUAGE plpgsql IMMUTABLE
  AS $$ BEGIN RAISE NOTICE 'k(%)', i; RETURN i; END $$;
CREATE FUNCTION p(i int) RETURNS bool LANGUAGE plpgsql IMMUTABLE
  AS $$ BEGIN RAISE NOTICE 'p(%)', i; RETURN i > 0; END $$;
CREATE TABLE t (a int, b int);
INSERT INTO t VALUES (1, 1), (3, 3), (4, 4), (6, 5), (7, 7);
CREATE INDEX ti ON t (k(a));
CREATE UNIQUE INDEX tu ON t (k(b));
CREATE UNIQUE INDEX tp ON t (k(a + 100)) WHERE p(b);
-- Without a target every unique index arbitrates.
INSERT INTO t VALUES (11, 7) ON CONFLICT DO NOTHING;
INSERT INTO t VALUES (12, 12) ON CONFLICT DO NOTHING;
INSERT INTO t VALUES (3, 50) ON CONFLICT DO NOTHING;
-- An expression target infers only its index.
INSERT INTO t VALUES (13, 7) ON CONFLICT (k(b)) DO NOTHING;
INSERT INTO t VALUES (3, 50) ON CONFLICT (k(b)) DO NOTHING;
INSERT INTO t VALUES (13, 7) ON CONFLICT (k(b)) DO UPDATE SET b = excluded.b;
-- A partial index arbitrates when the target's WHERE implies its predicate;
-- the predicate is still tested on the proposed row.
INSERT INTO t VALUES (3, 51) ON CONFLICT (k(a + 100)) WHERE p(b) DO NOTHING;
INSERT INTO t VALUES (3, -1) ON CONFLICT (k(a + 100)) WHERE p(b) DO NOTHING;
-- Rows of the same statement conflict through the rows it inserted.
INSERT INTO t VALUES (20, 20), (21, 20), (20, 22) ON CONFLICT DO NOTHING;
INSERT INTO t VALUES (30, 30), (31, 30) ON CONFLICT (k(b)) DO UPDATE SET a = excluded.a;
INSERT INTO t VALUES (30, 30), (31, 31) ON CONFLICT (k(b)) DO UPDATE SET a = excluded.a;
-- DO UPDATE ... WHERE reads the conflicting row once.
INSERT INTO t VALUES (13, 7) ON CONFLICT (k(b)) DO UPDATE SET a = excluded.a + 1
  WHERE t.a > 100;
INSERT INTO t VALUES (13, 4) ON CONFLICT (k(b)) DO UPDATE SET b = t.b
  WHERE t.a < 100 RETURNING *;
SELECT * FROM t ORDER BY a, b;
-- Inside a transaction the rows of earlier statements are own writes.
BEGIN;
INSERT INTO t VALUES (40, 40);
INSERT INTO t VALUES (41, 40) ON CONFLICT DO NOTHING;
UPDATE t SET b = 41 WHERE a = 40;
INSERT INTO t VALUES (42, 40) ON CONFLICT DO NOTHING;
INSERT INTO t VALUES (42, 41) ON CONFLICT DO NOTHING;
DELETE FROM t WHERE a = 40;
INSERT INTO t VALUES (43, 41) ON CONFLICT DO NOTHING;
ROLLBACK;
DROP TABLE t;
-- A plain key with a smaller OID finds the conflict before any key is
-- computed; ON CONSTRAINT names one arbiter.
CREATE TABLE u (a int CONSTRAINT u_a UNIQUE, b int);
CREATE UNIQUE INDEX ue ON u (k(b));
INSERT INTO u VALUES (1, 1);
INSERT INTO u VALUES (1, 2) ON CONFLICT DO NOTHING;
INSERT INTO u VALUES (2, 1) ON CONFLICT DO NOTHING;
INSERT INTO u VALUES (2, 1) ON CONFLICT ON CONSTRAINT u_a DO NOTHING;
INSERT INTO u VALUES (1, 3) ON CONFLICT ON CONSTRAINT u_a DO UPDATE SET b = excluded.b;
INSERT INTO u VALUES (1, 3) ON CONFLICT (a) DO NOTHING;
SELECT * FROM u ORDER BY a;
DROP TABLE u;
-- An expression index older than a deferrable constraint is checked first;
-- one younger is never reached.
CREATE TABLE d (a int, b int);
CREATE UNIQUE INDEX de ON d (k(a));
ALTER TABLE d ADD CONSTRAINT db UNIQUE (b) DEFERRABLE;
CREATE UNIQUE INDEX dl ON d (k(a + 1000));
INSERT INTO d VALUES (1, 1);
INSERT INTO d VALUES (1, 2) ON CONFLICT DO NOTHING;
INSERT INTO d VALUES (2, 2) ON CONFLICT DO NOTHING;
INSERT INTO d VALUES (1, 2) ON CONFLICT (k(a)) DO NOTHING;
INSERT INTO d VALUES (1, 2) ON CONFLICT (k(a + 1000)) DO NOTHING;
DROP TABLE d;
-- NULLS NOT DISTINCT keys meet on NULL.
CREATE TABLE n (a int, b int);
CREATE UNIQUE INDEX nn ON n (k(b)) NULLS NOT DISTINCT;
INSERT INTO n VALUES (1, NULL), (2, 2);
INSERT INTO n VALUES (3, NULL) ON CONFLICT DO NOTHING;
INSERT INTO n VALUES (3, NULL) ON CONFLICT (k(b)) DO UPDATE SET a = excluded.a;
SELECT * FROM n ORDER BY a;
DROP TABLE n;
-- A collation of the index decides equality.
CREATE TABLE c (a int, s text);
CREATE UNIQUE INDEX cs ON c (lower(s) COLLATE "C");
INSERT INTO c VALUES (1, 'Ab');
INSERT INTO c VALUES (2, 'aB') ON CONFLICT DO NOTHING;
INSERT INTO c VALUES (2, 'aB') ON CONFLICT (lower(s)) DO UPDATE SET a = excluded.a;
SELECT * FROM c ORDER BY a;
DROP TABLE c;
-- A partitioned table's partition checks its own indexes.
CREATE TABLE pt (a int, b int) PARTITION BY RANGE (a);
CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (100);
CREATE TABLE pt2 PARTITION OF pt FOR VALUES FROM (100) TO (200);
CREATE UNIQUE INDEX ptu ON pt (a, k(b));
INSERT INTO pt VALUES (1, 1), (101, 1);
INSERT INTO pt VALUES (1, 1) ON CONFLICT DO NOTHING;
INSERT INTO pt VALUES (101, 2) ON CONFLICT DO NOTHING;
INSERT INTO pt VALUES (101, 1) ON CONFLICT (a, k(b)) DO UPDATE SET b = excluded.b + 1;
-- A partition with its own column order arbitrates on its clone.
CREATE TABLE pt3 (b int, a int);
ALTER TABLE pt ATTACH PARTITION pt3 FOR VALUES FROM (200) TO (300);
INSERT INTO pt VALUES (201, 1);
INSERT INTO pt VALUES (201, 1) ON CONFLICT (a, k(b)) DO UPDATE SET b = excluded.b + 1;
INSERT INTO pt VALUES (201, 3) ON CONFLICT DO NOTHING;
SELECT * FROM pt ORDER BY a, b;
DROP TABLE pt;
-- A partitioned table's primary key arbitrates through each partition's key.
CREATE TABLE pq (a int PRIMARY KEY, b int) PARTITION BY RANGE (a);
CREATE TABLE pq1 PARTITION OF pq FOR VALUES FROM (0) TO (100);
CREATE TABLE pq2 (b int, a int NOT NULL);
ALTER TABLE pq ATTACH PARTITION pq2 FOR VALUES FROM (100) TO (200);
INSERT INTO pq VALUES (1, 1), (101, 1);
INSERT INTO pq VALUES (1, 2), (101, 2) ON CONFLICT (a) DO UPDATE SET b = excluded.b;
INSERT INTO pq VALUES (1, 3), (102, 3) ON CONFLICT ON CONSTRAINT pq_pkey DO NOTHING;
SELECT * FROM pq ORDER BY a;
DROP TABLE pq;
-- An exclusion constraint arbitrates for DO NOTHING.
CREATE TABLE x (a int, b int, CONSTRAINT xe EXCLUDE USING btree (a WITH =));
INSERT INTO x VALUES (1, 1), (2, 2);
INSERT INTO x VALUES (1, 3) ON CONFLICT DO NOTHING;
INSERT INTO x VALUES (5, 3) ON CONFLICT ON CONSTRAINT xe DO NOTHING;
INSERT INTO x VALUES (2, 3) ON CONFLICT ON CONSTRAINT xe DO NOTHING;
SELECT * FROM x ORDER BY a;
DROP TABLE x;
DROP FUNCTION k(int);
DROP FUNCTION p(int);
