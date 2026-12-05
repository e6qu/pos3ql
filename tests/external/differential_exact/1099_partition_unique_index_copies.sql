-- CREATE TABLE ... PARTITION OF copies the parent's plain unique index beside
-- the partition's own equivalent key constraint; ATTACH PARTITION attaches an
-- existing equivalent constraint index instead.
CREATE TABLE pp (a int, b int) PARTITION BY RANGE (a);
CREATE UNIQUE INDEX pp_a_idx ON pp (a);
CREATE TABLE pp1 PARTITION OF pp (CONSTRAINT pp1_u UNIQUE (a)) FOR VALUES FROM (0) TO (10);
CREATE TABLE pp2 PARTITION OF pp (PRIMARY KEY (a)) FOR VALUES FROM (10) TO (20);
CREATE TABLE pp3 (a int, b int, UNIQUE (a));
ALTER TABLE pp ATTACH PARTITION pp3 FOR VALUES FROM (20) TO (30);
SELECT c.relname, i.inhparent::regclass FROM pg_class c LEFT JOIN pg_inherits i ON i.inhrelid = c.oid
WHERE c.relkind IN ('i', 'I') AND c.relname LIKE 'pp%' ORDER BY 1;
SELECT conrelid::regclass, conname, contype, conindid::regclass, conparentid <> 0 AS has_parent
FROM pg_constraint WHERE conrelid::regclass::text LIKE 'pp%' ORDER BY 1, 2;
INSERT INTO pp VALUES (1, 1), (11, 1), (21, 1);
DROP INDEX pp1_u;
ALTER TABLE pp1 DROP CONSTRAINT pp1_u;
DROP INDEX pp_a_idx;
SELECT c.relname FROM pg_class c WHERE c.relkind IN ('i', 'I') AND c.relname LIKE 'pp%' ORDER BY 1;
