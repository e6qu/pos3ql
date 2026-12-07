-- Which constraint fails first when a row breaks several at once, as
-- PostgreSQL checks them. A written row (INSERT, UPDATE, COPY, ON CONFLICT,
-- MERGE) checks the domains of the values it forms first, then BEFORE
-- triggers run, then generated columns (with their domains), NOT NULL in
-- column order, CHECK constraints by name, the partition constraint, keys,
-- a view's CHECK OPTION, and foreign keys last. ALTER TABLE computes each
-- row's new values (retyped columns, then added ones, each checking its
-- domain), then generated columns, NOT NULL, and its rebuilt, added and
-- validated CHECK constraints, row by row; new keys are built before that
-- scan without a rewrite and after it with one; foreign keys run last, one
-- at a time over every row. The tr() and tv() calls show which checks ran.
CREATE FUNCTION tr(tag text, ok boolean) RETURNS boolean LANGUAGE plpgsql AS
  $$BEGIN RAISE NOTICE '%', tag; RETURN ok; END$$;
CREATE FUNCTION tv(tag text, v int) RETURNS int LANGUAGE plpgsql AS
  $$BEGIN RAISE NOTICE '%', tag; RETURN v; END$$;

-- writes
CREATE SCHEMA writes;
SET search_path = writes, public;
CREATE DOMAIN d1 AS int CHECK (tr('d1 ' || VALUE, VALUE > 0));
CREATE DOMAIN d2 AS int CHECK (tr('d2 ' || VALUE, VALUE > 0));
CREATE DOMAIN dnn AS int NOT NULL;
CREATE TABLE w (
  a int NOT NULL,
  b d1,
  c d2,
  e int NOT NULL,
  CONSTRAINT z CHECK (tr('z', a > 0)),
  CONSTRAINT m CHECK (tr('m', e > 0)),
  CONSTRAINT k CHECK (tr('k', b IS NULL OR b < 100))
);
-- Insert: domains (column order), then NOT NULL (column order), then checks by name.
INSERT INTO w VALUES (NULL, -1, -2, NULL);
INSERT INTO w (c, b, a, e) VALUES (-2, -1, NULL, NULL);
INSERT INTO w VALUES (NULL, 1, 2, NULL);
INSERT INTO w VALUES (1, 1, 2, NULL);
INSERT INTO w VALUES (-1, 1, 2, -1);
INSERT INTO w VALUES (1, 200, 2, -1);
INSERT INTO w VALUES (1, 1, 1, 1);
-- Update: same order over the new row.
UPDATE w SET c = -5, a = NULL;
UPDATE w SET e = NULL, a = -1;
UPDATE w SET e = -1, a = -1;
UPDATE w SET e = -1, b = 500;
-- Copy: domain input runs as fields are read, in the column list's order.
COPY w (c, b, a, e) FROM STDIN;
-2	-1	\N	\N
\.
COPY w FROM STDIN;
\N	-1	-2	\N
\.
COPY w FROM STDIN;
-1	1	1	\N
\.
COPY w FROM STDIN;
-1	1	1	-1
\.
-- A domain NOT NULL on an omitted column fails before the other checks.
CREATE TABLE v (a int CHECK (tr('va', a > 0)), n dnn, b d1);
INSERT INTO v (a, b) VALUES (-1, -1);
INSERT INTO v (b, a) VALUES (-1, -1);
INSERT INTO v (a) VALUES (-1);
COPY v (a, b) FROM STDIN;
-1	-1
\.
COPY v (b) FROM STDIN;
-1
\.
-- Unique and foreign keys come after the row's own checks.
CREATE TABLE p (id int PRIMARY KEY);
INSERT INTO p VALUES (1);
CREATE TABLE u (id int UNIQUE CHECK (tr('uc', id < 10)), ref int REFERENCES p, n int NOT NULL);
INSERT INTO u VALUES (5, 1, 1);
INSERT INTO u VALUES (5, 9, 1);
INSERT INTO u VALUES (50, 9, 1);
INSERT INTO u VALUES (6, 9, NULL);
INSERT INTO u VALUES (5, 9, NULL);
-- A partition written directly checks its constraints before its bound.
CREATE TABLE pr (k int, x int CHECK (tr('px', x > 0))) PARTITION BY RANGE (k);
CREATE TABLE pr1 PARTITION OF pr FOR VALUES FROM (0) TO (10);
INSERT INTO pr1 VALUES (50, -1);
INSERT INTO pr1 VALUES (50, 1);
INSERT INTO pr VALUES (50, -1);
INSERT INTO pr VALUES (5, 1);
UPDATE pr1 SET k = 50, x = -1;
UPDATE pr SET k = 50, x = -1;
-- Generated columns are computed before the checks.
CREATE TABLE g (a int, s int GENERATED ALWAYS AS (a * 2) STORED NOT NULL CHECK (tr('gs', s > 0)), CHECK (tr('ga', a > -100)));
INSERT INTO g VALUES (-1);
INSERT INTO g VALUES (NULL);
INSERT INTO g VALUES (-1000);

