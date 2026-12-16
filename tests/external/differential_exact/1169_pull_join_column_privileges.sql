CREATE TABLE pull_keys(id integer, private_note text);
CREATE TABLE pull_entries(id integer, label text, private_note text);
INSERT INTO pull_keys VALUES (1, 'private'), (3, 'private');
INSERT INTO pull_entries VALUES
    (1, 'one', 'private'), (2, 'two', 'private'),
    (3, 'three', 'private'), (4, 'four', 'private');
ANALYZE pull_keys;
ANALYZE pull_entries;
CREATE ROLE pull_column_reader;
GRANT SELECT (id) ON pull_keys TO pull_column_reader;
GRANT SELECT (id, label) ON pull_entries TO pull_column_reader;
SET ROLE pull_column_reader;

SELECT k.id, e.label FROM pull_keys k JOIN pull_entries e USING (id) ORDER BY k.id;
BEGIN;
DECLARE pull_groups SCROLL CURSOR FOR
SELECT k.id, max(e.label) FROM pull_keys k JOIN pull_entries e ON e.id = k.id
GROUP BY k.id ORDER BY k.id;
FETCH ALL FROM pull_groups;
FETCH BACKWARD 1 FROM pull_groups;
CLOSE pull_groups;
DECLARE pull_lateral CURSOR FOR
SELECT k.id, item.label FROM pull_keys k CROSS JOIN LATERAL (
    SELECT e.id, e.label FROM pull_entries e WHERE e.id BETWEEN k.id AND k.id + 1 LIMIT 2
) item ORDER BY k.id, item.id;
FETCH 1 FROM pull_lateral;
FETCH ALL FROM pull_lateral;
CLOSE pull_lateral;
COMMIT;

-- Permission checks still include a referenced column when no rows are read.
SELECT k.id FROM pull_keys k JOIN pull_entries e ON e.id = k.id
WHERE e.private_note IS NOT NULL LIMIT 0;
SELECT k.id FROM pull_keys k JOIN pull_entries e ON e.id = k.id
WHERE false AND e.private_note IS NOT NULL;
SELECT k.id FROM pull_keys k CROSS JOIN LATERAL (
    SELECT e.private_note FROM pull_entries e WHERE e.id = k.id LIMIT 1
) item;
SELECT k.id FROM pull_keys k CROSS JOIN LATERAL (
    SELECT e.private_note FROM pull_entries e WHERE e.id = k.id LIMIT 1
) item LIMIT 0;
SELECT item.id FROM (SELECT id, private_note FROM pull_entries) item;
SELECT item.id FROM (
    SELECT id, label FROM pull_entries WHERE id = 1
    UNION ALL
    SELECT id, private_note FROM pull_entries WHERE id = 2
) item;
SELECT k.id FROM pull_keys k CROSS JOIN LATERAL (
    SELECT e.label FROM pull_entries e WHERE e.id = k.id LIMIT 1
) item ORDER BY k.id;
WITH pull_entries AS (SELECT 'query value'::text AS private_note)
SELECT private_note FROM pull_entries;
RESET ROLE;
DROP TABLE pull_keys, pull_entries;
DROP ROLE pull_column_reader;
