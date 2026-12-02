-- Function results keep their values: a PL/pgSQL function's RETURN value, a
-- SQL function's inlined or executed body, an IMMUTABLE call of constants,
-- and values passed on to parameters, variables, FROM items, stored rows,
-- user-defined casts, operators, aggregates, domains and procedure output
-- parameters, for short and for large (multi-kilobyte) text values.
CREATE TABLE pv (id int, s text, big text, vc varchar(4000));
INSERT INTO pv VALUES (1, 'short', repeat('a', 3000), repeat('b', 3000));
CREATE FUNCTION ret_var(k int, e text) RETURNS text LANGUAGE plpgsql AS $$
DECLARE v text;
BEGIN
  IF e = 'big' THEN SELECT big INTO v FROM pv WHERE id = k;
  ELSIF e = 's' THEN SELECT s INTO v FROM pv WHERE id = k;
  ELSIF e = 'formed' THEN v := upper('abc');
  ELSIF e = 'bigformed' THEN SELECT big || '' INTO v FROM pv WHERE id = k;
  END IF;
  RETURN v;
END $$;
SELECT e, length(ret_var(1, e))
FROM unnest(ARRAY['big', 's', 'formed', 'bigformed']) e;
CREATE FUNCTION ret_param(p text) RETURNS text LANGUAGE plpgsql AS $$ BEGIN RETURN p; END $$;
CREATE FUNCTION ret_param_expr(p text) RETURNS text LANGUAGE plpgsql AS $$
BEGIN RETURN p || ''; END $$;
CREATE FUNCTION ret_query(k int) RETURNS text LANGUAGE plpgsql AS $$
BEGIN RETURN (SELECT s FROM pv WHERE id = k); END $$;
CREATE FUNCTION ret_imm(p text) RETURNS text IMMUTABLE LANGUAGE plpgsql AS $$
BEGIN RETURN p; END $$;
SELECT length(ret_param(s)) AS s, length(ret_param(big)) AS big,
       length(ret_param(s || '')) AS formed,
       length(ret_param_expr(s)) AS expr, length(ret_param(vc)) AS vc,
       length(ret_query(1)) AS query, length(ret_imm(s)) AS imm,
       length(ret_imm('abc')) AS folded,
       length(ret_param(ret_param(big))) AS nested
FROM pv;
CREATE FUNCTION sql_col(k int) RETURNS text LANGUAGE sql AS $$ SELECT big FROM pv WHERE id = k $$;
CREATE FUNCTION sql_s(k int) RETURNS text LANGUAGE sql AS $$ SELECT s FROM pv WHERE id = k $$;
CREATE FUNCTION sql_formed(k int) RETURNS text LANGUAGE sql AS $$
SELECT s || '' FROM pv WHERE id = k $$;
CREATE FUNCTION sql_id(p text) RETURNS text LANGUAGE sql AS $$ SELECT p $$;
CREATE FUNCTION sql_id_strict(p text) RETURNS text LANGUAGE sql STRICT AS $$ SELECT p $$;
CREATE FUNCTION sql_atomic(p text) RETURNS text LANGUAGE sql BEGIN ATOMIC SELECT p; END;
CREATE FUNCTION sql_upper(p text) RETURNS text LANGUAGE sql AS $$ SELECT upper(p) $$;
SELECT length(sql_col(1)) AS col, length(sql_s(1)) AS s,
       length(sql_formed(1)) AS formed, length(sql_id(s)) AS id_s,
       length(sql_id(big)) AS id_big, length(sql_id_strict(big)) AS strict,
       length(sql_atomic(s)) AS atomic, length(sql_upper(s)) AS upper
FROM pv;
-- A parameter, a variable, a FROM item or a stored row given a function's
-- result keeps that value.
CREATE FUNCTION psize(p text) RETURNS int LANGUAGE plpgsql AS $$
BEGIN RETURN length(p); END $$;
SELECT psize(ret_param(s)) AS s, psize(ret_param(big)) AS big, psize(sql_col(1)) AS col,
       psize(ret_var(1, 's')) AS var
