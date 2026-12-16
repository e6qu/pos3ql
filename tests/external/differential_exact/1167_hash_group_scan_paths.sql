CREATE TABLE hash_scan_rows(seq int, k int, n numeric, label text);
INSERT INTO hash_scan_rows VALUES
    (8, 1, 1.000, 'h'), (1, 2, 20.00, 'a'), (7, 2, 10.1, 'g'),
    (3, 1, 1.0, 'c'), (11, 3, 30, 'k'), (9, 1, 1.00, 'i'),
    (5, 3, 30.0, 'e'), (10, 4, NULL, 'j'), (2, 3, 30.00, 'b'),
    (12, 4, 50.00, 'l'), (6, 2, NULL, 'f'), (4, 2, 18.5, 'd');
CREATE INDEX hash_scan_seq ON hash_scan_rows(seq);
ANALYZE hash_scan_rows;
SET enable_seqscan = off;
SET enable_sort = off;
SET enable_bitmapscan = off;

-- The index changes input order within equal numeric minima. Backward
-- fetches read the results the cursor saw from that chosen scan.
EXPLAIN (COSTS OFF)
SELECT k, sum(n), min(n) FROM hash_scan_rows WHERE seq > 0 GROUP BY k;
BEGIN;
DECLARE from_index SCROLL CURSOR FOR
SELECT k, sum(n), min(n) FROM hash_scan_rows WHERE seq > 0 GROUP BY k;
FETCH NEXT FROM from_index;
FETCH FORWARD 2 FROM from_index;
FETCH PRIOR FROM from_index;
FETCH ALL FROM from_index;
CLOSE from_index;
COMMIT;

-- The sort above HashAggregate orders the groups. Their collecting
-- transitions still read each group's rows in the index scan's order.
EXPLAIN (COSTS OFF)
SELECT k, array_agg(seq), min(n)
FROM hash_scan_rows WHERE seq > 0 GROUP BY k ORDER BY k;
SELECT k, array_agg(seq), min(n)
FROM hash_scan_rows WHERE seq > 0 GROUP BY k ORDER BY k;

DROP INDEX hash_scan_seq;
CREATE INDEX hash_scan_cover ON hash_scan_rows(seq) INCLUDE (k, n, label);
VACUUM ANALYZE hash_scan_rows;
EXPLAIN (COSTS OFF)
SELECT k, var_pop(n), max(label) FROM hash_scan_rows WHERE seq > 0 GROUP BY k;
BEGIN;
DECLARE from_cover SCROLL CURSOR FOR
SELECT k, var_pop(n), max(label) FROM hash_scan_rows WHERE seq > 0 GROUP BY k;
FETCH FORWARD 3 FROM from_cover;
FETCH FIRST FROM from_cover;
FETCH ALL FROM from_cover;
CLOSE from_cover;
COMMIT;

SET enable_bitmapscan = on;
SET enable_indexscan = off;
SET enable_indexonlyscan = off;
EXPLAIN (COSTS OFF)
SELECT k, sum(n), min(n) FROM hash_scan_rows WHERE seq > 0 GROUP BY k;
BEGIN;
DECLARE from_bitmap SCROLL CURSOR FOR
SELECT k, sum(n), min(n) FROM hash_scan_rows WHERE seq > 0 GROUP BY k;
MOVE FORWARD 2 FROM from_bitmap;
FETCH PRIOR FROM from_bitmap;
FETCH ALL FROM from_bitmap;
CLOSE from_bitmap;
COMMIT;
RESET enable_sort;
RESET enable_seqscan;
RESET enable_indexscan;
RESET enable_indexonlyscan;
RESET enable_bitmapscan;
