-- Rows longer than TOAST's 2032-byte threshold keep every value intact:
-- wide text and bytea values (repetitive, incompressible, multibyte, under
-- different column storage settings) read back with the same length and
-- digest after INSERT, UPDATE and ALTER TABLE ... SET STORAGE, and ANALYZE
-- counts the same rows.
CREATE TABLE ts (id int, a text, b text, c bytea);
INSERT INTO ts VALUES (1, repeat('y', 1500), repeat('y', 1500), NULL);
INSERT INTO ts VALUES (2, repeat('x', 3000), NULL, NULL);
INSERT INTO ts VALUES (3, repeat('abcdefghij', 300), 'short', NULL);
INSERT INTO ts VALUES (4, repeat('y', 100), repeat('w', 100), NULL);
INSERT INTO ts SELECT 5, string_agg(md5(i::text), ''), NULL, NULL FROM generate_series(1, 300) i;
INSERT INTO ts SELECT 6, NULL, NULL, decode(string_agg(md5(i::text), ''), 'hex') FROM generate_series(1, 200) i;
INSERT INTO ts VALUES (7, repeat('é', 1500), repeat('z', 40), '\x00');
SELECT id, length(a), md5(a), length(b), md5(b), length(c), md5(c) FROM ts ORDER BY id;
UPDATE ts SET b = 'z' WHERE id = 1;
UPDATE ts SET id = 12 WHERE id = 2;
UPDATE ts SET b = repeat('v', 1900) WHERE id = 4;
SELECT id, length(a), md5(a), length(b), md5(b), length(c), md5(c) FROM ts ORDER BY id;
ALTER TABLE ts ALTER COLUMN b SET STORAGE EXTERNAL;
INSERT INTO ts VALUES (8, repeat('k', 1200), repeat('k', 1200), NULL);
ALTER TABLE ts ALTER COLUMN a SET STORAGE MAIN;
INSERT INTO ts VALUES (9, repeat('m', 3000), repeat('n', 30), NULL);
SELECT id, length(a), md5(a), length(b), md5(b), length(c), md5(c) FROM ts ORDER BY id;
CREATE TABLE tp (id int, v text);
-- Eight transactions keep each under the forced-spill run's 256 KiB memtable.
INSERT INTO tp SELECT i, repeat(chr(65 + i % 26), 2100 + i % 50) FROM generate_series(1, 50) i;
INSERT INTO tp SELECT i, repeat(chr(65 + i % 26), 2100 + i % 50) FROM generate_series(51, 100) i;
INSERT INTO tp SELECT i, repeat(chr(65 + i % 26), 2100 + i % 50) FROM generate_series(101, 150) i;
INSERT INTO tp SELECT i, repeat(chr(65 + i % 26), 2100 + i % 50) FROM generate_series(151, 200) i;
INSERT INTO tp SELECT i, repeat(chr(65 + i % 26), 2100 + i % 50) FROM generate_series(201, 250) i;
INSERT INTO tp SELECT i, repeat(chr(65 + i % 26), 2100 + i % 50) FROM generate_series(251, 300) i;
INSERT INTO tp SELECT i, repeat(chr(65 + i % 26), 2100 + i % 50) FROM generate_series(301, 350) i;
INSERT INTO tp SELECT i, repeat(chr(65 + i % 26), 2100 + i % 50) FROM generate_series(351, 400) i;
VACUUM ANALYZE tp;
SELECT reltuples FROM pg_class WHERE relname = 'tp';
SELECT max(length(v)), min(length(v)), count(*) FROM tp;
DROP TABLE ts, tp;
