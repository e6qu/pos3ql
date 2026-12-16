CREATE TABLE retained_collect_input(k text, value text, delimiter text, n numeric, keep boolean);
INSERT INTO retained_collect_input
SELECT g::text, repeat(md5(g::text), 16), ':', g::numeric / 100, true
FROM generate_series(1, 256) AS g;
INSERT INTO retained_collect_input
SELECT g::text, repeat(md5((-g)::text), 18), NULL, -g::numeric / 100000, g % 3 <> 0
FROM generate_series(256, 1, -1) AS g;
INSERT INTO retained_collect_input
SELECT g::text, NULL, ';', NULL, true FROM generate_series(1, 256) AS g;
CREATE TABLE retained_collect_labels(k text, label text);
INSERT INTO retained_collect_labels
SELECT g::text, CASE WHEN g % 4 = 0 THEN NULL ELSE 'label ' || g END
FROM generate_series(2, 256, 2) AS g;
ANALYZE retained_collect_input;
ANALYZE retained_collect_labels;

-- Variable delimiters, NULLs and filtered array elements affect the
-- transition allocations and which groups go into each hash batch.
BEGIN;
SET LOCAL enable_sort = off;
SET LOCAL work_mem = '64kB';
DECLARE collected SCROLL CURSOR FOR
SELECT k, cardinality(array_agg(value) FILTER (WHERE keep)),
       md5(string_agg(value, delimiter)), min(n), sum(n)
FROM retained_collect_input GROUP BY k
HAVING length(string_agg(value, delimiter)) > 0;
FETCH FORWARD 5 FROM collected;
MOVE FORWARD 95 FROM collected;
FETCH FORWARD 4 FROM collected;
MOVE LAST FROM collected;
FETCH BACKWARD 4 FROM collected;
CLOSE collected;
COMMIT;

CREATE FUNCTION retained_collect_note(k text, n integer) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    RAISE NOTICE 'read group % with % elements', k, n;
    RETURN k;
END
$$;
SET enable_sort = off;
SET work_mem = '64kB';
WITH collected AS MATERIALIZED (
    SELECT retained_collect_note(k, cardinality(array_agg(value))) AS k
    FROM retained_collect_input GROUP BY k
)
SELECT (SELECT k FROM collected LIMIT 1),
       retained_collect_note('between readers', 0),
       (SELECT k FROM collected LIMIT 1 OFFSET 2),
       (SELECT k FROM collected LIMIT 1);

-- Whole-row references and tableoid distinguish the null-extended side
-- from a matched row whose label is NULL.
BEGIN;
SET LOCAL enable_mergejoin = off;
SET LOCAL enable_nestloop = off;
DECLARE joined_collect SCROLL CURSOR FOR
SELECT a.k, array_agg(b.label), count(b), count(b.tableoid),
       md5(string_agg(a.value, a.delimiter)), sum(a.n)
FROM retained_collect_input a LEFT JOIN retained_collect_labels b ON a.k = b.k
GROUP BY a.k;
FETCH FORWARD 8 FROM joined_collect;
MOVE FORWARD 90 FROM joined_collect;
-- Revisit the first page after crossing spill batches in both directions.
MOVE BACKWARD 92 FROM joined_collect;
FETCH FORWARD 2 FROM joined_collect;
CLOSE joined_collect;
COMMIT;
RESET work_mem;
RESET enable_sort;