-- alter_rows
CREATE SCHEMA alter_rows;
SET search_path = alter_rows, public;
CREATE DOMAIN d1 AS int CHECK (tr('d1 ' || VALUE, VALUE > 0));
CREATE DOMAIN d2 AS int CHECK (tr('d2 ' || VALUE, VALUE > 0));
CREATE DOMAIN dnn AS int NOT NULL;
CREATE TABLE t (a int, b int);
INSERT INTO t VALUES (1, 1), (2, 2);
-- Added checks run per row, in the order the subcommands added them.
ALTER TABLE t ADD CONSTRAINT z CHECK (tr('z', a > 0)), ADD CONSTRAINT y CHECK (tr('y', b > 0));
ALTER TABLE t ADD CONSTRAINT q CHECK (tr('q', a > 5)), ADD CONSTRAINT p CHECK (tr('p', b > 5));
ALTER TABLE t ADD CONSTRAINT p CHECK (tr('p', b > 5)), ADD CONSTRAINT q CHECK (tr('q', a > 5));
-- A new column's checks come before ADD CONSTRAINT's, whatever the order written.
ALTER TABLE t ADD CONSTRAINT q CHECK (tr('q', a > 5)), ADD COLUMN c int DEFAULT 0 CHECK (tr('c', c > 0));
ALTER TABLE t ADD CONSTRAINT q CHECK (tr('q', a > 5)), ADD COLUMN c int CHECK (tr('c', c > 0)) CHECK (tr('c2', c IS NOT NULL));
-- With a rewrite.
ALTER TABLE t ADD CONSTRAINT q CHECK (tr('q', a > 5)), ADD COLUMN c float8 DEFAULT random() CHECK (tr('c', c > 5));
-- NOT NULL before checks; all valid not-nulls in column order.
ALTER TABLE t ADD COLUMN n int NOT NULL, ADD CONSTRAINT q CHECK (tr('q', a > 5));
ALTER TABLE t ADD CONSTRAINT q CHECK (tr('q', a > 5)), ADD COLUMN n int CHECK (tr('n', n > 0)) NOT NULL;
INSERT INTO t VALUES (3, NULL);
ALTER TABLE t ADD CONSTRAINT q CHECK (tr('q', a > 5)), ALTER COLUMN b SET NOT NULL;
ALTER TABLE t ADD CONSTRAINT bnn NOT NULL b, ADD CONSTRAINT q CHECK (tr('q', a > 5));
ALTER TABLE t ADD CONSTRAINT q CHECK (tr('q', a > 5)), ALTER COLUMN a SET NOT NULL, ADD COLUMN r float8 DEFAULT random();
ALTER TABLE t ALTER COLUMN a SET NOT NULL, ADD COLUMN s int NOT NULL DEFAULT 1;
ALTER TABLE t ADD COLUMN s int NOT NULL DEFAULT 1, ADD COLUMN s2 int NOT NULL;
DELETE FROM t WHERE b IS NULL;
-- Domains of new or retyped columns are evaluated with the row, before NOT NULL and checks.
ALTER TABLE t ADD CONSTRAINT q CHECK (tr('q', a > 5)), ADD COLUMN x d1 DEFAULT -1;
ALTER TABLE t ADD COLUMN n int NOT NULL, ADD COLUMN x d1 DEFAULT -1;
ALTER TABLE t ADD COLUMN x d1 DEFAULT -1, ADD COLUMN y d2 DEFAULT -2;
ALTER TABLE t ADD COLUMN y d2 DEFAULT -2, ADD COLUMN x d1 DEFAULT -1;
ALTER TABLE t ADD COLUMN x d1 DEFAULT -1, ALTER COLUMN b TYPE d2 USING -b;
ALTER TABLE t ALTER COLUMN b TYPE d2 USING -b, ALTER COLUMN a TYPE d1 USING -a;
ALTER TABLE t ALTER COLUMN a TYPE d1 USING -a, ALTER COLUMN b TYPE d2 USING -b;
ALTER TABLE t ADD COLUMN xn dnn;
ALTER TABLE t ADD COLUMN x d1, ADD COLUMN xn dnn;
ALTER TABLE t ADD CONSTRAINT q CHECK (tr('q', a > 5)), ALTER COLUMN a TYPE dnn USING NULL;
ALTER TABLE t ADD CONSTRAINT q CHECK (tr('q', a > 5)), ALTER COLUMN a TYPE d1;
-- Rebuilt checks come before added ones.
ALTER TABLE t ADD CONSTRAINT q CHECK (tr('q', a > 5)), ALTER COLUMN a TYPE bigint USING -a;
ALTER TABLE t ADD CONSTRAINT q CHECK (tr('q', a > 5)), ALTER COLUMN b TYPE bigint USING -b, ALTER COLUMN a TYPE bigint USING -a;
ALTER TABLE t ALTER COLUMN b TYPE bigint USING -b, ALTER COLUMN a TYPE bigint USING -a;
ALTER TABLE t ALTER COLUMN a TYPE bigint USING -a, ALTER COLUMN b TYPE bigint USING -b;
-- Unique and exclusion: built before the scan without a rewrite, after it with one.
INSERT INTO t VALUES (1, 1);
ALTER TABLE t ADD CONSTRAINT q CHECK (tr('q', a > 5)), ADD CONSTRAINT tu UNIQUE (a);
ALTER TABLE t ADD CONSTRAINT tu UNIQUE (a), ADD CONSTRAINT q CHECK (tr('q', a > 5));
ALTER TABLE t ADD CONSTRAINT tu UNIQUE (a), ADD CONSTRAINT q CHECK (tr('q', a > 5)), ADD COLUMN r float8 DEFAULT random();
ALTER TABLE t ADD CONSTRAINT tu UNIQUE (a), ADD COLUMN n int NOT NULL;
ALTER TABLE t ADD CONSTRAINT tu UNIQUE (a), ADD COLUMN n int NOT NULL DEFAULT NULL, ADD COLUMN r float8 DEFAULT random();
ALTER TABLE t ADD PRIMARY KEY (a);
ALTER TABLE t ADD CONSTRAINT tx EXCLUDE USING btree (a WITH =), ADD CONSTRAINT q CHECK (tr('q', a > 5));
ALTER TABLE t ADD CONSTRAINT tx EXCLUDE USING btree (a WITH =), ADD CONSTRAINT q CHECK (tr('q', a > 5)), ADD COLUMN r float8 DEFAULT random();
CREATE INDEX ON t (a);
TRUNCATE t;
INSERT INTO t VALUES (1, 1), (2, 2);
-- Foreign keys run in a final pass, after every row's checks.
CREATE TABLE pk (id int PRIMARY KEY);
ALTER TABLE t ADD CONSTRAINT tf FOREIGN KEY (a) REFERENCES pk, ADD CONSTRAINT q CHECK (tr('q', a > 5));
ALTER TABLE t ADD CONSTRAINT tf FOREIGN KEY (a) REFERENCES pk, ADD COLUMN n int NOT NULL;
ALTER TABLE t ADD CONSTRAINT tf FOREIGN KEY (a) REFERENCES pk, ADD CONSTRAINT tu UNIQUE (b);
INSERT INTO t VALUES (2, 2);
ALTER TABLE t ADD CONSTRAINT tf FOREIGN KEY (a) REFERENCES pk, ADD CONSTRAINT tu UNIQUE (b);
TRUNCATE t;
INSERT INTO t VALUES (1, 1), (2, 2);
ALTER TABLE t ADD CONSTRAINT tf2 FOREIGN KEY (b) REFERENCES pk, ADD CONSTRAINT tf1 FOREIGN KEY (a) REFERENCES pk;
-- NOT VALID constraints validate later, in the VALIDATE subcommands' order, after added checks.
ALTER TABLE t ADD CONSTRAINT v2 CHECK (tr('v2', a > 5)) NOT VALID, ADD CONSTRAINT v1 CHECK (tr('v1', b > 5)) NOT VALID;
INSERT INTO t VALUES (10, 10);
ALTER TABLE t VALIDATE CONSTRAINT v1, VALIDATE CONSTRAINT v2;
ALTER TABLE t VALIDATE CONSTRAINT v2, VALIDATE CONSTRAINT v1;
ALTER TABLE t VALIDATE CONSTRAINT v2, ADD CONSTRAINT q CHECK (tr('q', a > 5));
ALTER TABLE t VALIDATE CONSTRAINT v2, ADD COLUMN n int NOT NULL;
ALTER TABLE t ADD CONSTRAINT nv NOT NULL a NOT VALID;
ALTER TABLE t VALIDATE CONSTRAINT v2, VALIDATE CONSTRAINT nv;
ALTER TABLE t ADD CONSTRAINT f3 FOREIGN KEY (a) REFERENCES pk NOT VALID;
ALTER TABLE t VALIDATE CONSTRAINT f3, VALIDATE CONSTRAINT v2;
DELETE FROM t WHERE a = 10;
-- Per row, not per constraint.
TRUNCATE t;
INSERT INTO t VALUES (1, 1), (2, 2);
ALTER TABLE t DROP CONSTRAINT v1, DROP CONSTRAINT v2, DROP CONSTRAINT f3;
ALTER TABLE t ADD CONSTRAINT z CHECK (tr('z', a > 0)), ADD CONSTRAINT y CHECK (tr('y', b > 0)), ADD COLUMN r float8 DEFAULT random();

