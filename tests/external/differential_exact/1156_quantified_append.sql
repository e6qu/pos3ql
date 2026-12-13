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

SET enable_material = off;
SELECT a, a < ANY (SELECT append_note(1) UNION ALL SELECT append_note(2)
                  UNION ALL SELECT append_fail(3))
FROM (VALUES (0), (1), (0)) o(a);
CHECKPOINT;
SELECT a, a < ANY (SELECT CASE WHEN n = 3 THEN append_fail(n) ELSE append_note(n) END
                  FROM append_input)
FROM (VALUES (0), (1), (0)) o(a);
RESET enable_material;
