-- A locking query under LIMIT or OFFSET locks and returns only the rows the
-- limit keeps; NOWAIT and SKIP LOCKED within the locking transaction.
CREATE TABLE t560 (a int, b int);
INSERT INTO t560 SELECT g % 5, g FROM generate_series(1, 99) g;
ANALYZE t560;
SELECT * FROM t560 WHERE a = 1 LIMIT 3 FOR UPDATE;
SELECT * FROM t560 OFFSET 97 LIMIT 5 FOR KEY SHARE;
BEGIN;
SELECT b FROM t560 WHERE a = 2 LIMIT 2 FOR UPDATE SKIP LOCKED;
SELECT b FROM t560 WHERE a = 2 FOR UPDATE NOWAIT;
COMMIT;
