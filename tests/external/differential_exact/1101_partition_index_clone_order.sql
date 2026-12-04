-- A partition builds the indexes it takes from its parent, in the parent's
-- index order, before its own keys, so a duplicate names the copy; its own
-- key equivalent to an inherited one stays a second constraint.
CREATE TABLE pp (a int, b int) PARTITION BY RANGE (a);
CREATE UNIQUE INDEX pp_a_idx ON pp (a);
CREATE TABLE pp1 PARTITION OF pp (CONSTRAINT pp1_u UNIQUE (a)) FOR VALUES FROM (0) TO (10);
INSERT INTO pp VALUES (1, 1), (1, 2);
SELECT c.relname, i.inhparent::regclass FROM pg_class c
LEFT JOIN pg_inherits i ON i.inhrelid = c.oid
WHERE c.relkind IN ('i', 'I') AND c.relname LIKE 'pp%' ORDER BY 1;
ALTER TABLE pp1 DROP CONSTRAINT pp1_u;
INSERT INTO pp VALUES (2, 1), (2, 2);
CREATE TABLE qq (a int UNIQUE, b int) PARTITION BY RANGE (a);
CREATE TABLE qq1 PARTITION OF qq (UNIQUE (a)) FOR VALUES FROM (0) TO (10);
SELECT conname, contype, conindid::regclass, conparentid <> 0 AS inherited
FROM pg_constraint WHERE conrelid = 'qq1'::regclass ORDER BY 1;
SELECT indexrelid::regclass, indisunique, indkey FROM pg_index
WHERE indrelid = 'qq1'::regclass ORDER BY 1;
INSERT INTO qq VALUES (1, 1), (1, 2);
ALTER TABLE qq1 DROP CONSTRAINT qq1_a_key;
ALTER TABLE qq1 DROP CONSTRAINT qq1_a_key1;
SELECT conname FROM pg_constraint WHERE conrelid = 'qq1'::regclass ORDER BY 1;
CREATE TABLE rr (a int, b int, UNIQUE (a, b)) PARTITION BY RANGE (a);
CREATE TABLE rr1 PARTITION OF rr (PRIMARY KEY (a, b)) FOR VALUES FROM (0) TO (10);
SELECT conname, contype, conindid::regclass, conparentid <> 0 AS inherited
FROM pg_constraint WHERE conrelid = 'rr1'::regclass ORDER BY 1;
INSERT INTO rr VALUES (1, 1), (1, 1);
CREATE TABLE ss (a int, b int, c int) PARTITION BY LIST (a);
CREATE UNIQUE INDEX ss_ab_idx ON ss (a, b);
ALTER TABLE ss ADD CONSTRAINT ss_ac_key UNIQUE (a, c);
CREATE UNIQUE INDEX ss_abc_idx ON ss (a, b, c);
CREATE TABLE ss1 PARTITION OF ss (PRIMARY KEY (a, b), UNIQUE (a, c)) FOR VALUES IN (1);
SELECT c.relname, i.inhparent::regclass FROM pg_class c
JOIN pg_index x ON x.indexrelid = c.oid
LEFT JOIN pg_inherits i ON i.inhrelid = c.oid
WHERE x.indrelid = 'ss1'::regclass ORDER BY 1;
SELECT conname, contype, conparentid <> 0 AS inherited
FROM pg_constraint WHERE conrelid = 'ss1'::regclass ORDER BY 1;
INSERT INTO ss VALUES (1, 1, 1), (1, 1, 2);
INSERT INTO ss VALUES (1, 1, 1), (1, 2, 1);
INSERT INTO ss VALUES (1, 1, 1), (1, 1, 1);
CREATE TABLE tt (a int, b int, UNIQUE (a)) PARTITION BY RANGE (a);
CREATE TABLE tt1 (a int, b int, UNIQUE (a));
ALTER TABLE tt ATTACH PARTITION tt1 FOR VALUES FROM (0) TO (10);
SELECT conname, conparentid <> 0 AS inherited FROM pg_constraint
WHERE conrelid = 'tt1'::regclass ORDER BY 1;
