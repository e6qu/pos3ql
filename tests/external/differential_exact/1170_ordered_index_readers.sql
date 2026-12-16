CREATE TABLE ordered_reader_input(id integer, label text);
INSERT INTO ordered_reader_input
SELECT n, 'label ' || n FROM generate_series(1, 96) AS n;
CREATE INDEX ordered_reader_keys ON ordered_reader_input(id) INCLUDE (label);
VACUUM ANALYZE ordered_reader_input;
SET enable_seqscan = off;
SET enable_bitmapscan = off;

SELECT id AS ordered_id, label FROM ordered_reader_input WHERE id >= 20
ORDER BY ordered_id DESC LIMIT 4 OFFSET 2;

BEGIN;
DECLARE ordered_reader SCROLL CURSOR FOR
SELECT id, label FROM ordered_reader_input WHERE id >= 20
ORDER BY 1 DESC LIMIT 9 OFFSET 2;
FETCH FORWARD 2 FROM ordered_reader;
MOVE FORWARD 3 FROM ordered_reader;
FETCH BACKWARD 3 FROM ordered_reader;
FETCH NEXT FROM ordered_reader;
MOVE LAST FROM ordered_reader;
FETCH BACKWARD 2 FROM ordered_reader;
CLOSE ordered_reader;
COMMIT;

RESET enable_seqscan;
RESET enable_bitmapscan;
