CREATE FUNCTION note_value(n int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN
    RAISE NOTICE 'value %', n;
    RETURN n;
END;
$$;
CREATE FUNCTION fail_value(n int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'value % failed', n;
END;
$$;

-- An early reader leaves later expressions unevaluated.
WITH w(v) AS MATERIALIZED (VALUES (note_value(1)), (note_value(2)), (fail_value(3)))
SELECT v FROM w LIMIT 1;
WITH w(v) AS MATERIALIZED (VALUES (note_value(1)), (fail_value(2)))
SELECT v FROM w LIMIT 0;
WITH w(v) AS MATERIALIZED (VALUES (note_value(1)), (note_value(2)), (fail_value(3)))
SELECT v FROM w LIMIT 1 OFFSET 1;

-- A later reader shares the prefix and continues where it stopped.
WITH w(v) AS MATERIALIZED (VALUES (note_value(1)), (note_value(2)), (note_value(3)))
SELECT (SELECT v FROM w LIMIT 1), note_value(10), (SELECT sum(v) FROM w);

-- A bound on the list is evaluated once. Its skipped rows still run.
WITH w(v) AS MATERIALIZED (
    VALUES (note_value(1)), (note_value(2)), (note_value(3)), (fail_value(4))
    LIMIT note_value(2) OFFSET note_value(1)
)
SELECT (SELECT v FROM w LIMIT 1), note_value(10), (SELECT sum(v) FROM w);
WITH w(v) AS MATERIALIZED (VALUES (fail_value(1)), (fail_value(2)) LIMIT 0 OFFSET 1)
SELECT count(*) FROM w;

-- EXPLAIN ANALYZE runs the same demand-driven scan.
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF)
WITH w(v) AS MATERIALIZED (VALUES (note_value(1)), (fail_value(2)))
SELECT v FROM w LIMIT 1;
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF)
WITH w(v) AS MATERIALIZED (VALUES (1), (2), (3) LIMIT 2 OFFSET 1)
SELECT v FROM w LIMIT 1;

-- Lists can span more rows than a retained UNION ALL and share one type.
CREATE SEQUENCE value_steps;
WITH w(v, n) AS MATERIALIZED (
    VALUES (nextval('value_steps'), 1::integer), (nextval('value_steps'), 2::bigint),
           (nextval('value_steps'), 3), (nextval('value_steps'), 4),
           (nextval('value_steps'), 5), (nextval('value_steps'), 6),
           (nextval('value_steps'), 7), (nextval('value_steps'), 8),
           (nextval('value_steps'), 9), (nextval('value_steps'), 10),
           (fail_value(11), 11)
)
SELECT pg_typeof(n), v, n FROM w LIMIT 1 OFFSET 9;
SELECT currval('value_steps');

-- Each enclosing row gets a fresh run of a correlated list.
CREATE TABLE outer_values (a int);
INSERT INTO outer_values VALUES (1), (2);
SELECT a, (WITH w(v) AS MATERIALIZED (VALUES (note_value(o.a)), (fail_value(o.a)))
           SELECT v FROM w LIMIT 1)
FROM outer_values o ORDER BY a;

-- A write can pause at a call and replay the pending row once it returns.
CREATE TABLE value_sink (v int);
WITH w(v) AS MATERIALIZED (
    VALUES (note_value(1) + note_value(10)), (note_value(2)), (fail_value(3))
)
INSERT INTO value_sink SELECT v FROM w LIMIT 2 RETURNING v;
SELECT v FROM value_sink ORDER BY v;

-- An error still surfaces when a reader reaches that row.
WITH w(v) AS MATERIALIZED (VALUES (note_value(1)), (fail_value(2)))
SELECT (SELECT v FROM w LIMIT 1), (SELECT sum(v) FROM w);
