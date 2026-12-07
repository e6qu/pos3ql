-- UPDATE ... FROM and DELETE ... USING over tables never analyzed, joined by
-- equalities of expressions (casts, arithmetic, functions, COLLATE) rather
-- than plain columns. Each target row joins at most one FROM row.
CREATE TABLE xa (id int, a int, s text, t text COLLATE "C", n numeric);
CREATE TABLE xb (id int, a bigint, s varchar(10), t text, n numeric(10,3));
INSERT INTO xa VALUES
  (1, 1, 'one', 'Ab', 1.5), (2, 2, 'two', 'ab', 2),
  (3, 3, 'three', 'B', NULL), (4, NULL, NULL, NULL, 4.25),
  (5, 5, 'five ', 'c', 5), (6, 6, 'Six', 'D', 6.0);
INSERT INTO xb VALUES
  (10, 1, 'one', 'Ab', 1.50), (20, 2, 'TWO', 'B', 2.000),
  (30, 4, 'three', 'ab', 3), (40, NULL, NULL, NULL, NULL),
  (50, 5, 'five', 'C', 5.0), (60, 7, 'six', 'D', 4.250);
-- Text keys from casts.
WITH u AS (UPDATE xa SET s = xb.s FROM xb WHERE xa.a::text = xb.a::text
  RETURNING xa.id, xa.s, xb.id AS from_id)
SELECT * FROM u ORDER BY 1;
SELECT * FROM xa ORDER BY id;
-- Numeric keys equal under different scales.
WITH u AS (UPDATE xa SET n = xb.n FROM xb WHERE xa.n::numeric = xb.n::numeric
  RETURNING xa.id, xa.n, xb.id)
SELECT * FROM u ORDER BY 1;
-- Arithmetic and cast keys against a plain column.
WITH u AS (UPDATE xa SET a = xa.a + 100 FROM xb WHERE xa.a + 1 = xb.a
  RETURNING old.a, new.a, xb.id)
SELECT * FROM u ORDER BY 1;
UPDATE xa SET a = xa.a - 100 FROM xb WHERE xb.a = (xa.a - 99)::bigint
  RETURNING xa.id, xa.a, xb.a;
SELECT * FROM xa ORDER BY id;
-- Function keys, and several keys at once, mixed with a column key.
WITH u AS (UPDATE xa SET t = xb.t FROM xb
  WHERE lower(xa.s) = lower(xb.s) AND xa.id * 10 = xb.id
  RETURNING xa.id, xa.s, xa.t, xb.s)
SELECT * FROM u ORDER BY 1;
WITH u AS (UPDATE xa SET s = 'k' || xb.id FROM xb
  WHERE xa.a = xb.a AND xa.id::text || 'x' = (xb.id / 10)::text || 'x'
    AND xa.n + 0 = xb.n + 0
  RETURNING xa.id, xa.s)
SELECT * FROM u ORDER BY 1;
-- NULL keys join nothing.
UPDATE xa SET s = 'null' FROM xb WHERE (xa.a * 2)::text = (xb.a * 2)::text
  AND xa.a IS NULL RETURNING xa.id;
SELECT * FROM xa ORDER BY id;
-- Collations: the "C" side is compared under "C", so case differs; an
-- explicit COLLATE decides, and conflicting implicit ones fail.
WITH u AS (UPDATE xa SET n = xb.id FROM xb WHERE xa.t || '' = xb.t || ''
  RETURNING xa.id, xa.t, xb.t)
SELECT * FROM u ORDER BY 1;
WITH u AS (UPDATE xa SET n = -xb.id FROM xb
  WHERE xa.t = (xb.t || '') COLLATE "C" AND xb.id > 10
  RETURNING xa.id, xa.t, xb.t)
SELECT * FROM u ORDER BY 1;
WITH u AS (UPDATE xa SET n = 7 FROM xb
  WHERE upper(xa.t COLLATE "C") = upper(xb.t)
  RETURNING xa.id, xa.t)
