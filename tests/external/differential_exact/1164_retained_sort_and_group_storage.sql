CREATE TABLE pull_sort_rows(id int, k int, n int);
INSERT INTO pull_sort_rows
SELECT g, CASE WHEN g <= 80 THEN 1 ELSE 2 + g / 9 END, g * 13 % 23
FROM generate_series(1, 260) g;
CREATE INDEX pull_sort_rows_k ON pull_sort_rows(k);
CREATE TABLE pull_sort_keys(k int PRIMARY KEY);
INSERT INTO pull_sort_keys SELECT g FROM generate_series(1, 31) g;
ANALYZE pull_sort_rows, pull_sort_keys;
CHECKPOINT;

-- A small bounded heap sorts wide keys while the surrounding query returns
-- only the identifiers. Several fetches and a backward read share the sort.
BEGIN;
DECLARE bounded_sort SCROLL CURSOR FOR
WITH input AS MATERIALIZED (SELECT id, n FROM pull_sort_rows)
SELECT id FROM input
ORDER BY repeat('x', 3500 + n), id DESC LIMIT 10 OFFSET 4;
FETCH NEXT FROM bounded_sort;
FETCH FORWARD 3 FROM bounded_sort;
FETCH PRIOR FROM bounded_sort;
FETCH LAST FROM bounded_sort;
FETCH FIRST FROM bounded_sort;
CLOSE bounded_sort;
COMMIT;

-- A presorted input contains a prefix long enough to switch to a prefix
-- sort, then shorter prefixes that share a batch. Read across both kinds.
SET enable_hashjoin = off;
SET enable_nestloop = off;
SET enable_seqscan = off;
BEGIN;
DECLARE incremental_sort SCROLL CURSOR FOR
SELECT r.k, r.n, r.id
FROM pull_sort_rows r JOIN pull_sort_keys p ON p.k = r.k
ORDER BY r.k, r.n DESC, r.id
LIMIT 16 OFFSET 76;
FETCH FORWARD 6 FROM incremental_sort;
FETCH FORWARD 6 FROM incremental_sort;
FETCH BACKWARD 8 FROM incremental_sort;
FETCH LAST FROM incremental_sort;
CLOSE incremental_sort;
COMMIT;
RESET enable_seqscan;
RESET enable_nestloop;
RESET enable_hashjoin;

-- The input rows of each group are interleaved in the table. Subsequent
-- groups and the scrollable output survive releasing completed inputs.
SET enable_hashagg = off;
BEGIN;
DECLARE folded_groups SCROLL CURSOR FOR
SELECT n, array_agg(id ORDER BY id DESC)
FROM pull_sort_rows GROUP BY n HAVING count(*) > 10 ORDER BY n;
FETCH FORWARD 3 FROM folded_groups;
MOVE FORWARD 14 FROM folded_groups;
FETCH NEXT FROM folded_groups;
FETCH LAST FROM folded_groups;
FETCH FIRST FROM folded_groups;
FETCH NEXT FROM folded_groups;
CLOSE folded_groups;
COMMIT;
RESET enable_hashagg;
