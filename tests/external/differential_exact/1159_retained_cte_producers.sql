CREATE SEQUENCE cte_calls;

-- Each reader sees the same prefix. The unused branch must not run even
-- though the longest read passes the former eight-branch limit.
WITH w AS MATERIALIZED (
    SELECT nextval('cte_calls') AS n UNION ALL
    SELECT nextval('cte_calls') UNION ALL SELECT nextval('cte_calls') UNION ALL
    SELECT nextval('cte_calls') UNION ALL SELECT nextval('cte_calls') UNION ALL
    SELECT nextval('cte_calls') UNION ALL SELECT nextval('cte_calls') UNION ALL
    SELECT nextval('cte_calls') UNION ALL SELECT nextval('cte_calls') UNION ALL
    SELECT nextval('cte_calls') UNION ALL
    SELECT 10 / (currval('cte_calls') - 10)
)
SELECT (SELECT n FROM w LIMIT 1), (SELECT n FROM w LIMIT 1 OFFSET 9),
       (SELECT n FROM w LIMIT 1 OFFSET 1);
SELECT currval('cte_calls');

-- A quantified comparison uses the same branch reader and stops at the
-- first decisive row for each of its operands.
SELECT setval('cte_calls', 1, false);
SELECT a, a < ANY (
    SELECT nextval('cte_calls') UNION ALL
    SELECT nextval('cte_calls') UNION ALL SELECT nextval('cte_calls') UNION ALL
    SELECT nextval('cte_calls') UNION ALL SELECT nextval('cte_calls') UNION ALL
    SELECT nextval('cte_calls') UNION ALL SELECT nextval('cte_calls') UNION ALL
    SELECT nextval('cte_calls') UNION ALL SELECT nextval('cte_calls') UNION ALL
    SELECT nextval('cte_calls') UNION ALL
    SELECT 10 / (currval('cte_calls') - 10)
) FROM (VALUES (0), (9), (0)) AS probes(a);
SELECT currval('cte_calls');

WITH w AS MATERIALIZED (
    SELECT 1 AS n UNION ALL SELECT g FROM generate_series(1, 3, 0) g
)
SELECT n FROM w LIMIT 1;

WITH w AS MATERIALIZED (
    SELECT 1 AS n UNION ALL (SELECT g FROM generate_series(1, 3, 0) g LIMIT 0)
)
SELECT count(*) FROM w;

CREATE TABLE cte_input(n int, payload bytea);
INSERT INTO cte_input VALUES (1, decode(repeat('11', 145000), 'hex'));
CHECKPOINT;
INSERT INTO cte_input VALUES (2, decode(repeat('22', 145000), 'hex'));
CHECKPOINT;

-- In the spill run the rows continue past their first object block.
WITH w AS MATERIALIZED (SELECT n, payload FROM cte_input)
SELECT (SELECT octet_length(payload) FROM w LIMIT 1),
       (SELECT sum(octet_length(payload)) FROM w);

CREATE FUNCTION cte_note(n int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN
    RAISE NOTICE 'cte row %', n;
    RETURN n;
END
$$;

-- Each new row hands a call off. Analysis counts one producer and each
-- consumer's own reads, even when the second consumer reuses the first row.
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF)
WITH w AS MATERIALIZED (SELECT cte_note(n) AS v FROM cte_input)
SELECT (SELECT v FROM w LIMIT 1), (SELECT v FROM w OFFSET 1 LIMIT 1);

CREATE FUNCTION cte_offset(n bigint) RETURNS bigint LANGUAGE plpgsql AS $$
BEGIN
    RAISE NOTICE 'cte offset %', n;
    RETURN 0;
END
$$;

WITH w AS MATERIALIZED (
    SELECT n FROM cte_input OFFSET cte_offset(nextval('cte_calls'))
)
SELECT (SELECT n FROM w LIMIT 1), (SELECT n FROM w OFFSET 1 LIMIT 1);
SELECT currval('cte_calls');

-- VALUES keeps the same pair of replay positions across a routine handoff.
WITH w(v) AS MATERIALIZED (
    VALUES (nextval('cte_calls') + cte_note(3)), (nextval('cte_calls') + cte_note(4))
)
SELECT (SELECT v FROM w LIMIT 1), (SELECT v FROM w OFFSET 1 LIMIT 1);
SELECT currval('cte_calls');

-- The VALUES scan and its LIMIT each count as one loop after both the
-- bound and the first row hand off. The second row stays unread.
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF)
WITH w(v) AS MATERIALIZED (
    VALUES (cte_note(5)), (cte_note(6)) LIMIT cte_offset(nextval('cte_calls')) + 1
)
SELECT (SELECT v FROM w);
SELECT currval('cte_calls');