-- alter_values
CREATE SCHEMA alter_values;
SET search_path = alter_values, public;
CREATE DOMAIN d1 AS int CHECK (tr('d1 ' || coalesce(VALUE::text, 'null'), VALUE > 0));
CREATE DOMAIN dnn AS int NOT NULL;
CREATE TABLE t (a int, b int);
INSERT INTO t VALUES (1, 1), (2, 2);
-- Per row: each row runs every new check before the next row.
ALTER TABLE t ADD CONSTRAINT z CHECK (tr('z', a > 0)), ADD CONSTRAINT y CHECK (tr('y', b > 0));
ALTER TABLE t ADD CONSTRAINT x CHECK (tr('x', a > 0)), ADD CONSTRAINT w CHECK (tr('w', b > 0)), ADD COLUMN r float8 DEFAULT random();
-- New values: ordinary ones in pass order, then generated ones, then not-null, then checks.
ALTER TABLE t ADD COLUMN g int GENERATED ALWAYS AS (tv('g', a)) STORED CHECK (tr('gc', g > 5)), ADD COLUMN h int DEFAULT tv('h', 1) CHECK (tr('hc', h > 0));
ALTER TABLE t ADD COLUMN h int DEFAULT tv('h', 1) CHECK (tr('hc', h > 0)), ALTER COLUMN b TYPE bigint USING tv('b', b);
ALTER TABLE t ADD COLUMN g int GENERATED ALWAYS AS (tv('g', a)) STORED NOT NULL, ADD COLUMN h int DEFAULT tv('h', NULL) NOT NULL;
-- A domain column added without a default checks NULL against the domain.
ALTER TABLE t ADD COLUMN m d1;
ALTER TABLE t ADD COLUMN m d1 DEFAULT NULL;
ALTER TABLE t ADD COLUMN m d1 CHECK (tr('mc', m > 0)), ADD COLUMN n int NOT NULL;
-- Copy leaves an omitted domain column without a default NULL.
CREATE TABLE v (a int CHECK (tr('va', a > 0)), n dnn, b d1);
COPY v (a, b) FROM STDIN;
1	1
\.
COPY v (a) FROM STDIN;
-1
\.
SELECT * FROM v;
INSERT INTO v (a, n) VALUES (5, 5);
INSERT INTO v (a, n) VALUES (-5, 5);
-- A whole-row check is not rebuilt by a column type change.
CREATE TABLE wr (a int, b int, CONSTRAINT wc CHECK (tr('wc', wr IS NOT NULL)));
INSERT INTO wr VALUES (1, 1);
ALTER TABLE wr ALTER COLUMN a TYPE bigint;
ALTER TABLE wr ALTER COLUMN a TYPE int, ADD CONSTRAINT wq CHECK (tr('wq', a > 0));
-- A check reading two retyped columns is rebuilt once, at its first column.
CREATE TABLE two (a int, b int, c int, CONSTRAINT c1 CHECK (tr('c1', c > 0)), CONSTRAINT ab CHECK (tr('ab', a + b > 0)), CONSTRAINT c2 CHECK (tr('c2', b > 0)), CONSTRAINT c0 CHECK (tr('c0', a > 0)));
INSERT INTO two VALUES (1, 1, 1);
ALTER TABLE two ALTER COLUMN b TYPE bigint, ALTER COLUMN a TYPE bigint;
ALTER TABLE two ALTER COLUMN a TYPE int, ALTER COLUMN c TYPE bigint, ALTER COLUMN b TYPE int;
-- A rebuilt check added in a later pass keeps its creation order among checks on the same column.
CREATE TABLE ord (a int, CONSTRAINT m2 CHECK (tr('m2', a > 0)));
ALTER TABLE ord ADD CONSTRAINT a1 CHECK (tr('a1', a > 0));
ALTER TABLE ord ADD CONSTRAINT z0 CHECK (tr('z0', a < 100));
INSERT INTO ord VALUES (1);
ALTER TABLE ord ALTER COLUMN a TYPE bigint;
ALTER TABLE ord DROP CONSTRAINT m2;
ALTER TABLE ord ADD CONSTRAINT m2 CHECK (tr('m2', a > 0));
ALTER TABLE ord ALTER COLUMN a TYPE int;
-- SET EXPRESSION recomputes the column and rebuilds its checks.
CREATE TABLE ge (a int, s int GENERATED ALWAYS AS (a) STORED CONSTRAINT sc CHECK (tr('sc', s > 0)), CONSTRAINT ac CHECK (tr('ac', a > 0)));
INSERT INTO ge VALUES (1);
ALTER TABLE ge ALTER COLUMN s SET EXPRESSION AS (tv('s', -a));
ALTER TABLE ge ALTER COLUMN s SET EXPRESSION AS (tv('s', -a)), ADD CONSTRAINT nq CHECK (tr('nq', a > 5));
-- Partition bound on ATTACH vs the table's own new checks.
CREATE TABLE pr (k int) PARTITION BY RANGE (k);
CREATE TABLE pr2 (k int);
INSERT INTO pr2 VALUES (50);
ALTER TABLE pr2 ADD CONSTRAINT kc CHECK (tr('kc', k < 10));
ALTER TABLE pr ATTACH PARTITION pr2 FOR VALUES FROM (0) TO (10);

