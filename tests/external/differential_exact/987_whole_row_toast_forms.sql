-- Whole-row references and ROW(...) over rows with wide values keep every
-- field intact: the composite's text form, its fields and their lengths read
-- back the same for short, compressible and out-of-line values, also
-- through subqueries, casts, UNION ALL and CREATE TABLE AS. A record field
-- longer than 8 kB renders whole.
CREATE TABLE wr (id int, a text, b text, c text);
INSERT INTO wr VALUES (1, repeat('a', 3000), 'short', NULL);
INSERT INTO wr VALUES (2, repeat('ab', 5000), repeat('x', 100), 'c');
INSERT INTO wr VALUES (3, (SELECT string_agg(md5(i::text), '') FROM generate_series(1, 300) i), 'q', 'r');
INSERT INTO wr VALUES (4, 'tiny', 'b', 'c');
SELECT id, length(a), length(wr::text), md5(wr::text), md5((wr.*)::text), md5(ROW(a, b)::text), md5(ROW(id, a, b, c)::text), md5(((wr.*)::wr)::text), md5(ROW(a)::text) FROM wr ORDER BY id;
SELECT id, length(x::text), md5(x::text) FROM (SELECT id, wr AS x FROM wr) s ORDER BY id;
SELECT id, md5(ROW(a, 'lit')::text), md5(ROW(a || '')::text), md5(ROW(ROW(a), 1)::text) FROM wr ORDER BY id;
SELECT id, length(t::text), md5((t.*)::text) FROM wr t ORDER BY id;
SELECT id, length((wr).a), length((ROW(a, b)).f1), length((wr).b) FROM wr ORDER BY id;
SELECT id, length(wr::text) FROM wr WHERE id = 1 UNION ALL SELECT id, length(wr::text) FROM wr WHERE id = 2 ORDER BY 1;
SELECT id, length(wr::text), md5(wr::text) = md5(ROW(wr.*)::text) FROM wr ORDER BY id;
SELECT length(ROW(repeat('x', 9000), repeat('y', 10))::text), length(ROW(repeat('x', 9000))::text);
SELECT (ROW(repeat('x', 9000) || ' z', 1)::text) LIKE '("x%x z",1)';
ANALYZE wr;
SELECT attname, null_frac FROM pg_stats WHERE tablename = 'wr' ORDER BY attname;
CREATE TABLE wr3 AS SELECT id, wr AS x FROM wr WHERE id = 4;
SELECT id, length(x::text), length((x).a) FROM wr3 ORDER BY id;
DROP TABLE wr3;
DROP TABLE wr;
CREATE TABLE wide (id int, t text, j json, k text);
ALTER TABLE wide ALTER COLUMN t SET STORAGE EXTERNAL;
INSERT INTO wide VALUES (1, repeat('t', 3000), NULL, repeat('k', 900)), (2, NULL, (SELECT json_agg(i) FROM generate_series(1, 2000) i), (SELECT string_agg(i::text, ',') FROM generate_series(1, 2000) i)), (3, 'u', '1', 'v');
SELECT id, length(t), length(j::text), length(k), md5(wide::text), md5(ROW(t, j)::text), md5(ROW(j)::text), md5(ROW(k, j)::text), md5(ROW(wide.*)::text) FROM wide ORDER BY id;
ANALYZE wide;
SELECT attname, null_frac FROM pg_stats WHERE tablename = 'wide' ORDER BY attname;
DROP TABLE wide;
