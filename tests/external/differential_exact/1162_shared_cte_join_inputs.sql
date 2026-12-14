CREATE FUNCTION shared_join_note(n int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN
    RAISE NOTICE 'shared join %', n;
    RETURN n;
END
$$;

SET enable_nestloop = off;
SET enable_mergejoin = off;

-- The first probe starts the build. The shared probe then advances only
-- as its consumers ask for more rows. The build returns a row only once
-- even when an independent reader reaches it after the join starts.
WITH probes AS MATERIALIZED (
    SELECT shared_join_note(g) AS k FROM generate_series(1, 3) g
), entries AS MATERIALIZED (
    SELECT shared_join_note(100 + g) - 100 AS k FROM generate_series(1, 2) g
), joined AS MATERIALIZED (
    SELECT shared_join_note(probes.k * 10 + coalesce(entries.k, 0)) AS n
    FROM probes LEFT JOIN entries USING (k)
)
SELECT (SELECT n FROM joined LIMIT 1), shared_join_note(90),
       (SELECT max(k) FROM entries), (SELECT n FROM joined LIMIT 1 OFFSET 2);

-- A full hash join must build before probing. Both sides preserve NULL
-- keys, and an unmatched build row can outlive every probe.
WITH probes AS MATERIALIZED (
    SELECT nullif(shared_join_note(g), 3) AS k FROM generate_series(1, 3) g
), entries AS MATERIALIZED (
    SELECT nullif(shared_join_note(101 + g) - 100, 3) AS k
    FROM generate_series(1, 2) g
), joined AS MATERIALIZED (
    SELECT probes.k AS p, entries.k AS b FROM probes FULL JOIN entries USING (k)
)
SELECT p, b FROM joined ORDER BY p NULLS LAST, b NULLS LAST;

-- An empty hash table ends an inner join after the first probe. An empty
-- probe on an outer join leaves the other producer unstarted.
WITH probes AS MATERIALIZED (
    SELECT shared_join_note(200 + g) AS k FROM generate_series(1, 4) g
), entries AS MATERIALIZED (
    SELECT g AS k FROM generate_series(1, 0) g
), joined AS MATERIALIZED (
    SELECT probes.k FROM probes JOIN entries USING (k)
)
SELECT count(*) FROM joined;

WITH probes AS MATERIALIZED (
    SELECT g AS k FROM generate_series(1, 0) g
), entries AS MATERIALIZED (
    SELECT shared_join_note(300 + g) AS k FROM generate_series(1, 3) g
), joined AS MATERIALIZED (
    SELECT probes.k FROM probes LEFT JOIN entries USING (k)
)
SELECT count(*) FROM joined;

-- Both inputs can request another RETURNING row. One shared store keeps
-- build rows available to a scalar reader in the write. A scalar reader
-- of the probe can finish that producer while the join is paused.
-- The sequence checks the number of effects whichever side the planner
-- chooses to build.
CREATE SEQUENCE shared_join_writes;
CREATE TABLE shared_join_probe(k int PRIMARY KEY);
CREATE TABLE shared_join_build(k int PRIMARY KEY);
CREATE TABLE shared_join_output(probe int, built int, first_build int, probe_count bigint);

WITH probes AS (
    INSERT INTO shared_join_probe
    SELECT g FROM generate_series(1, 3) g WHERE nextval('shared_join_writes') > 0 RETURNING k
), entries AS (
    INSERT INTO shared_join_build
    SELECT g FROM generate_series(2, 21) g WHERE nextval('shared_join_writes') > 0 RETURNING k
)
INSERT INTO shared_join_output
SELECT probes.k, entries.k, (SELECT min(k) FROM entries), (SELECT count(*) FROM probes)
FROM probes LEFT JOIN entries USING (k);

SELECT * FROM shared_join_output ORDER BY probe;
SELECT count(*), min(k), max(k) FROM shared_join_probe;
SELECT count(*), min(k), max(k) FROM shared_join_build;
SELECT last_value FROM shared_join_writes;

-- Each shared producer can pull wide saved rows from object storage.
CREATE TABLE shared_join_saved(k int, payload text);
INSERT INTO shared_join_saved SELECT g, repeat('x', 8192 + g) FROM generate_series(1, 4) g;
CHECKPOINT;
WITH probes AS MATERIALIZED (
    SELECT k, payload FROM shared_join_saved WHERE k <= 3
), entries AS MATERIALIZED (
    SELECT k, payload FROM shared_join_saved WHERE k >= 2
), joined AS MATERIALIZED (
    SELECT probes.k, length(probes.payload) + coalesce(length(entries.payload), 0) AS bytes
    FROM probes LEFT JOIN entries USING (k)
)
SELECT k, bytes FROM joined ORDER BY k;

RESET enable_nestloop;
RESET enable_mergejoin;
SET enable_hashjoin = off;

-- RIGHT nested loops rewind the ordinary CTE to visit unmatched rows.
-- Positions refer to the shared store even when both scans read it.
WITH saved AS MATERIALIZED (
    SELECT g AS k FROM generate_series(1, 4) g
), joined AS MATERIALIZED (
    SELECT p.k AS p, b.k AS b FROM saved p RIGHT JOIN saved b ON p.k > b.k
)
SELECT p, b FROM joined ORDER BY p NULLS LAST, b;

RESET enable_hashjoin;
