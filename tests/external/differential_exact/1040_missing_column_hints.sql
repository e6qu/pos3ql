-- A missing column's DETAIL and HINT, as PostgreSQL's errorMissingColumn
-- gives them: the closest column by Levenshtein distance over every FROM
-- item of the query and of the queries enclosing it, two equally close
-- ones, none for three, and an explanation when the exact column exists
-- only out of reach. ALTER TABLE names the relation in its message.
CREATE SCHEMA missing_hints;
SET search_path = missing_hints, public;
CREATE TABLE ht (abc int, abe int, xyz int, "Mixed" int);
CREATE TABLE hu (abc int, qqq int);
CREATE TABLE hw (abc int, abe int);
CREATE UNIQUE INDEX ON ht (abc);
CREATE VIEW hv AS SELECT abc, abe, xyz FROM ht;
CREATE VIEW hx (pqr, stu) AS SELECT abc, xyz FROM ht;
CREATE FUNCTION diag(query text) RETURNS TABLE (state text, message text, detail text, hint text)
LANGUAGE plpgsql AS $$
BEGIN
  EXECUTE query;
EXCEPTION WHEN OTHERS THEN
  GET STACKED DIAGNOSTICS state = RETURNED_SQLSTATE, message = MESSAGE_TEXT,
    detail = PG_EXCEPTION_DETAIL, hint = PG_EXCEPTION_HINT;
  RETURN NEXT;
END
$$;
SELECT q, d.* FROM unnest(ARRAY[
  'SELECT abd FROM ht',
  'SELECT abx FROM ht',
  'SELECT ht.abd FROM ht',
  'SELECT xyy FROM ht, hu',
  'SELECT abq FROM ht, hu',
  'SELECT mixed FROM ht',
  'SELECT qqx FROM ht JOIN hu USING (abc)',
  'SELECT abd FROM ht, hu, hw',
  'SELECT t.ab FROM ht t',
  'SELECT abcdefgh FROM ht',
  'SELECT hu.q FROM ht, hu',
  'SELECT hux.qqq FROM ht, hu',
  'SELECT * FROM ht WHERE EXISTS (SELECT 1 FROM hu WHERE qqq = xyy)',
  'SELECT * FROM ht, (SELECT xyz) s',
  'SELECT * FROM ht a JOIN ht b ON a.abc = b.abe WHERE xyz = 1',
  'SELECT abc FROM ht UNION SELECT abd FROM hu',
  'SELECT abc FROM ht UNION SELECT abc FROM hu ORDER BY abd',
  'SELECT abc FROM ht UNION SELECT abc FROM hu UNION SELECT abc FROM hw ORDER BY ab',
  'SELECT abc FROM ht UNION SELECT abc FROM hu ORDER BY abc + 1',
  'SELECT abc FROM ht UNION SELECT abc FROM hu ORDER BY ht.abc',
  'SELECT abc FROM ht UNION SELECT abc FROM hu ORDER BY 2',
  'SELECT xyz FROM ht UNION SELECT qqq FROM hu ORDER BY qqq',
  'INSERT INTO ht SELECT abd FROM hu',
  'INSERT INTO ht SELECT xyz FROM hu',
  'INSERT INTO ht SELECT qqx FROM hu',
  'INSERT INTO ht (abc) SELECT ht.abc FROM hu',
  'INSERT INTO hv SELECT xyz FROM hu',
  'INSERT INTO hv AS t SELECT xyz FROM hu',
  'INSERT INTO hv (abc) SELECT hv.abc FROM hu',
  'INSERT INTO hx SELECT stu FROM hu',
  'INSERT INTO hx SELECT stv FROM hu',
  'SELECT * FROM ht WHERE EXISTS (SELECT ht.xyz AS zzq FROM hu UNION SELECT zzz FROM hu)',
  'SELECT * FROM ht WHERE EXISTS (SELECT ht.xyz + hu.qqq AS zzq FROM hu UNION SELECT zzz FROM hu)',
  'SELECT * FROM ht WHERE abc IN (SELECT qqq FROM hu WHERE hu.abc = ht.abe UNION SELECT qqx FROM hu)',
  'SELECT * FROM ht, LATERAL (SELECT ht.xyz AS lat FROM hu UNION SELECT lau FROM hu) s',
  'SELECT (SELECT max(z) FROM (SELECT ht.abe AS mmm FROM hu UNION ALL SELECT mmn FROM hu) s(z)) FROM ht',
  'INSERT INTO ht (abc) VALUES (1) ON CONFLICT (abc) DO UPDATE SET abe = excluded.abd',
  'INSERT INTO ht (abc) VALUES (1) ON CONFLICT (abc) DO UPDATE SET abe = abd',
  'UPDATE ht SET abc = abd',
  'CREATE INDEX ON ht (abd)',
  'CREATE INDEX ON ht (abc) INCLUDE (abd)',
  'ALTER TABLE ht ALTER COLUMN abd TYPE text',
  'ALTER TABLE ht ALTER COLUMN abd SET DEFAULT 1',
  'ALTER TABLE ht ALTER COLUMN abd DROP NOT NULL',
  'ALTER TABLE ht ALTER COLUMN abd SET STATISTICS 10',
  'ALTER TABLE ht RENAME COLUMN abd TO z'
]) WITH ORDINALITY AS u(q, n), LATERAL diag(q) d ORDER BY n;
DROP SCHEMA missing_hints CASCADE;
