CREATE TABLE cte_join_side(k int);
INSERT INTO cte_join_side VALUES (1), (2);
CHECKPOINT;
CREATE TABLE cte_join_sink(v int);
CREATE TABLE cte_join_trace(n int);

CREATE FUNCTION cte_sink_size() RETURNS int LANGUAGE sql VOLATILE AS $$
    SELECT count(*)::int FROM cte_join_sink
$$;
CREATE FUNCTION cte_join_note(n int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN
    RAISE NOTICE 'cte read %', n;
    RETURN n;
END
$$;

-- A write driven by a nested loop can see its own earlier rows when the
-- shared CTE is the outer input. As the inner input, each rescan reuses
-- the rows the first scan obtained.
WITH w AS MATERIALIZED (
    SELECT cte_sink_size() AS n FROM generate_series(1, 3) g
)
INSERT INTO cte_join_sink SELECT w.n * 10 + p.k FROM w CROSS JOIN cte_join_side p;
SELECT v FROM cte_join_sink ORDER BY v;
TRUNCATE cte_join_sink;
WITH w AS MATERIALIZED (
    SELECT cte_sink_size() AS n FROM generate_series(1, 3) g
)
INSERT INTO cte_join_sink SELECT p.k * 100 + w.n FROM cte_join_side p LEFT JOIN w ON true;
SELECT v FROM cte_join_sink ORDER BY v;
TRUNCATE cte_join_sink;

-- The joined producer and a direct reader share the original CTE's prefix.
WITH w AS MATERIALIZED (
    SELECT cte_join_note(g) AS n FROM generate_series(1, 3) g
), joined AS MATERIALIZED (SELECT w.n * 10 + p.k AS n FROM w CROSS JOIN cte_join_side p)
SELECT (SELECT n FROM joined LIMIT 1), (SELECT n FROM joined LIMIT 1 OFFSET 2),
       (SELECT n FROM w LIMIT 1 OFFSET 1);

-- A data-modifying CTE supplies RETURNING rows as the joined write needs them.
WITH w AS (
    INSERT INTO cte_join_trace
        SELECT cte_sink_size() FROM generate_series(1, 3) g RETURNING n
)
INSERT INTO cte_join_sink SELECT w.n * 10 + p.k FROM w CROSS JOIN cte_join_side p;
SELECT v FROM cte_join_sink ORDER BY v;
SELECT n FROM cte_join_trace ORDER BY n;

CREATE TABLE cte_groups(k int, v int);
INSERT INTO cte_groups VALUES (2, 3), (1, 1), (1, 2), (3, 4);
CHECKPOINT;

-- The sort reads the whole input, but the next group's transitions and
-- HAVING expression run only when a consumer needs another group.
WITH w AS MATERIALIZED (
    SELECT k, json_agg(10 / (v - 3) ORDER BY v) AS vals
    FROM cte_groups GROUP BY k ORDER BY k
)
SELECT k, vals FROM w LIMIT 1;

SET enable_hashagg = off;
WITH w AS MATERIALIZED (
    SELECT k, sum(v) AS total
    FROM cte_groups GROUP BY k HAVING cte_join_note(k) > 0 ORDER BY k
)
SELECT (SELECT total FROM w LIMIT 1), cte_join_note(10),
       (SELECT total FROM w LIMIT 1 OFFSET 1);

-- GroupAggregate supplies the requested order directly. Even a stable
-- projection runs one group at a time when no final sort needs its rows.
CREATE FUNCTION cte_group_note(n int) RETURNS int LANGUAGE plpgsql STABLE AS $$
BEGIN
    RAISE NOTICE 'cte group %', n;
    RETURN n;
END
$$;
WITH w AS MATERIALIZED (
    SELECT k, cte_group_note(sum(v)::int + k) AS total
    FROM cte_groups GROUP BY k ORDER BY k
)
SELECT (SELECT total FROM w LIMIT 1), cte_join_note(10),
       (SELECT total FROM w LIMIT 1 OFFSET 1);
RESET enable_hashagg;
