CREATE TABLE cte_hash_probe(k int);
INSERT INTO cte_hash_probe VALUES (1), (19), (25);
CHECKPOINT;
CREATE TABLE cte_hash_sink(n int);

CREATE FUNCTION cte_hash_note(n int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN
    RAISE NOTICE 'cte hash %', n;
    RETURN n;
END
$$;

SET enable_nestloop = off;
SET enable_mergejoin = off;

-- A shared CTE fills the hash table once. The joined producer's output
-- still runs only as its consumers request rows, including a NULL extension.
WITH build AS MATERIALIZED (
    SELECT g AS k FROM generate_series(1, 20) g
), joined AS MATERIALIZED (
    SELECT cte_hash_note(p.k + coalesce(build.k, 0)) AS n
    FROM cte_hash_probe p LEFT JOIN build USING (k)
)
SELECT (SELECT n FROM joined LIMIT 1), cte_hash_note(90),
       (SELECT n FROM joined LIMIT 1 OFFSET 1),
       (SELECT n FROM joined LIMIT 1 OFFSET 2), (SELECT max(k) FROM build);

-- A build can pause between RETURNING rows. The target stays empty until
-- the build is complete, including when its estimated row count is small.
CREATE TABLE cte_hash_trace(k int, seen int);
CREATE FUNCTION cte_hash_seen() RETURNS int LANGUAGE sql VOLATILE AS $$
    SELECT count(*)::int FROM cte_hash_sink
$$;
WITH build AS (
    INSERT INTO cte_hash_trace
        SELECT g, cte_hash_seen() FROM generate_series(1, 20) g
        RETURNING k, seen
)
INSERT INTO cte_hash_sink
SELECT p.k * 100 + coalesce(build.seen, -1) FROM cte_hash_probe p LEFT JOIN build USING (k);
SELECT n FROM cte_hash_sink ORDER BY n;
SELECT count(*), min(seen), max(seen) FROM cte_hash_trace;
RESET enable_nestloop;
RESET enable_mergejoin;
TRUNCATE cte_hash_sink;

-- A driven Append has more than eight branches. Each live branch asks the
-- shared CTE for one new row after the previous insert, and a zero bound
-- never starts its function scan.
WITH src AS MATERIALIZED (
    SELECT cte_hash_seen() AS n FROM generate_series(1, 12) g
)
INSERT INTO cte_hash_sink
    (SELECT n FROM src LIMIT 1 OFFSET 0) UNION ALL
    (SELECT n FROM src LIMIT 1 OFFSET 1) UNION ALL
    (SELECT g FROM generate_series(1, 2, 0) g LIMIT 0) UNION ALL
    (SELECT n FROM src LIMIT 1 OFFSET 2) UNION ALL
    (SELECT n FROM src LIMIT 1 OFFSET 3) UNION ALL
    (SELECT n FROM src LIMIT 1 OFFSET 4) UNION ALL
    (SELECT n FROM src LIMIT 1 OFFSET 5) UNION ALL
    (SELECT n FROM src LIMIT 1 OFFSET 6) UNION ALL
    (SELECT n FROM src LIMIT 1 OFFSET 7) UNION ALL
    (SELECT n FROM src LIMIT 1 OFFSET 8) UNION ALL
    (SELECT n FROM src LIMIT 1 OFFSET 9);
SELECT n FROM cte_hash_sink ORDER BY n;

-- The inner CTE's storage is reported even though only retained readers
-- reach it. Reading the same prefix twice does not charge it twice.
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF)
WITH wide AS MATERIALIZED (
    SELECT repeat('x', 8192) || g::text AS payload FROM generate_series(1, 4) g
), wrapped AS MATERIALIZED (
    SELECT cte_hash_note(length(payload)) AS n FROM wide
)
SELECT (SELECT n FROM wrapped LIMIT 1), (SELECT n FROM wrapped LIMIT 1 OFFSET 2);

-- Plain plans need the row types but no output list for these projections.
EXPLAIN (COSTS OFF) SELECT repeat('x', 8192);
EXPLAIN (COSTS OFF)
SELECT 1 AS long_name_long_name_long_name_long_name_long_name_output_1,
       2 AS long_name_long_name_long_name_long_name_long_name_output_2,
       3 AS long_name_long_name_long_name_long_name_long_name_output_3,
       4 AS long_name_long_name_long_name_long_name_long_name_output_4,
       5 AS long_name_long_name_long_name_long_name_long_name_output_5;

-- A sort still prints the projected expression that its key reads.
EXPLAIN (COSTS OFF) SELECT g + 1 AS n FROM generate_series(1, 4) g ORDER BY n;

-- Grouping uses the projected types to estimate width during execution.
-- Long client-visible column names must not exhaust its plan display buffer.
SELECT count(*) AS long_name_long_name_long_name_long_name_long_name_output_1,
       count(k) AS long_name_long_name_long_name_long_name_long_name_output_2,
       sum(k) AS long_name_long_name_long_name_long_name_long_name_output_3,
       min(k) AS long_name_long_name_long_name_long_name_long_name_output_4,
       max(k) AS long_name_long_name_long_name_long_name_long_name_output_5
FROM cte_hash_probe GROUP BY k ORDER BY k;