SELECT * FROM u ORDER BY 1;
UPDATE xa SET n = 0 FROM xb WHERE xa.t || '' = xb.t COLLATE "POSIX";
CREATE TABLE xc (t text COLLATE "POSIX");
INSERT INTO xc VALUES ('Ab');
UPDATE xa SET n = 0 FROM xc WHERE xa.t || '' = xc.t || '';
SELECT * FROM xa ORDER BY id;
-- A FROM item read under column aliases.
WITH u AS (UPDATE xa SET s = y.q FROM xb AS y(p, r, q)
  WHERE xa.id::text = (y.p / 10)::text AND y.r > 1
  RETURNING xa.id, xa.s, y.p)
SELECT * FROM u ORDER BY 1;
-- A key that fails on a row its own conditions remove raises nothing; one
-- that fails on a row the join reads fails the statement.
INSERT INTO xb VALUES (0, 0, 'zero', 'z', 0);
WITH u AS (UPDATE xa SET s = 'div' FROM xb
  WHERE xb.a <> 0 AND xa.id * 10 = 60 / xb.a::int
  RETURNING xa.id, xb.id)
SELECT * FROM u ORDER BY 1;
UPDATE xa SET s = 'div' FROM xb WHERE xa.id = 60 / xb.a::int;
-- Parameters in a key.
PREPARE xp(int) AS
  WITH u AS (UPDATE xa SET s = 'p' || xb.id FROM xb WHERE xa.a + $1 = xb.a
    RETURNING xa.id, xb.id AS b) SELECT * FROM u ORDER BY 1;
EXECUTE xp(0);
EXECUTE xp(1);
DEALLOCATE xp;
SELECT * FROM xa ORDER BY id;
-- DELETE ... USING with expression keys and RETURNING.
WITH d AS (DELETE FROM xa USING xb WHERE xa.a::numeric = xb.a::numeric
  AND xb.id < 20 RETURNING xa.id, xb.id AS from_id, xa.s)
SELECT * FROM d ORDER BY 1;
DELETE FROM xa USING xb WHERE upper(xa.t) = upper(xb.t) AND xb.id = 50
  RETURNING xa.id, xa.t, xb.t;
DELETE FROM xa USING xb WHERE xa.a::text = xb.a::text AND xb.n < 0;
DELETE FROM xa USING xb AS z(k) WHERE (xa.id * 10)::bigint = z.k
  AND xa.n IS NOT NULL RETURNING xa.id, z.k;
SELECT * FROM xa ORDER BY id;
-- A partitioned target probes the FROM item's hash member by member.
CREATE TABLE xp (k int, v text) PARTITION BY RANGE (k);
CREATE TABLE xp1 PARTITION OF xp FOR VALUES FROM (0) TO (10);
CREATE TABLE xp2 PARTITION OF xp FOR VALUES FROM (10) TO (100);
INSERT INTO xp SELECT g, 'v' || g FROM generate_series(1, 30) g;
CREATE TABLE xq (k bigint, w text);
INSERT INTO xq SELECT g * 3, 'w' || g FROM generate_series(1, 12) g;
WITH u AS (UPDATE xp SET v = xq.w FROM xq WHERE xp.k::text = xq.k::text
  RETURNING xp.tableoid::regclass, xp.k, xp.v)
SELECT * FROM u ORDER BY 2;
WITH d AS (DELETE FROM xp USING xq WHERE xp.k::numeric = (xq.k + 1)::numeric
  RETURNING xp.k, xq.w)
SELECT * FROM d ORDER BY 1;
SELECT count(*), min(k), max(k) FROM xp;
-- Larger tables: every target row joins one FROM row by a text key.
CREATE TABLE xl AS SELECT g AS a, g AS b FROM generate_series(1, 2000) g;
CREATE TABLE xm AS SELECT g::bigint AS a, g * 2 AS c FROM generate_series(1, 2000) g;
UPDATE xl SET b = xm.c FROM xm WHERE xl.a::text = xm.a::text;
SELECT count(*), sum(b), min(b), max(b) FROM xl;
DELETE FROM xl USING xm WHERE xl.a::numeric = xm.a::numeric AND xm.c % 3 = 0;
SELECT count(*), sum(b) FROM xl;
DROP TABLE xa, xb, xc, xp, xq, xl, xm;
