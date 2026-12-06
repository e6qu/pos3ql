-- An index build computes each row's key from its expression or predicate,
-- in the order PostgreSQL's build reads the rows: a unique build names the
-- first duplicated key, also for a nested call, a partial index and a
-- rebuild of every index of a table.
CREATE FUNCTION ib833_twice(integer) RETURNS integer IMMUTABLE LANGUAGE sql
  AS $$SELECT $1 * 2$$;
CREATE FUNCTION ib833_next(integer) RETURNS integer IMMUTABLE LANGUAGE sql
  AS $$SELECT $1 + 1$$;
CREATE TABLE ib833 (a integer, b integer);
INSERT INTO ib833 SELECT g, g % 2 FROM generate_series(1, 6) g;
CREATE INDEX ib833_twice ON ib833 (ib833_twice(a));
CREATE UNIQUE INDEX ib833_unique ON ib833 (ib833_twice(a));
CREATE INDEX ib833_nested ON ib833 (ib833_twice(ib833_next(a)));
CREATE INDEX ib833_partial ON ib833 (a) WHERE ib833_twice(a) > 6;
CREATE UNIQUE INDEX ib833_duplicate ON ib833 (ib833_twice(b));
CREATE UNIQUE INDEX ib833_nested_duplicate ON ib833 (ib833_next(b * 0));
CREATE UNIQUE INDEX ib833_partial_duplicate ON ib833 (b) WHERE ib833_twice(a) > 6;
REINDEX TABLE ib833;
SELECT a FROM ib833 WHERE ib833_twice(a) = 8;
SELECT indexrelid::regclass, pg_get_indexdef(indexrelid) FROM pg_index
  WHERE indrelid = 'ib833'::regclass ORDER BY 1;
