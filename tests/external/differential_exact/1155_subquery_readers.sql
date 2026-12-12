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

-- A scalar subquery and a top-level SELECT both stop at their limit.
SELECT (SELECT x FROM (SELECT note_value(g) FROM generate_series(1, 3) g) s(x) LIMIT 1);
SELECT * FROM (SELECT note_value(1) UNION ALL SELECT fail_value(2)) s LIMIT 1;
SELECT * FROM (SELECT note_value(1) UNION ALL SELECT fail_value(2)) s LIMIT 0;
SELECT * FROM (SELECT note_value(1) UNION ALL SELECT note_value(2)
               UNION ALL SELECT fail_value(3)) s LIMIT 1 OFFSET 1;

-- A filtered reader continues until it finds a row it can return.
SELECT (SELECT x FROM (VALUES (note_value(1)), (note_value(2)), (fail_value(3))) s(x)
        WHERE x > 1 LIMIT 1);

-- Function scans rerun their projected calls on each comparison.
SELECT a, a < ANY (SELECT note_value(g) FROM generate_series(1, 4) g)
FROM (VALUES (0), (1), (2)) o(a);
SELECT a, a >= ALL (SELECT note_value(g) FROM generate_series(1, 4) g)
FROM (VALUES (0), (1), (2)) o(a);
-- Materialized subplans share the rows they have read.
SELECT a, a < ANY (VALUES (NULL::int), (note_value(1)), (note_value(2)), (fail_value(3)))
FROM (VALUES (0), (1), (0)) o(a);
CREATE TABLE quantified_input (n int);
INSERT INTO quantified_input VALUES (1), (2), (3), (4);
CREATE SEQUENCE quantified_steps;
SELECT a, a < ANY (SELECT nextval('quantified_steps') FROM quantified_input)
FROM (VALUES (0), (1), (2)) o(a);
SELECT currval('quantified_steps');
SET enable_material = off;
SELECT a, a < ANY (VALUES (note_value(1)), (note_value(2)), (fail_value(3)))
FROM (VALUES (0), (1), (0)) o(a);
RESET enable_material;

-- Empty scans never evaluate the compared expression.
SELECT fail_value(1) < ANY (SELECT n FROM quantified_input WHERE n > 8);
SELECT fail_value(1) >= ALL (SELECT n FROM generate_series(1, 0) n);
SELECT fail_value(1) < ANY (VALUES (1), (2) LIMIT 0);
SELECT ROW(0, 0) < ANY (VALUES (note_value(1), NULL::int), (fail_value(3), 0));
