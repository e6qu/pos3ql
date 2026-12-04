-- A cursor ordered by a volatile expression sorts its rows at the first
-- FETCH, evaluating the key once per input row, and runs its volatile
-- output only for the rows FETCH returns, again whenever FETCH revisits one.
CREATE TABLE cv_rows (a int);
INSERT INTO cv_rows SELECT g FROM generate_series(1, 5) g;
CREATE FUNCTION cv_note(int) RETURNS int LANGUAGE plpgsql AS
  $$ BEGIN RAISE NOTICE 'cv_note %', $1; RETURN $1; END $$;

BEGIN;
DECLARE by_random SCROLL CURSOR FOR
  SELECT a > 0, cv_note(0) FROM cv_rows ORDER BY random();
FETCH 1 FROM by_random;
FETCH 1 FROM by_random;
FETCH PRIOR FROM by_random;
FETCH LAST FROM by_random;
FETCH ABSOLUTE 2 FROM by_random;
COMMIT;
BEGIN;
DECLARE by_shifted SCROLL CURSOR FOR
  SELECT a, cv_note(a) FROM cv_rows ORDER BY a + 0 * random();
FETCH 2 FROM by_shifted;
FETCH PRIOR FROM by_shifted;
FETCH FORWARD 2 FROM by_shifted;
COMMIT;
BEGIN;
DECLARE by_routine SCROLL CURSOR FOR SELECT a, cv_note(a) FROM cv_rows ORDER BY cv_note(a);
FETCH 2 FROM by_routine;
FETCH PRIOR FROM by_routine;
COMMIT;
BEGIN;
DECLARE by_output CURSOR FOR SELECT a, cv_note(a) r FROM cv_rows ORDER BY r DESC;
FETCH 2 FROM by_output;
COMMIT;