-- write_paths
CREATE SCHEMA write_paths;
SET search_path = write_paths, public;
CREATE DOMAIN d1 AS int CHECK (tr('d1 ' || coalesce(VALUE::text, 'null'), VALUE > 0));
CREATE DOMAIN d2 AS int CHECK (tr('d2 ' || coalesce(VALUE::text, 'null'), VALUE > 0));
CREATE TABLE w (a int NOT NULL, b d1, c d2, CONSTRAINT k CHECK (tr('k', a > 0)));
INSERT INTO w VALUES (1, 1, 1);
-- An update checks the domains of the columns it assigns, in column order.
UPDATE w SET c = -5, b = -1;
UPDATE w SET c = 5;
UPDATE w SET a = 2;
UPDATE w SET b = DEFAULT;
-- Domain checks precede BEFORE triggers; a trigger's assignment checks its own.
CREATE FUNCTION fix() RETURNS trigger LANGUAGE plpgsql AS
  $$BEGIN RAISE NOTICE 'trigger %', NEW.b; NEW.b := 7; RETURN NEW; END$$;
CREATE TRIGGER fix BEFORE INSERT OR UPDATE ON w FOR EACH ROW EXECUTE FUNCTION fix();
INSERT INTO w VALUES (1, -1, 1);
INSERT INTO w VALUES (NULL, 1, 1);
CREATE OR REPLACE FUNCTION fix() RETURNS trigger LANGUAGE plpgsql AS
  $$BEGIN RAISE NOTICE 'trigger %', NEW.b; NEW.b := -7; RETURN NEW; END$$;
