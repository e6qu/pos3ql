-- A whole-row reference has its table's row type, so comparing it with an
-- untyped literal reads the literal as an anonymous record, which
-- PostgreSQL cannot input (0A000), however the comparison is spelled.
CREATE SCHEMA whole_row_literals;
SET search_path = whole_row_literals;
CREATE TABLE wr (a int, b text);
INSERT INTO wr VALUES (1, 'a');
SELECT ROW(1, 2) = '(1,2)';
SELECT wr = '(1,a)' FROM wr;
SELECT * FROM wr WHERE wr <> '(1,a)';
SELECT * FROM wr WHERE wr < '(1,a)';
SELECT * FROM wr WHERE '(1,a)' = wr;
SELECT * FROM wr WHERE wr IS DISTINCT FROM '(1,a)';
SELECT * FROM wr WHERE wr IN ('(1,a)');
SELECT * FROM wr WHERE wr = ANY('{"(1,a)"}');
SELECT wr.* = '(1,a)' FROM wr;
SELECT * FROM wr w WHERE w = '(1,a)';
SELECT x = '(1,a)' FROM (SELECT wr FROM wr) s(x);
SELECT wr = wr FROM wr;
SELECT wr = (1, 'a') FROM wr;
SELECT wr = '(1,a)'::wr FROM wr;
SELECT pg_typeof(w) FROM wr w;
RESET search_path;
DROP SCHEMA whole_row_literals CASCADE;
