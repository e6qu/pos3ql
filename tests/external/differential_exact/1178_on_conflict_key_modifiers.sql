CREATE TABLE conflict_keys (id int PRIMARY KEY, label text, mark int);
CREATE UNIQUE INDEX conflict_default ON conflict_keys (label);
CREATE UNIQUE INDEX conflict_pattern ON conflict_keys (label COLLATE "C" text_pattern_ops);
CREATE UNIQUE INDEX conflict_repeated ON conflict_keys
  (label COLLATE "C", label COLLATE "POSIX" text_pattern_ops);
CREATE UNIQUE INDEX conflict_expression ON conflict_keys
  (lower(label) COLLATE "C" text_pattern_ops);
INSERT INTO conflict_keys VALUES (1, 'A', 0);

EXPLAIN (COSTS OFF) INSERT INTO conflict_keys VALUES (2, 'A', 1)
  ON CONFLICT (label) DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO conflict_keys VALUES (2, 'A', 1)
  ON CONFLICT (label COLLATE "C") DO NOTHING;
-- These two class names share one family and input type. Both modifiers
-- must match the same position of a repeated index key.
EXPLAIN (COSTS OFF) INSERT INTO conflict_keys VALUES (2, 'A', 1)
  ON CONFLICT (label COLLATE "C" varchar_pattern_ops) DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO conflict_keys VALUES (2, 'A', 1)
  ON CONFLICT (label COLLATE "POSIX" pg_catalog.text_pattern_ops) DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO conflict_keys VALUES (2, 'A', 1)
  ON CONFLICT (label COLLATE "POSIX" text_ops) DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO conflict_keys VALUES (2, 'A', 1)
  ON CONFLICT (label COLLATE "C" text_ops, label COLLATE "POSIX" text_pattern_ops) DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO conflict_keys AS proposed VALUES (2, 'A', 1)
  ON CONFLICT ((proposed.label) COLLATE "C") DO NOTHING;
INSERT INTO conflict_keys AS proposed VALUES (2, 'a', 1)
  ON CONFLICT (pg_catalog.lower(proposed.label) COLLATE "C" varchar_pattern_ops)
  DO UPDATE SET mark = excluded.mark RETURNING id, mark;

INSERT INTO conflict_keys VALUES (1, 'other', 2)
  ON CONFLICT (id pg_catalog.int4_ops) DO NOTHING;
INSERT INTO conflict_keys VALUES (1, 'other', 2)
  ON CONFLICT (id int4_ops (unused_option=1)) DO NOTHING;
INSERT INTO conflict_keys VALUES (1, 'other', 2) ON CONFLICT (id int8_ops) DO NOTHING;
INSERT INTO conflict_keys VALUES (1, 'other', 2) ON CONFLICT (id COLLATE "C") DO NOTHING;
INSERT INTO conflict_keys VALUES (1, 'other', 2) ON CONFLICT (id missing_ops) DO NOTHING;
INSERT INTO conflict_keys VALUES (1, 'other', 2) ON CONFLICT (id missing_schema.int4_ops) DO NOTHING;
INSERT INTO conflict_keys VALUES (1, 'other', 2) ON CONFLICT (label COLLATE missing_collation) DO NOTHING;
INSERT INTO conflict_keys VALUES (1, 'other', 2) ON CONFLICT (id DESC) DO NOTHING;
INSERT INTO conflict_keys VALUES (1, 'other', 2) ON CONFLICT (id NULLS LAST) DO NOTHING;
INSERT INTO conflict_keys VALUES (1, 'other', 2) ON CONFLICT (id+0) DO NOTHING;
INSERT INTO conflict_keys VALUES (1, 'other', 2) ON CONFLICT (((SELECT 1))) DO NOTHING;
INSERT INTO conflict_keys VALUES (1, 'other', 2) ON CONFLICT (count(label)) DO NOTHING;
INSERT INTO conflict_keys VALUES (1, 'other', 2) ON CONFLICT ((row_number() OVER ())) DO NOTHING;
INSERT INTO conflict_keys VALUES (1, 'other', 2) ON CONFLICT (generate_series(1,2)) DO NOTHING;
INSERT INTO conflict_keys VALUES (1, 'other', 2) ON CONFLICT (id) WHERE generate_series(1,2)=1 DO NOTHING;
INSERT INTO conflict_keys VALUES (1, 'other', 2) ON CONFLICT ((conflict_keys)) DO NOTHING;

