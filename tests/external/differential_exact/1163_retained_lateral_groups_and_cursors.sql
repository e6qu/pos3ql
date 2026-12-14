CREATE TABLE retained_inputs(k int, denominator int, payload text);
INSERT INTO retained_inputs VALUES (1, 1, repeat('a', 8192)), (2, 0, repeat('b', 8192));
CHECKPOINT;

-- The second projection would fail. Closing after the first fetch leaves
-- it unexecuted. A cursor can also rewind through rows it already fetched.
BEGIN;
DECLARE lazy_source SCROLL CURSOR FOR
WITH src AS MATERIALIZED (SELECT k, 100 / denominator AS n FROM retained_inputs)
SELECT k, n FROM src;
FETCH NEXT FROM lazy_source;
FETCH FIRST FROM lazy_source;
CLOSE lazy_source;
COMMIT;

-- A sort over a materialized producer keeps the opening snapshot.
BEGIN;
DECLARE sorted_source SCROLL CURSOR FOR
WITH src AS MATERIALIZED (SELECT k, length(payload) AS n FROM retained_inputs)
SELECT k, n FROM src ORDER BY k DESC;
UPDATE retained_inputs SET payload = 'changed' WHERE k = 1;
FETCH NEXT FROM sorted_source;
FETCH NEXT FROM sorted_source;
FETCH BACKWARD 1 FROM sorted_source;
CLOSE sorted_source;
ROLLBACK;

-- LATERAL sees the current outer value in its qualification, bounds and
-- projection. The last binding exhausts the shared store without a match.
BEGIN;
DECLARE lateral_source NO SCROLL CURSOR FOR
WITH src AS MATERIALIZED (SELECT k FROM retained_inputs)
SELECT probe.k, matched.n
FROM generate_series(1, 3) probe(k)
LEFT JOIN LATERAL (
    SELECT src.k * probe.k AS n FROM src
    WHERE src.k >= probe.k LIMIT 1 OFFSET 0
) matched ON true
ORDER BY probe.k;
FETCH NEXT FROM lateral_source;
FETCH ALL FROM lateral_source;
CLOSE lateral_source;
COMMIT;

CREATE TABLE retained_lateral_writes(k int, seen int);
CREATE TABLE retained_lateral_out(probe int, matched int, seen int);
CREATE SEQUENCE retained_lateral_count;
CREATE FUNCTION retained_lateral_seen() RETURNS int LANGUAGE sql VOLATILE AS $$
    SELECT count(*)::int FROM retained_lateral_out
$$;

-- Each inner scan starts at the same shared RETURNING store's first row.
-- The write's remaining rows finish once after the main INSERT finishes.
WITH written AS (
    INSERT INTO retained_lateral_writes
    SELECT g, retained_lateral_seen() FROM generate_series(1, 6) g
    WHERE nextval('retained_lateral_count') > 0
    RETURNING k, seen
)
INSERT INTO retained_lateral_out
SELECT probe.k, matched.k, matched.seen
FROM generate_series(1, 3) probe(k)
LEFT JOIN LATERAL (
    SELECT written.k, written.seen
    FROM written WHERE written.k >= probe.k LIMIT 1 OFFSET 1
) matched ON true;
SELECT * FROM retained_lateral_out ORDER BY probe;
SELECT k, seen FROM retained_lateral_writes ORDER BY k;
SELECT last_value FROM retained_lateral_count;

CREATE TABLE retained_groups(k int, n int);
INSERT INTO retained_groups VALUES (2, 30), (1, 20), (3, 60), (1, 10), (2, 40);
CHECKPOINT;

-- Sorted grouping keeps its aggregate arguments across calls. A grouped
-- cursor saves its output for backward fetches and PL/pgSQL sees the same
-- grouped rows and status through OPEN and FETCH.
SET enable_hashagg = off;
BEGIN;
DECLARE grouped_source SCROLL CURSOR FOR
SELECT k, array_agg(n ORDER BY n) FROM retained_groups GROUP BY k
HAVING count(*) > 1 ORDER BY k;
FETCH NEXT FROM grouped_source;
FETCH LAST FROM grouped_source;
FETCH PRIOR FROM grouped_source;
CLOSE grouped_source;
COMMIT;
DO $$
DECLARE
    c NO SCROLL CURSOR FOR
        SELECT k, count(*) AS n FROM retained_groups GROUP BY k ORDER BY k;
    r record;
BEGIN
    OPEN c;
    LOOP
        FETCH c INTO r;
        EXIT WHEN NOT FOUND;
        RAISE NOTICE 'group % has % rows', r.k, r.n;
    END LOOP;
    CLOSE c;
END
$$;
RESET enable_hashagg;

-- HashAggregate must read all inputs, but successive consumers request its
-- per-group projection one row at a time.
CREATE FUNCTION retained_group_note(k int, n bigint) RETURNS int LANGUAGE plpgsql AS $$
BEGIN
    RAISE NOTICE 'project group % with % rows', k, n;
    RETURN k;
END
$$;
WITH groups AS MATERIALIZED (
    SELECT retained_group_note(k, count(*)) AS k FROM retained_groups GROUP BY retained_groups.k
)
SELECT (SELECT k FROM groups LIMIT 1), retained_group_note(99, 99),
       (SELECT k FROM groups LIMIT 1 OFFSET 1);
