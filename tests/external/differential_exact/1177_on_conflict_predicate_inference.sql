CREATE TABLE arbiter_rows (id int, amount numeric, label text, due date, mark int);
CREATE UNIQUE INDEX arbiter_amount ON arbiter_rows (id)
  WHERE amount >= 1.25 AND label < 'middle';
CREATE UNIQUE INDEX arbiter_date ON arbiter_rows (id)
  WHERE due >= DATE '2024-01-01' AND (label = 'a' OR label = 'z');

INSERT INTO arbiter_rows VALUES (1, 2.5, 'a', DATE '2024-02-01', 0);
INSERT INTO arbiter_rows AS proposed VALUES (1, 2.5, 'a', DATE '2024-02-01', 1)
  ON CONFLICT (id) WHERE proposed.amount IN (2, 3) AND (label = 'a' OR label = 'b')
  DO UPDATE SET mark = excluded.mark RETURNING id, mark;

EXPLAIN (COSTS OFF) INSERT INTO arbiter_rows VALUES (1, 2.5, 'a', DATE '2024-02-01', 2)
  ON CONFLICT (id) WHERE amount IN (2, 3) AND label = 'a' AND due > DATE '2024-01-15'
  DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO arbiter_rows VALUES (1, 2.5, 'a', DATE '2024-02-01', 2)
  ON CONFLICT (id) WHERE DATE '2024-01-15' < due AND label = ANY (ARRAY['z', 'a'])
  DO NOTHING;

-- NULL array elements and an empty ANY follow PostgreSQL's proof rules.
EXPLAIN (COSTS OFF) INSERT INTO arbiter_rows VALUES (1, 2.5, 'a', DATE '2024-02-01', 2)
  ON CONFLICT (id) WHERE amount IN (2, NULL) AND label = 'a' DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO arbiter_rows VALUES (1, 2.5, 'a', DATE '2024-02-01', 2)
  ON CONFLICT (id) WHERE amount = ANY ('{}'::numeric[]) DO NOTHING;

-- One unproved OR arm prevents inference, even for an empty source.
INSERT INTO arbiter_rows SELECT 2, 1, 'a', DATE '2024-02-01', 0 WHERE false
  ON CONFLICT (id) WHERE (amount >= 2 AND label = 'a') OR label = 'z' DO NOTHING;
INSERT INTO arbiter_rows VALUES (2, 5, 'a', DATE '2024-02-01', 0)
  ON CONFLICT (id) WHERE amount IN (1, 3) AND label = 'a' DO NOTHING;
INSERT INTO arbiter_rows VALUES (2, 5, 'a', DATE '2024-02-01', 0)
  ON CONFLICT (id) WHERE false AND amount > 2 AND label = 'a' DO NOTHING;

-- The target predicate chooses an index. The index's predicate decides
-- whether each proposed row belongs to it.
INSERT INTO arbiter_rows VALUES (1, 0, 'z', DATE '2023-02-01', 3)
  ON CONFLICT (id) WHERE amount > 2 AND label < 'd' DO NOTHING RETURNING id, mark;
INSERT INTO arbiter_rows VALUES (1, 2.5, 'a', DATE '2024-02-01', 4)
  ON CONFLICT (id) WHERE amount >= 2 AND NOT (label >= 'b') DO NOTHING RETURNING id, mark;

-- Unknown columns and invalid predicate forms fail during analysis.
INSERT INTO arbiter_rows VALUES (2, 5, 'a', DATE '2024-02-01', 0)
  ON CONFLICT (id) WHERE missing = 1 DO NOTHING;
INSERT INTO arbiter_rows VALUES (2, 5, 'a', DATE '2024-02-01', 0)
  ON CONFLICT (id) WHERE count(*) > 0 DO NOTHING;
INSERT INTO arbiter_rows VALUES (2, 5, 'a', DATE '2024-02-01', 0)
  ON CONFLICT (id) WHERE amount > 'bad' DO NOTHING;

SELECT id, amount, label, due, mark FROM arbiter_rows ORDER BY mark;
DROP TABLE arbiter_rows;

CREATE TABLE arbiter_cross (id int, quantity int, reading real, due date, received timestamp);
CREATE UNIQUE INDEX arbiter_quantity ON arbiter_cross (id) WHERE quantity >= 1.25;
CREATE UNIQUE INDEX arbiter_reading ON arbiter_cross (id) WHERE reading >= 1.25;
CREATE UNIQUE INDEX arbiter_due ON arbiter_cross (id) WHERE due >= TIMESTAMP '2024-01-01 01:00';
CREATE UNIQUE INDEX arbiter_received ON arbiter_cross (id) WHERE received >= DATE '2024-01-01';

-- Only the numeric proof of quantity uses the implicit cast of the key.
EXPLAIN (COSTS OFF) INSERT INTO arbiter_cross VALUES (1, 2, 2, '2024-02-01', '2024-02-01')
  ON CONFLICT (id) WHERE quantity > 2 AND reading > 2 AND due >= DATE '2024-01-02'
    AND received > TIMESTAMP '2024-01-02 00:00' DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO arbiter_cross VALUES (1, 2, 2, '2024-02-01', '2024-02-01')
  ON CONFLICT (id) WHERE quantity IN (2, 2.5) DO NOTHING;
DROP TABLE arbiter_cross;

-- Finite dates can exceed the timestamp range and still compare to infinity.
SELECT DATE '300000-01-01' > TIMESTAMP '2024-01-01',
       DATE '300000-01-01' < TIMESTAMP 'infinity',
       TIMESTAMPTZ 'infinity' > DATE '300000-01-01';
