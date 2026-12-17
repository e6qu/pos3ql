CREATE TABLE checkpoint_rows(id integer, payload text);
INSERT INTO checkpoint_rows SELECT i, repeat('x', 64) FROM generate_series(1,500) i;
CHECKPOINT;

BEGIN;
DECLARE table_reads SCROLL CURSOR FOR
SELECT id, length(payload) FROM checkpoint_rows WHERE id % 2 = 0 OFFSET 3 LIMIT 225;
MOVE 200 FROM table_reads;
FETCH BACKWARD 3 FROM table_reads;
FETCH ABSOLUTE 40 FROM table_reads;
FETCH ABSOLUTE 202 FROM table_reads;
FETCH ABSOLUTE -3 FROM table_reads;
FETCH NEXT FROM table_reads;
CLOSE table_reads;

DECLARE generated_reads SCROLL CURSOR FOR
SELECT a, b, ord FROM ROWS FROM (generate_series(1,2600), generate_series(10,960))
WITH ORDINALITY AS s(a,b,ord) WHERE a % 2 = 0;
MOVE 1290 FROM generated_reads;
FETCH BACKWARD 4 FROM generated_reads;
FETCH ABSOLUTE 440 FROM generated_reads;
FETCH ABSOLUTE 1050 FROM generated_reads;
FETCH PRIOR FROM generated_reads;
CLOSE generated_reads;

DECLARE appended_reads SCROLL CURSOR FOR
SELECT i FROM generate_series(1,230) i
UNION ALL SELECT i FROM generate_series(231,460) i
UNION ALL SELECT i FROM generate_series(461,690) i OFFSET 2 LIMIT 650;
MOVE 620 FROM appended_reads;
FETCH ABSOLUTE 462 FROM appended_reads;
FETCH BACKWARD 4 FROM appended_reads;
FETCH ABSOLUTE 224 FROM appended_reads;
FETCH FORWARD 8 FROM appended_reads;
FETCH ABSOLUTE -1 FROM appended_reads;
FETCH PRIOR FROM appended_reads;
CLOSE appended_reads;

DECLARE shared_reads SCROLL CURSOR FOR
WITH shared AS MATERIALIZED (SELECT i FROM generate_series(1,320) i)
SELECT * FROM shared WHERE i % 2 = 0;
MOVE 150 FROM shared_reads;
FETCH PRIOR FROM shared_reads;
FETCH ABSOLUTE 33 FROM shared_reads;
FETCH LAST FROM shared_reads;
CLOSE shared_reads;
COMMIT;
DROP TABLE checkpoint_rows;
