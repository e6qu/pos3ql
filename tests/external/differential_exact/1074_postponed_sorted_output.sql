-- PostgreSQL's planner runs volatile output, and costly output under a
-- LIMIT, after the sort (`make_sort_input_target`): only for the rows the
-- sort, DISTINCT ON and LIMIT return. A scrollable cursor's sort keeps the
-- input rows and their sort keys, so a volatile output item runs again each
-- time FETCH revisits a row, whatever expression orders the rows.
CREATE TABLE ps_rows (a int, b int);
INSERT INTO ps_rows SELECT g, 10 - g FROM generate_series(1, 6) g;
CREATE SEQUENCE ps_seq;
CREATE FUNCTION ps_note(int) RETURNS int LANGUAGE plpgsql AS
  $$ BEGIN RAISE NOTICE 'ps_note %', $1; RETURN $1; END $$;

SELECT DISTINCT ON (a % 3) a % 3, ps_note(a) FROM ps_rows ORDER BY a % 3, a LIMIT 2;
SELECT DISTINCT ON (a % 3) a % 3 AS k, ps_note(a) FROM ps_rows ORDER BY 1, a LIMIT 2;
SELECT DISTINCT ON (a % 3) a + 0, ps_note(a) FROM ps_rows ORDER BY a % 3, a OFFSET 1 LIMIT 1;
SELECT a % 3, ps_note(a) FROM ps_rows ORDER BY a % 3, a LIMIT 2;
SELECT a + 1, ps_note(a) FROM ps_rows ORDER BY a LIMIT 2;
SELECT DISTINCT ON (a % 3) a % 3, ps_note(a) FROM ps_rows ORDER BY a % 3, a;
-- A correlated subquery that scans a table is costly and runs after the
-- sort; one with no FROM costs little and runs for every row.
SELECT a, (SELECT b FROM ps_rows x WHERE x.a = 10 / (ps_rows.a - 1))
  FROM ps_rows ORDER BY a DESC LIMIT 2;
SELECT a, (SELECT 10 / (ps_rows.a - 1)) FROM ps_rows ORDER BY a DESC LIMIT 2;
SELECT a, (SELECT 10 / (ps_rows.a - 1) + 1 + 2 + 3 + 4 + 5 + 6)
  FROM ps_rows ORDER BY a DESC LIMIT 2;

BEGIN;
DECLARE by_position SCROLL CURSOR FOR SELECT a, nextval('ps_seq') FROM ps_rows ORDER BY 2;
FETCH 2 FROM by_position;
FETCH PRIOR FROM by_position;
FETCH LAST FROM by_position;
COMMIT;
BEGIN;
DECLARE by_expression SCROLL CURSOR FOR
  SELECT a, nextval('ps_seq') + a FROM ps_rows ORDER BY a + b, a;
FETCH 2 FROM by_expression;
FETCH PRIOR FROM by_expression;
FETCH ABSOLUTE 2 FROM by_expression;
FETCH ALL FROM by_expression;
FETCH BACKWARD 2 FROM by_expression;
COMMIT;
BEGIN;
DECLARE by_output SCROLL CURSOR FOR SELECT a + b, nextval('ps_seq') FROM ps_rows ORDER BY 1, a;
FETCH 2 FROM by_output;
FETCH PRIOR FROM by_output;
COMMIT;
BEGIN;
DECLARE by_alias SCROLL CURSOR FOR
  SELECT a, nextval('ps_seq'), a * 2 AS d FROM ps_rows ORDER BY d DESC;
FETCH 2 FROM by_alias;
FETCH PRIOR FROM by_alias;
FETCH FIRST FROM by_alias;
COMMIT;
BEGIN;
DECLARE by_column SCROLL CURSOR FOR SELECT a, nextval('ps_seq') FROM ps_rows ORDER BY b - a LIMIT 3;
FETCH 2 FROM by_column;
FETCH PRIOR FROM by_column;
FETCH LAST FROM by_column;
COMMIT;
BEGIN;
DECLARE failing CURSOR FOR SELECT a FROM ps_rows ORDER BY 10 / (a - 3);
FETCH 1 FROM failing;
ROLLBACK;
SELECT currval('ps_seq');

DROP FUNCTION ps_note(int);
DROP SEQUENCE ps_seq;
DROP TABLE ps_rows;
