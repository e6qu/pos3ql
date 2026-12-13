CREATE FUNCTION append_note(n int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN
    RAISE NOTICE 'append %', n;
    RETURN n;
END;
$$;
CREATE FUNCTION append_fail(n int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'append % failed', n;
END;
$$;

SELECT a, a < ANY (SELECT append_note(1) UNION ALL SELECT append_note(2)
                  UNION ALL SELECT append_fail(3))
FROM (VALUES (0), (1), (0)) o(a);
SELECT a, a >= ALL (SELECT append_note(1) UNION ALL SELECT append_note(2)
                   UNION ALL SELECT append_fail(3))
FROM (VALUES (0), (1), (0)) o(a);

CREATE TABLE append_input(n int);
INSERT INTO append_input VALUES (1), (2), (3);

SELECT a, a < ANY ((SELECT append_note(n) FROM append_input LIMIT 2 OFFSET 1)
                  UNION ALL SELECT append_fail(4))
FROM (VALUES (0), (2), (0)) o(a);

SELECT 0 < ANY (SELECT append_note(1)
                UNION ALL (SELECT n FROM append_input OFFSET append_fail(4)));

SELECT a, a < ANY (SELECT 1 UNION ALL (SELECT 2 OFFSET append_note(0)))
FROM (VALUES (0), (1), (0)) o(a);

SET enable_material = off;
SELECT a, a < ANY (SELECT append_note(1) UNION ALL SELECT append_note(2)
                  UNION ALL SELECT append_fail(3))
FROM (VALUES (0), (1), (0)) o(a);
CHECKPOINT;
SELECT a, a < ANY (SELECT CASE WHEN n = 3 THEN append_fail(n) ELSE append_note(n) END
                  FROM append_input)
FROM (VALUES (0), (1), (0)) o(a);
RESET enable_material;

-- In the object-store run, the checkpoint leaves this input in an SST.
-- Each comparison resumes the producer after the saved prefix.
SELECT a, a < ANY (SELECT CASE WHEN n = 3 THEN append_fail(n) ELSE append_note(n) END
                  FROM append_input)
FROM (VALUES (0), (1), (0)) o(a);

CREATE TABLE append_wide_input(n int);
INSERT INTO append_wide_input SELECT g FROM generate_series(1, 80) g;
CREATE SEQUENCE append_wide_calls;
CHECKPOINT;

-- The first comparison fills more than one prefix buffer. The second
-- extends that prefix and the third reads its first row again.
SELECT a, a < ANY (
    SELECT CASE WHEN n = 80 THEN (1 / (n - 80))::text
                ELSE lpad(nextval('append_wide_calls')::text, 4, '0') || repeat('x', 1024)
           END
    FROM append_wide_input)
FROM (VALUES ('0070'::text), ('0075'), ('0001')) o(a);
SELECT currval('append_wide_calls');

-- A projected value can be larger than an object block even when the
-- source row is small. A later comparison can still reuse it.
SELECT encode(a, 'hex'), a < ANY (
    SELECT decode(repeat(n::text, 600000), 'hex') FROM append_input WHERE n <= 2)
FROM (VALUES (decode('00', 'hex')), (decode('11', 'hex')), (decode('33', 'hex'))) o(a);