INSERT INTO w VALUES (1, 1, 1);
UPDATE w SET a = 3;
DROP TRIGGER fix ON w;
-- A view's check option runs after the table's own constraints.
CREATE VIEW wv AS SELECT * FROM w WHERE a < 100 WITH CHECK OPTION;
INSERT INTO wv VALUES (500, 1, 1);
INSERT INTO wv VALUES (-500, 1, 1);
INSERT INTO wv (b, c) VALUES (1, 1);
UPDATE wv SET a = -500;
UPDATE wv SET a = 500;
CREATE UNIQUE INDEX ON w (a);
INSERT INTO wv VALUES (1, 1, 1);
INSERT INTO wv VALUES (1000, 1, 1);
INSERT INTO w VALUES (1000, 1, 1);
INSERT INTO wv VALUES (1000, 1, 1);
-- ON CONFLICT DO UPDATE and MERGE assign as an update does.
INSERT INTO w VALUES (1, 1, 1) ON CONFLICT (a) DO UPDATE SET c = -9, b = -8;
INSERT INTO w VALUES (1, 1, 1) ON CONFLICT (a) DO UPDATE SET a = NULL, c = -9;
MERGE INTO w USING (VALUES (1)) s(x) ON w.a = s.x WHEN MATCHED THEN UPDATE SET c = -9, b = -8;
MERGE INTO w USING (VALUES (77)) s(x) ON w.a = s.x WHEN NOT MATCHED THEN INSERT VALUES (NULL, -1, -2);
MERGE INTO w USING (VALUES (77)) s(x) ON w.a = s.x WHEN NOT MATCHED THEN INSERT (a) VALUES (-77);
-- Copy: an input field's domain fails with its column; NULL input is checked too.
CREATE DOMAIN dnn AS int NOT NULL;
CREATE TABLE cp (a int CHECK (tr('ca', a > 0)), n dnn, b d1 DEFAULT -3);
COPY cp (a, n) FROM STDIN;
-1	\N
\.
COPY cp (a, n) FROM STDIN;
-1	1
\.
COPY cp (n, a) FROM STDIN;
5	-1
\.
SELECT * FROM cp;
-- A generated column's domain.
CREATE TABLE gd (a int, s d1 GENERATED ALWAYS AS (a * 2) STORED, CHECK (tr('gda', a > -100)));
INSERT INTO gd VALUES (-1);
INSERT INTO gd VALUES (-1000);