CREATE COLLATION conflict_collation FROM "C";
CREATE UNIQUE INDEX conflict_named_collation ON conflict_keys (label COLLATE conflict_collation)
  WHERE mark > 0;
ALTER COLLATION conflict_collation RENAME TO conflict_renamed_collation;
EXPLAIN (COSTS OFF) INSERT INTO conflict_keys VALUES (2, 'A', 1)
  ON CONFLICT (label COLLATE conflict_renamed_collation) WHERE mark >= 1 DO NOTHING;
DROP INDEX conflict_named_collation;
DROP COLLATION conflict_renamed_collation;

CREATE SCHEMA conflict_classes;
CREATE FUNCTION conflict_classes.int_compare(int, int) RETURNS int LANGUAGE sql IMMUTABLE
  AS $$ SELECT CASE WHEN $1 < $2 THEN -1 WHEN $1 > $2 THEN 1 ELSE 0 END $$;
CREATE OPERATOR FAMILY conflict_classes.int_family USING btree;
CREATE OPERATOR CLASS conflict_classes.int_first FOR TYPE int4 USING btree
  FAMILY conflict_classes.int_family AS OPERATOR 1 <, OPERATOR 3 =,
  FUNCTION 1 conflict_classes.int_compare(int4, int4);
CREATE OPERATOR CLASS conflict_classes.int_second FOR TYPE int4 USING btree
  FAMILY conflict_classes.int_family AS STORAGE int4;
CREATE UNIQUE INDEX conflict_custom ON conflict_keys (mark conflict_classes.int_first);
EXPLAIN (COSTS OFF) INSERT INTO conflict_keys VALUES (2, 'other', 1)
  ON CONFLICT (mark conflict_classes.int_second) DO NOTHING;
SET search_path = conflict_classes, public;
INSERT INTO conflict_keys VALUES (2, 'other', 1)
  ON CONFLICT (mark int_second) DO NOTHING;
RESET search_path;
INSERT INTO conflict_keys VALUES (2, 'other', 1)
  ON CONFLICT (mark int4_ops) DO NOTHING;
DROP INDEX conflict_custom;
DROP OPERATOR CLASS conflict_classes.int_second USING btree;
DROP OPERATOR CLASS conflict_classes.int_first USING btree;
DROP OPERATOR FAMILY conflict_classes.int_family USING btree;
DROP FUNCTION conflict_classes.int_compare(int, int);
DROP SCHEMA conflict_classes;

CREATE TABLE conflict_exclusion (id int, label text,
  CONSTRAINT conflict_excl EXCLUDE USING btree ((lower(label)) WITH =) WHERE (id > 0));
CREATE ROLE conflict_loader;
GRANT INSERT ON conflict_keys, conflict_exclusion TO conflict_loader;
GRANT SELECT (label) ON conflict_exclusion TO conflict_loader;
SET ROLE conflict_loader;
INSERT INTO conflict_keys VALUES (1, 'other', 2)
  ON CONFLICT ON CONSTRAINT conflict_keys_pkey DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO conflict_keys VALUES (1, 'other', 2)
  ON CONFLICT ON CONSTRAINT conflict_keys_pkey DO NOTHING;
INSERT INTO conflict_exclusion VALUES (1, 'A')
  ON CONFLICT ON CONSTRAINT conflict_excl DO NOTHING;
