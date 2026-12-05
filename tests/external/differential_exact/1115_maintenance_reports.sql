-- CLUSTER reads PostgreSQL's option list and older `index ON table` form,
-- clusters each leaf partition of a partitioned table, and reports VERBOSE
-- as PostgreSQL does; REINDEX VERBOSE reports each index (and, concurrently,
-- each table). The usage figures and CLUSTER's scan are the server's own
-- and masked by the comparator. The tables have no TOAST table, whose name
-- would carry the server's own table OID.
CREATE TABLE zq (a int PRIMARY KEY, b text);
INSERT INTO zq SELECT g, 'x' FROM generate_series(1, 5) g;
CLUSTER VERBOSE zq USING zq_pkey;
CLUSTER (VERBOSE on) zq;
CLUSTER (VERBOSE 'off') zq;
CLUSTER (Verbose) zq;
CLUSTER (VERBOSE, foo) zq;
CLUSTER (foo) nope;
CLUSTER (foo) zq USING;
CLUSTER ("verbose") zq;
CLUSTER (VERBOSE 2) zq;
CLUSTER ();
CLUSTER VERBOSE zq_pkey ON zq;
CLUSTER zq USING nope;
CLUSTER zq USING public.zq_pkey;
CLUSTER nope ON zq;
CREATE TABLE zp (a int) PARTITION BY RANGE (a);
CREATE TABLE zp1 PARTITION OF zp FOR VALUES FROM (1) TO (10);
CREATE TABLE zp2 PARTITION OF zp FOR VALUES FROM (10) TO (20) PARTITION BY RANGE (a);
CREATE TABLE zp21 PARTITION OF zp2 FOR VALUES FROM (10) TO (15);
CREATE INDEX ON zp (a);
INSERT INTO zp VALUES (1), (2), (11);
CLUSTER zp;
CLUSTER zp USING zp_a_idx;
SELECT c.relname, i.indisclustered FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid WHERE c.relname LIKE 'zp%' ORDER BY 1;
CLUSTER zp1;
CLUSTER zp2 USING zp2_a_idx;
ALTER TABLE zp CLUSTER ON zp_a_idx;
CREATE INDEX zpb ON zp1 (a);
CLUSTER zp USING zpb;
CLUSTER VERBOSE zp USING zp_a_idx;
CREATE ROLE zr;
GRANT ALL ON zp, zp1 TO zr;
SET ROLE zr;
CLUSTER VERBOSE zp USING zp_a_idx;
CLUSTER;
RESET ROLE;
REVOKE ALL ON zp, zp1 FROM zr;
DROP ROLE zr;
CREATE TABLE zz (a int);
CREATE INDEX zzi ON zz (a);
CLUSTER zp USING zzi;
CLUSTER VERBOSE zq;
DROP TABLE zp, zq, zz;
CREATE SCHEMA zs;
CREATE TABLE zs.zq (a int PRIMARY KEY, b int UNIQUE);
CREATE TABLE zs.zr (a int);
CREATE INDEX ON zs.zq (b);
REINDEX (VERBOSE) TABLE zs.zq;
REINDEX (VERBOSE) TABLE CONCURRENTLY zs.zq;
REINDEX (VERBOSE) INDEX zs.zq_pkey;
REINDEX (VERBOSE) INDEX CONCURRENTLY zs.zq_pkey;
REINDEX (VERBOSE) TABLE zs.zr;
REINDEX (VERBOSE) TABLE CONCURRENTLY zs.zr;
REINDEX SCHEMA CONCURRENTLY zs;
CREATE TABLE zs.p (a int) PARTITION BY LIST (a);
CREATE TABLE zs.p1 PARTITION OF zs.p FOR VALUES IN (1);
CREATE INDEX pi ON zs.p (a);
REINDEX (VERBOSE) TABLE zs.p;
REINDEX (VERBOSE) INDEX zs.pi;
REINDEX (VERBOSE) TABLE CONCURRENTLY zs.p;
REINDEX (VERBOSE) INDEX CONCURRENTLY zs.pi;
DROP SCHEMA zs CASCADE;
