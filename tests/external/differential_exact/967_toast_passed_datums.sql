-- Large values survive being passed between statements: INSERT ... SELECT,
-- CREATE TABLE AS, derived tables, sorts, joins, binary-coercible casts,
-- COALESCE, CASE and UPDATE keep every value intact.
CREATE TABLE src (id int, a text, b text);
INSERT INTO src VALUES (1, repeat('y', 1500), repeat('y', 1500));
INSERT INTO src VALUES (2, repeat('x', 3000), 'short');
INSERT INTO src SELECT 3, string_agg(md5(i::text), ''), NULL FROM generate_series(1, 300) i;
SELECT id, length(a), md5(a), length(b) FROM src ORDER BY id;
CREATE TABLE dst (id int, a text);
INSERT INTO dst SELECT id, a FROM src;
INSERT INTO dst SELECT id + 10, a || '' FROM src;
INSERT INTO dst SELECT id + 20, a FROM (SELECT id, a FROM src ORDER BY id DESC) s;
INSERT INTO dst SELECT s.id + 30, t.a FROM src s JOIN src t ON t.id = s.id;
INSERT INTO dst SELECT id + 40, coalesce(a, 'z') FROM src;
INSERT INTO dst SELECT id + 50, CASE WHEN id > 1 THEN a ELSE b END FROM src;
SELECT id, length(a), md5(a) FROM dst ORDER BY id;
SELECT id, length(a), length(a::varchar), length(coalesce(b, a))
  FROM src ORDER BY id;
SELECT id, length(a), md5(a) FROM (SELECT id, a FROM src ORDER BY id DESC) s ORDER BY id;
CREATE TABLE made AS SELECT id, a FROM src;
SELECT id, length(a), md5(a) FROM made ORDER BY id;
UPDATE src SET b = a WHERE id = 1;
UPDATE src SET b = a WHERE id = 3;
SELECT id, length(a), md5(a), length(b), md5(b) FROM src ORDER BY id;
DROP TABLE src, dst, made;