RESET ROLE;
GRANT SELECT (id) ON conflict_keys, conflict_exclusion TO conflict_loader;
SET ROLE conflict_loader;
INSERT INTO conflict_keys VALUES (1, 'other', 2)
  ON CONFLICT ON CONSTRAINT conflict_keys_pkey DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO conflict_keys VALUES (1, 'other', 2)
  ON CONFLICT ON CONSTRAINT conflict_keys_pkey DO NOTHING;
INSERT INTO conflict_exclusion VALUES (1, 'A')
  ON CONFLICT ON CONSTRAINT conflict_excl DO NOTHING;
RESET ROLE;
DROP TABLE conflict_keys, conflict_exclusion;
DROP ROLE conflict_loader;

-- A candidate can belong only to the last of the inferred indexes. Check
-- that both leaf tables reach it and EXPLAIN lists every name in full.
CREATE TABLE many_arbiters (id int, flag int, mark int) PARTITION BY RANGE (id);
CREATE TABLE many_arbiters_first PARTITION OF many_arbiters FOR VALUES FROM (0) TO (10);
CREATE TABLE many_arbiters_second PARTITION OF many_arbiters FOR VALUES FROM (10) TO (20);
CREATE UNIQUE INDEX many_arbiter_one_with_a_long_name_for_the_conflict_plan ON many_arbiters (id) WHERE flag <= 1;
CREATE UNIQUE INDEX many_arbiter_two_with_a_long_name_for_the_conflict_plan ON many_arbiters (id) WHERE flag <= 2;
CREATE UNIQUE INDEX many_arbiter_three_with_a_long_name_for_the_conflict_plan ON many_arbiters (id) WHERE flag <= 3;
CREATE UNIQUE INDEX many_arbiter_four_with_a_long_name_for_the_conflict_plan ON many_arbiters (id) WHERE flag <= 4;
CREATE UNIQUE INDEX many_arbiter_five_with_a_long_name_for_the_conflict_plan ON many_arbiters (id) WHERE flag <= 5;
CREATE UNIQUE INDEX many_arbiter_six_with_a_long_name_for_the_conflict_plan ON many_arbiters (id) WHERE flag <= 6;
CREATE UNIQUE INDEX many_arbiter_seven_with_a_long_name_for_the_conflict_plan ON many_arbiters (id) WHERE flag <= 7;
CREATE UNIQUE INDEX many_arbiter_eight_with_a_long_name_for_the_conflict_plan ON many_arbiters (id) WHERE flag <= 8;
CREATE UNIQUE INDEX many_arbiter_nine_with_a_long_name_for_the_conflict_plan ON many_arbiters (id) WHERE flag <= 9;
CREATE UNIQUE INDEX many_arbiter_ten_with_a_long_name_for_the_conflict_plan ON many_arbiters (id) WHERE flag <= 10;
CREATE UNIQUE INDEX many_arbiter_eleven_with_a_long_name_for_the_conflict_plan ON many_arbiters (id) WHERE flag <= 11;
CREATE UNIQUE INDEX many_arbiter_twelve_with_a_long_name_for_the_conflict_plan ON many_arbiters (id) WHERE flag <= 12;
EXPLAIN (COSTS OFF) INSERT INTO many_arbiters VALUES (1, 12, 1)
  ON CONFLICT (id) WHERE flag = 0 DO NOTHING;
EXPLAIN (COSTS OFF, FORMAT JSON) INSERT INTO many_arbiters VALUES (1, 12, 1)
  ON CONFLICT (id) WHERE flag = 0 DO NOTHING;
INSERT INTO many_arbiters VALUES (1, 12, 1), (11, 12, 11)
  ON CONFLICT (id) WHERE flag = 0 DO NOTHING;
INSERT INTO many_arbiters VALUES (1, 12, 2), (11, 12, 12)
  ON CONFLICT (id) WHERE flag = 0 DO UPDATE SET mark = excluded.mark RETURNING id, mark;
DROP TABLE many_arbiters;
