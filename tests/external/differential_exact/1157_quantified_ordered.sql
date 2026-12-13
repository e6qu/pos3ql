CREATE TABLE ordered_input(n int);
INSERT INTO ordered_input VALUES (3), (1), (2);
CREATE SEQUENCE ordered_calls;

SELECT a, a < ANY (
    SELECT CASE WHEN n = 3 THEN 10 / (n - 3) ELSE n + nextval('ordered_calls') * 0 END
    FROM ordered_input ORDER BY n)
FROM (VALUES (0), (1), (0)) o(a);
SELECT currval('ordered_calls');

SELECT setval('ordered_calls', 1, false);
SET enable_material = off;
SELECT a, a < ANY (
    SELECT CASE WHEN n = 3 THEN 10 / (n - 3) ELSE n + nextval('ordered_calls') * 0 END
    FROM ordered_input ORDER BY n)
FROM (VALUES (0), (1), (0)) o(a);
SELECT currval('ordered_calls');

CREATE SEQUENCE ordered_keys;
SELECT k, k < ANY (SELECT nextval('ordered_keys') AS k FROM ordered_input ORDER BY k)
FROM (VALUES (0), (1), (0)) o(k);
SELECT currval('ordered_keys');

CREATE SEQUENCE ordered_key_slots;
SELECT a, (a, 0) < ANY (
    SELECT nextval('ordered_key_slots') AS k, nextval('ordered_key_slots') AS v
    FROM ordered_input ORDER BY k)
FROM (VALUES (0), (1), (0)) o(a);
SELECT currval('ordered_key_slots');

SELECT setval('ordered_key_slots', 1, false);
SELECT a, (a, 0) < ANY (
    SELECT nextval('ordered_key_slots') AS k, nextval('ordered_key_slots') AS v
    FROM ordered_input ORDER BY k, v)
FROM (VALUES (0), (1), (0)) o(a);
SELECT currval('ordered_key_slots');

CREATE SEQUENCE ordered_key_input;
CREATE SEQUENCE ordered_key_output;
SELECT (0, 0) < ANY (
    SELECT nextval('ordered_key_input') AS k, nextval('ordered_key_output') AS v
    FROM ordered_input ORDER BY k);
SELECT currval('ordered_key_input'), currval('ordered_key_output');

SELECT setval('ordered_key_slots', 1, false);
SELECT nextval('ordered_key_slots') AS k, nextval('ordered_key_slots') AS v
FROM ordered_input ORDER BY k;
RESET enable_material;

SELECT cap, 1 < ANY (SELECT n FROM ordered_input ORDER BY n LIMIT cap)
FROM (VALUES (0), (1), (2)) o(cap);
SELECT cap, 1 < ANY (SELECT n FROM ordered_input ORDER BY n LIMIT 1 OFFSET cap)
FROM (VALUES (0), (1), (2)) o(cap);

CREATE SEQUENCE ordered_bounds;
SELECT a, a < ANY (SELECT n + nextval('ordered_bounds') * 0 FROM ordered_input
                   ORDER BY n LIMIT 2 OFFSET 1)
FROM (VALUES (0), (1), (0)) o(a);
SELECT currval('ordered_bounds');

SELECT setval('ordered_bounds', 1, false);
SET enable_material = off;
SELECT a, a < ANY (SELECT n + nextval('ordered_bounds') * 0 FROM ordered_input
                   ORDER BY n LIMIT 2 OFFSET 1)
FROM (VALUES (0), (1), (0)) o(a);
SELECT currval('ordered_bounds');
RESET enable_material;

CREATE TABLE ordered_duplicates(n int, value int);
INSERT INTO ordered_duplicates VALUES (2, 9), (1, 3), (1, 1), (3, 0);
CREATE SEQUENCE ordered_distinct_calls;
SELECT a, a < ANY (
    SELECT DISTINCT ON (n) CASE WHEN n = 3 THEN 10 / (n - 3)
                               ELSE value + nextval('ordered_distinct_calls') * 0 END
    FROM ordered_duplicates ORDER BY n, value)
FROM (VALUES (0), (1), (0)) o(a);
SELECT currval('ordered_distinct_calls');
CHECKPOINT;
SELECT 0 < ALL (SELECT DISTINCT ON (n) value FROM ordered_duplicates);

CREATE TABLE ordered_wide_input(n int, code text);
INSERT INTO ordered_wide_input SELECT g, repeat('x', 1024) FROM generate_series(1, 140) g;
CREATE SEQUENCE ordered_wide_calls;
CHECKPOINT;
SET work_mem = '64kB';

-- The sort can spill its inputs. Evaluation of the output still stops at
-- the deciding row, and the next comparison can rewind the sorted data.
SELECT a, a > ANY (
    SELECT CASE WHEN n = 1 THEN 10 / (n - 1)
                ELSE n + nextval('ordered_wide_calls') * 0 + length(code) * 0 END
    FROM ordered_wide_input ORDER BY n DESC)
FROM (VALUES (141), (139), (141)) o(a);
SELECT currval('ordered_wide_calls');

SELECT setval('ordered_wide_calls', 1, false);
SET enable_material = off;
SELECT a, a > ANY (
    SELECT CASE WHEN n = 1 THEN 10 / (n - 1)
                ELSE n + nextval('ordered_wide_calls') * 0 + length(code) * 0 END
    FROM ordered_wide_input ORDER BY n DESC)
FROM (VALUES (141), (139), (141)) o(a);
SELECT currval('ordered_wide_calls');
RESET enable_material;
RESET work_mem;
