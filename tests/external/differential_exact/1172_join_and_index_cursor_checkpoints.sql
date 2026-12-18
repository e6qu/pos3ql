CREATE TABLE checkpoint_index(k int, payload text);
INSERT INTO checkpoint_index SELECT g, g::text FROM generate_series(1,480) g;
CREATE INDEX ON checkpoint_index(k);
VACUUM ANALYZE checkpoint_index;
CHECKPOINT;

SET enable_seqscan = off;
SET enable_bitmapscan = off;
BEGIN;
DECLARE index_reads CURSOR FOR
SELECT k, payload FROM checkpoint_index ORDER BY k DESC OFFSET 3 LIMIT 360;
SELECT is_scrollable FROM pg_cursors WHERE name = 'index_reads';
MOVE 300 FROM index_reads;
FETCH BACKWARD 3 FROM index_reads;
FETCH ABSOLUTE 25 FROM index_reads;
FETCH ABSOLUTE 290 FROM index_reads;
FETCH ABSOLUTE -1 FROM index_reads;
FETCH PRIOR FROM index_reads;
CLOSE index_reads;

DECLARE index_only_reads SCROLL CURSOR FOR
SELECT k FROM checkpoint_index ORDER BY k OFFSET 4 LIMIT 350;
MOVE 285 FROM index_only_reads;
FETCH ABSOLUTE 109 FROM index_only_reads;
FETCH ABSOLUTE 257 FROM index_only_reads;
FETCH BACKWARD 3 FROM index_only_reads;
CLOSE index_only_reads;
COMMIT;
RESET enable_seqscan;
RESET enable_bitmapscan;

BEGIN;
DECLARE lateral_reads SCROLL CURSOR FOR
WITH shared AS MATERIALIZED (SELECT g AS k FROM generate_series(1,4) g)
SELECT a.k, b.n FROM generate_series(1,180) a(k)
LEFT JOIN LATERAL (
    SELECT a.k * shared.k AS n FROM shared
    WHERE shared.k >= a.k % 2 + 1 AND a.k % 13 <> 0 LIMIT 2 OFFSET 1
) b ON true OFFSET 3 LIMIT 333;
MOVE 310 FROM lateral_reads;
FETCH ABSOLUTE 128 FROM lateral_reads;
FETCH NEXT FROM lateral_reads;
FETCH ABSOLUTE 295 FROM lateral_reads;
FETCH BACKWARD 3 FROM lateral_reads;
FETCH ABSOLUTE -3 FROM lateral_reads;
FETCH RELATIVE -130 FROM lateral_reads;
CLOSE lateral_reads;
COMMIT;
DROP TABLE checkpoint_index;
