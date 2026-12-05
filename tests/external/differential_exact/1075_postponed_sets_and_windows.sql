-- PostgreSQL's planner expands a set-returning select list in a ProjectSet
-- above the sort (`make_sort_input_target`) unless a sort key returns a set,
-- so the limit stops the expansion: only the sorted rows it reads run their
-- calls. Each row's last call finds every set done and still evaluates the
-- other outputs. A window query's WindowAgg forms each output row as it is
-- read, and a sort above the windows postpones its volatile output.
CREATE TABLE pw_rows (a int, b int);
INSERT INTO pw_rows SELECT g, g % 2 FROM generate_series(1, 5) g;
CREATE FUNCTION pw_note(int) RETURNS int LANGUAGE plpgsql AS
  $$ BEGIN RAISE NOTICE 'pw_note %', $1; RETURN $1; END $$;

SELECT a, generate_series(1, pw_note(a)) FROM pw_rows ORDER BY a LIMIT 2;
SELECT a, generate_series(1, pw_note(a)) FROM pw_rows ORDER BY a LIMIT 2 OFFSET 2;
SELECT a, generate_series(0, pw_note(a) - 2) g FROM pw_rows ORDER BY a LIMIT 3;
SELECT b, generate_series(1, pw_note(a)) FROM pw_rows ORDER BY b, a
  FETCH FIRST 2 ROWS WITH TIES;
SELECT b, generate_series(1, 2), pw_note(a) FROM pw_rows ORDER BY b, a
  FETCH FIRST 3 ROWS WITH TIES;
SELECT DISTINCT ON (b) b, generate_series(1, pw_note(a)) FROM pw_rows ORDER BY b, a DESC;
SELECT a, generate_series(1, 2) g FROM pw_rows ORDER BY g, a LIMIT 3;
SELECT a, pw_note(a), generate_series(1, 2) FROM pw_rows ORDER BY a LIMIT 3;
SELECT a, generate_series(1, 2), generate_series(1, pw_note(a)) FROM pw_rows
  ORDER BY a LIMIT 4;
SELECT a, generate_series(1, pw_note(a)) FROM pw_rows ORDER BY a LIMIT 0;
SELECT a, generate_series(1, a) FROM pw_rows ORDER BY a DESC OFFSET 12;
SELECT b, generate_series(1, pw_note(a)) FROM pw_rows GROUP BY a, b ORDER BY b, a LIMIT 2;
SELECT sum(a), generate_series(1, pw_note(b + 1)) FROM pw_rows GROUP BY b ORDER BY 1 LIMIT 1;
-- Without a sort the last call of each row still runs the other outputs.
SELECT a, pw_note(a), generate_series(1, 2) FROM pw_rows WHERE a < 3;
SELECT a, pw_note(a), generate_series(1, a - 1) FROM pw_rows WHERE a < 3;
SELECT b, pw_note(b), generate_series(1, 2) FROM pw_rows GROUP BY b;
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF)
  SELECT a, generate_series(1, a) FROM pw_rows ORDER BY a LIMIT 4;
EXPLAIN (VERBOSE, COSTS OFF)
  SELECT a, generate_series(1, a), pw_note(a) FROM pw_rows ORDER BY a LIMIT 2;
EXPLAIN (VERBOSE, COSTS OFF)
  SELECT DISTINCT ON (b) b, pw_note(a) FROM pw_rows ORDER BY b, a;
EXPLAIN (VERBOSE, COSTS OFF) SELECT a, pw_note(a) FROM pw_rows ORDER BY a DESC LIMIT 2;
EXPLAIN (VERBOSE, COSTS OFF)
  SELECT a, pw_note(a), b + 1 FROM pw_rows ORDER BY b, a LIMIT 2;

SELECT a, pw_note(a), row_number() OVER (ORDER BY a) FROM pw_rows ORDER BY a LIMIT 2;
SELECT a, pw_note(a), row_number() OVER (ORDER BY a) FROM pw_rows ORDER BY a DESC LIMIT 2;
SELECT a, pw_note(a), sum(a) OVER () FROM pw_rows ORDER BY a DESC LIMIT 2;
SELECT a, pw_note(a), sum(a) OVER () FROM pw_rows LIMIT 2;
SELECT a, pw_note(a), sum(a) OVER () FROM pw_rows LIMIT 2 OFFSET 2;
SELECT a, pw_note(a), row_number() OVER (ORDER BY a) FROM pw_rows
  ORDER BY a DESC LIMIT 2 OFFSET 1;
SELECT a, 1 / (a - 5), row_number() OVER (ORDER BY a) FROM pw_rows LIMIT 2;
SELECT a, 1 / (a - 5), row_number() OVER (ORDER BY a) FROM pw_rows ORDER BY a DESC LIMIT 2;
SELECT a, pw_note(a) + row_number() OVER (ORDER BY a) FROM pw_rows ORDER BY a DESC LIMIT 2;
SELECT b, pw_note(a), rank() OVER (PARTITION BY b ORDER BY a) FROM pw_rows
  ORDER BY b, a LIMIT 3;
SELECT a, (SELECT pw_note(a)), row_number() OVER () FROM pw_rows ORDER BY a LIMIT 1;
EXPLAIN (VERBOSE, COSTS OFF)
  SELECT a, pw_note(a), row_number() OVER (ORDER BY a) FROM pw_rows ORDER BY a DESC LIMIT 2;
EXPLAIN (VERBOSE, COSTS OFF) SELECT a, pw_note(a), sum(a) OVER () FROM pw_rows LIMIT 2;
EXPLAIN (VERBOSE, COSTS OFF) SELECT a, a + 1, row_number() OVER (ORDER BY b) FROM pw_rows;
EXPLAIN (VERBOSE, COSTS OFF)
  SELECT b, a + 1, rank() OVER (PARTITION BY b ORDER BY a) FROM pw_rows ORDER BY b, a LIMIT 3;

