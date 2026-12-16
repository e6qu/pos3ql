CREATE TABLE retained_hash_input(k int, n numeric, label text, keep boolean);
INSERT INTO retained_hash_input VALUES
    (3, 5.000, 'z', true), (2, NULL, 'b', true), (1, 1.0, 'alpha', true),
    (3, 7.2500, 'a', true), (2, 4.50, 'c', false), (1, 1.00, 'beta', true),
    (NULL, 2.5, 'null key', true), (5, 'NaN', 'special', false),
    (6, 'Infinity', 'special', false), (6, '-Infinity', 'opposite', false);
CREATE INDEX retained_hash_keys ON retained_hash_input(k);
ANALYZE retained_hash_input;
SET enable_sort = off;
SET enable_indexscan = off;
SET enable_indexonlyscan = off;
SET enable_bitmapscan = off;

-- A sequential scan supplies the hash grouping even though the table has
-- an index. Fetch and move revisit returned values, including their scale.
BEGIN;
DECLARE retained_hash_cursor SCROLL CURSOR FOR
SELECT k, sum(n), avg(n), min(n), min(label), max(label),
       var_pop(n) FILTER (WHERE keep),
       stddev_samp(k::bigint) FILTER (WHERE keep)
FROM retained_hash_input GROUP BY k;
FETCH NEXT FROM retained_hash_cursor;
FETCH FORWARD 2 FROM retained_hash_cursor;
FETCH PRIOR FROM retained_hash_cursor;
MOVE LAST FROM retained_hash_cursor;
FETCH FIRST FROM retained_hash_cursor;
FETCH ALL FROM retained_hash_cursor;
CLOSE retained_hash_cursor;
COMMIT;

CREATE FUNCTION retained_hash_note(k int, n numeric, label text)
RETURNS text LANGUAGE plpgsql AS $$
BEGIN
    RAISE NOTICE 'project group %, total %, minimum %', k, n, label;
    RETURN label;
END
$$;
WITH groups AS MATERIALIZED (
    SELECT retained_hash_note(k, sum(n) FILTER (WHERE keep), min(label)) AS label
    FROM retained_hash_input GROUP BY k
)
SELECT (SELECT label FROM groups LIMIT 1),
       retained_hash_note(99, 99, 'between readers'),
       (SELECT label FROM groups LIMIT 1 OFFSET 2),
       (SELECT label FROM groups LIMIT 1);

-- Small work_mem makes the changing copied transition states and numeric
-- accumulators affect the hash table's spill and output order.
CREATE TABLE retained_hash_spill(k text, n numeric, label text);
INSERT INTO retained_hash_spill
SELECT g::text, g::numeric / 100, 'z' || repeat(md5(g::text), 16)
FROM generate_series(1, 256) AS g;
INSERT INTO retained_hash_spill
SELECT g::text, -g::numeric / 100000, 'a' || repeat(md5(g::text), 24)
FROM generate_series(256, 1, -1) AS g;
ANALYZE retained_hash_spill;
SET work_mem = '64kB';
BEGIN;
DECLARE retained_hash_spilled SCROLL CURSOR FOR
SELECT k, sum(n), avg(n), min(label)
FROM retained_hash_spill GROUP BY k;
FETCH FORWARD 5 FROM retained_hash_spilled;
MOVE FORWARD 110 FROM retained_hash_spilled;
FETCH FORWARD 3 FROM retained_hash_spilled;
MOVE LAST FROM retained_hash_spilled;
FETCH BACKWARD 4 FROM retained_hash_spilled;
CLOSE retained_hash_spilled;
COMMIT;
RESET work_mem;
RESET enable_bitmapscan;
RESET enable_indexonlyscan;
RESET enable_indexscan;
RESET enable_sort;