-- assignments
CREATE SCHEMA assignments;
SET search_path = assignments, public;
-- A PL/pgSQL assignment checks its target's domain as it stores the value.
CREATE DOMAIN dp AS int CHECK (VALUE > 0);
CREATE FUNCTION loc() RETURNS int LANGUAGE plpgsql AS
  $$DECLARE x dp; BEGIN x := 5; x := -7; RETURN x; END$$;
SELECT loc();
CREATE FUNCTION loc_null() RETURNS int LANGUAGE plpgsql AS
  $$DECLARE x dp NOT NULL := 1; y dp; BEGIN y := x - 1; RETURN y; END$$;
SELECT loc_null();
CREATE DOMAIN dt AS int CHECK (tr('dt ' || VALUE, VALUE > 0));
CREATE FUNCTION loc_call() RETURNS int LANGUAGE plpgsql AS
  $$DECLARE x dt; BEGIN x := 5; x := -7; RETURN x; END$$;
SELECT loc_call();
CREATE TABLE w (a int, b dp, c dp);
CREATE FUNCTION fix() RETURNS trigger LANGUAGE plpgsql AS
  $$BEGIN NEW.c := -7; RETURN NEW; END$$;
CREATE TRIGGER fix BEFORE INSERT ON w FOR EACH ROW EXECUTE FUNCTION fix();
INSERT INTO w VALUES (1, -1, 1);
INSERT INTO w VALUES (1, 1, 1);

RESET search_path;