SELECT CAST(DATE '300000-01-01' AS timestamp);
SELECT DATE '300000-01-01' + INTERVAL '1 day';

CREATE TABLE arbiter_order (id int);
CREATE UNIQUE INDEX arbiter_first ON arbiter_order (id);
ALTER TABLE arbiter_order ADD CONSTRAINT arbiter_deferred UNIQUE (id) DEFERRABLE;
CREATE UNIQUE INDEX arbiter_last ON arbiter_order (id);
EXPLAIN (COSTS OFF) INSERT INTO arbiter_order VALUES (1) ON CONFLICT (id) DO NOTHING;
INSERT INTO arbiter_order VALUES (1);
INSERT INTO arbiter_order VALUES (1) ON CONFLICT (id) DO NOTHING;
INSERT INTO arbiter_order VALUES (2) ON CONFLICT (id) DO NOTHING;
DROP TABLE arbiter_order;

CREATE TABLE arbiter_nulls (id int, amount numeric);
CREATE UNIQUE INDEX arbiter_false ON arbiter_nulls (id) WHERE false;
CREATE UNIQUE INDEX arbiter_null ON arbiter_nulls (id) WHERE NULL;
EXPLAIN (COSTS OFF) INSERT INTO arbiter_nulls VALUES (1, 2) ON CONFLICT (id) WHERE NULL DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO arbiter_nulls VALUES (1, 2) ON CONFLICT (id) WHERE amount > NULL DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO arbiter_nulls VALUES (1, 2) ON CONFLICT (id) WHERE amount > 1 AND NULL DO NOTHING;
DROP TABLE arbiter_nulls;

CREATE TABLE arbiter_access (id int, state int);
CREATE UNIQUE INDEX arbiter_access_i ON arbiter_access (id) WHERE state > 0;
INSERT INTO arbiter_access VALUES (1, 1);
CREATE ROLE arbiter_loader;
GRANT INSERT, SELECT (id) ON arbiter_access TO arbiter_loader;
SET ROLE arbiter_loader;
INSERT INTO arbiter_access VALUES (1, 1) ON CONFLICT (id) WHERE state > 0 DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO arbiter_access VALUES (1, 1) ON CONFLICT (id) WHERE state > 0 DO NOTHING;
RESET ROLE;
GRANT SELECT (state) ON arbiter_access TO arbiter_loader;
SET ROLE arbiter_loader;
INSERT INTO arbiter_access VALUES (1, 1) ON CONFLICT (id) WHERE state > 0 DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO arbiter_access VALUES (1, 1) ON CONFLICT (id) WHERE state > 0 DO NOTHING;
RESET ROLE;
DROP TABLE arbiter_access;
DROP ROLE arbiter_loader;

-- A routine's identity is part of both the index key and its predicate.
CREATE SCHEMA arbiter_original;
CREATE SCHEMA arbiter_shadow;
CREATE FUNCTION arbiter_original.key_value(v int) RETURNS int LANGUAGE sql IMMUTABLE
  SET search_path TO pg_catalog AS $$ SELECT v % 10 $$;
CREATE FUNCTION arbiter_original.is_active(v int) RETURNS boolean LANGUAGE sql IMMUTABLE
  SET search_path TO pg_catalog AS $$ SELECT v > 0 $$;
CREATE FUNCTION arbiter_shadow.key_value(v int) RETURNS int LANGUAGE sql IMMUTABLE
  SET search_path TO pg_catalog AS $$ SELECT v + 1 $$;
CREATE FUNCTION arbiter_shadow.is_active(v int) RETURNS boolean LANGUAGE sql IMMUTABLE
  SET search_path TO pg_catalog AS $$ SELECT v < 0 $$;
CREATE TABLE arbiter_routines (id int, state int, mark int);
SET search_path = arbiter_original, public;
CREATE UNIQUE INDEX arbiter_routine_key ON arbiter_routines (key_value(id)) WHERE is_active(state);
INSERT INTO arbiter_routines VALUES (11, 1, 0);

SET search_path = arbiter_shadow, public;
INSERT INTO arbiter_routines VALUES (21, 1, 1)
  ON CONFLICT (key_value(id)) WHERE arbiter_original.is_active(state) DO NOTHING;
INSERT INTO arbiter_routines VALUES (21, 1, 1)
  ON CONFLICT (arbiter_original.key_value(id)) WHERE is_active(state) DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO arbiter_routines AS proposed VALUES (21, 1, 1)
  ON CONFLICT (arbiter_original.key_value(proposed.id))
  WHERE arbiter_original.is_active(proposed.state) DO NOTHING;
INSERT INTO arbiter_routines AS proposed VALUES (21, 1, 1)
  ON CONFLICT (arbiter_original.key_value(proposed.id))
  WHERE arbiter_original.is_active(proposed.state)
  DO UPDATE SET mark = excluded.mark RETURNING id, mark;

ALTER FUNCTION arbiter_original.key_value(int) RENAME TO new_key;
ALTER FUNCTION arbiter_original.is_active(int) RENAME TO new_predicate;
INSERT INTO arbiter_routines VALUES (31, 1, 2)
  ON CONFLICT (arbiter_original.new_key(id)) WHERE arbiter_original.new_predicate(state)
  DO UPDATE SET mark = excluded.mark RETURNING id, mark;
RESET search_path;
DROP TABLE arbiter_routines;
DROP FUNCTION arbiter_shadow.key_value(int), arbiter_shadow.is_active(int);
DROP FUNCTION arbiter_original.new_key(int), arbiter_original.new_predicate(int);
DROP SCHEMA arbiter_shadow, arbiter_original;