FROM pv;
DO $$
DECLARE v text;
BEGIN
  v := ret_var(1, 'big');
  RAISE NOTICE 'big %', length(v);
  v := ret_var(1, 's');
  RAISE NOTICE 's %', length(v);
  v := ret_param(upper('abc'));
  RAISE NOTICE 'formed %', length(v);
END $$;
SELECT length(r) AS big FROM pv, ret_param(pv.big) r;
SELECT length(r) AS s FROM ret_var(1, 's') r;
CREATE TABLE dst (t text);
INSERT INTO dst SELECT ret_param(big) FROM pv;
INSERT INTO dst SELECT ret_var(1, 'big');
INSERT INTO dst SELECT sql_col(1);
INSERT INTO dst SELECT ret_param(s) FROM pv;
SELECT length(t) FROM dst ORDER BY 1;
-- A user-defined cast, operator or aggregate support function, and a
-- domain's conversion, pass their argument on; a procedure's output
-- parameters come back as a row.
CREATE FUNCTION psize2(a text, b text) RETURNS int LANGUAGE plpgsql AS $$
BEGIN RETURN length(a) * 10000 + length(b); END $$;
CREATE CAST (text AS int4) WITH FUNCTION psize(text);
SELECT s::int4 AS s, big::int4 AS big, (s || '')::int4 AS formed FROM pv;
CREATE OPERATOR @@ (RIGHTARG = text, FUNCTION = psize);
CREATE OPERATOR @@@ (LEFTARG = text, RIGHTARG = text, FUNCTION = psize2);
SELECT @@ s AS s, @@ big AS big, @@ (s || '') AS formed, s @@@ big AS both FROM pv;
-- `@@@` is an operator of its own, built in for `tsvector` and `tsquery`.
SELECT to_tsvector('simple', 'a b') @@@ to_tsquery('simple', 'a') AS vq,
       to_tsquery('simple', 'c') @@@ to_tsvector('simple', 'a b') AS qv;
CREATE VIEW match_view AS
SELECT to_tsvector('simple', 'a b') @@@ to_tsquery('simple', 'a') AS m, s @@@ big AS u FROM pv;
SELECT pg_get_viewdef('match_view');
DROP VIEW match_view;
CREATE FUNCTION sizestep(acc int, v text) RETURNS int LANGUAGE plpgsql AS $$
BEGIN RETURN coalesce(acc, 0) * 100000 + length(v); END $$;
CREATE AGGREGATE sizeagg(text) (SFUNC = sizestep, STYPE = int);
SELECT sizeagg(s) AS s, sizeagg(big) AS big, sizeagg(s || '') AS formed FROM pv;
CREATE DOMAIN dt AS text;
CREATE FUNCTION dsize(p dt) RETURNS int LANGUAGE plpgsql AS $$
BEGIN RETURN length(p); END $$;
SELECT psize(s::dt) AS s, psize(big::dt) AS big, dsize(s::dt) AS ds, dsize(big::dt) AS dbig,
       dsize(s) AS implicit
FROM pv;
CREATE PROCEDURE outp(k int, INOUT a text, OUT b text) LANGUAGE plpgsql AS $$
BEGIN SELECT s, big INTO a, b FROM pv WHERE id = k; END $$;
CREATE PROCEDURE outq(k int, INOUT a text, OUT b text) LANGUAGE plpgsql AS $$
BEGIN a := upper('abc'); b := (SELECT big || '' FROM pv WHERE id = k); END $$;
DO $$
DECLARE a text; b text; r record;
BEGIN
  CALL outp(1, a, b);
  RAISE NOTICE 'outp % %', length(a), length(b);
  CALL outq(1, a, b);
  RAISE NOTICE 'outq % %', length(a), length(b);
  EXECUTE 'CALL outp(1, NULL, NULL)' INTO r;
  RAISE NOTICE 'execute % %', length(r.a), length(r.b);
END $$;
DROP TABLE pv, dst;
