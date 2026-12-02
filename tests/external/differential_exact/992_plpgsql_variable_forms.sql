-- PL/pgSQL variables keep the right values: lengths survive when a variable
-- is assigned from an expression, a query, a record field, a FOR loop (static
-- or EXECUTE), a function parameter, a cursor FETCH, CALL and EXECUTE ... USING,
-- for short and for large (multi-kilobyte) text values.
CREATE TABLE pt (id int, s text, big text);
INSERT INTO pt VALUES (1, 'short', repeat('a', 3000)), (2, 'x', repeat(md5('q'), 300));
CREATE FUNCTION forms(k int, e text) RETURNS int LANGUAGE plpgsql AS $$
DECLARE
  a text; c text; d text; f text; g text; i text; r record; j text; v text;
  w text; y text; z text; dflt text := 'lit'; q text; copied text := dflt;
BEGIN
  SELECT 'lit'::text INTO a;
  c := upper('abc');
  d := (SELECT upper(s) FROM pt WHERE id = k);
  f := c;
  SELECT s || '' INTO g FROM pt WHERE id = k;
  i := 'lit' || (SELECT 'x');
  SELECT s, big INTO r FROM pt WHERE id = k;
  j := r.s;
  SELECT s INTO v FROM pt WHERE id = k;
  SELECT big INTO w FROM pt WHERE id = k;
  y := 'lit';
  z := v || '';
  q := (SELECT s FROM pt WHERE id = k);
  RETURN CASE e
    WHEN 'a' THEN length(a) WHEN 'c' THEN length(c)
    WHEN 'd' THEN length(d) WHEN 'f' THEN length(f)
    WHEN 'g' THEN length(g) WHEN 'i' THEN length(i)
    WHEN 'r.s' THEN length(r.s) WHEN 'r.big' THEN length(r.big)
    WHEN 'j' THEN length(j) WHEN 'v' THEN length(v)
    WHEN 'w' THEN length(w) WHEN 'y' THEN length(y)
    WHEN 'z' THEN length(z) WHEN 'dflt' THEN length(dflt)
    WHEN 'q' THEN length(q) WHEN 'copied' THEN length(copied)
  END;
END $$;
SELECT id, e, forms(id, e)
FROM pt, unnest(ARRAY['a', 'c', 'd', 'f', 'g', 'i', 'r.s', 'r.big', 'j', 'v',
                      'w', 'y', 'z', 'dflt', 'q', 'copied']) WITH ORDINALITY u(e, n)
ORDER BY id, n;
-- A FOR loop's variable holds each row, through a static or an EXECUTE
-- query, a scalar, a record or a list of targets.
CREATE FUNCTION for_forms(e text) RETURNS SETOF int LANGUAGE plpgsql AS $$
DECLARE v text; r record; a text; b text;
BEGIN
  IF e = 'scalar' THEN
    FOR v IN SELECT big FROM pt ORDER BY id LOOP RETURN NEXT length(v); END LOOP;
  ELSIF e = 'short' THEN
    FOR v IN SELECT s FROM pt ORDER BY id LOOP RETURN NEXT length(v); END LOOP;
  ELSIF e = 'record' THEN
    FOR r IN SELECT s, big FROM pt ORDER BY id LOOP
      RETURN NEXT length(r.big); RETURN NEXT length(r.s);
    END LOOP;
  ELSIF e = 'targets' THEN
    FOR a, b IN SELECT s, big FROM pt ORDER BY id LOOP
      RETURN NEXT length(a); RETURN NEXT length(b);
    END LOOP;
  ELSIF e = 'execute' THEN
    FOR v IN EXECUTE 'SELECT big FROM pt ORDER BY id' LOOP
      RETURN NEXT length(v);
    END LOOP;
  ELSIF e = 'execute record' THEN
    FOR r IN EXECUTE 'SELECT big FROM pt ORDER BY id' LOOP
      RETURN NEXT length(r.big);
    END LOOP;
  END IF;
END $$;
SELECT e, for_forms(e)
FROM unnest(ARRAY['scalar', 'short', 'record', 'targets', 'execute',
                  'execute record']) e;
-- A parameter holds the value its caller's argument gives, also through a
-- binary-coercible conversion (varchar to text) or a cast function.
CREATE TABLE pv (id int, s text, big text, vc varchar(4000), c char(3));
INSERT INTO pv VALUES (1, 'short', repeat('a', 3000), repeat('b', 3000), 'ab');
CREATE FUNCTION psize(p text) RETURNS int LANGUAGE plpgsql AS $$
BEGIN RETURN length(p); END $$;
CREATE FUNCTION vsize(p varchar) RETURNS int LANGUAGE plpgsql AS $$
BEGIN RETURN length(p); END $$;
SELECT psize(s) AS s, psize(big) AS big, psize(s || '') AS formed,
       psize(big || '') AS formed_big, psize('lit') AS literal, psize(vc) AS vc,
       vsize(vc) AS vc_varchar, psize(c) AS bpchar, psize(id::text) AS cast
FROM pv;
CREATE FUNCTION pass_on(k int) RETURNS text LANGUAGE plpgsql AS $$
DECLARE v text; w text; x text;
BEGIN
  SELECT s, big INTO v, w FROM pv WHERE id = k;
  x := upper('abc');
  RETURN psize(v) || ' ' || psize(w) || ' ' || psize(x) || ' ' || psize(v || '');
END $$;
SELECT pass_on(1);
CREATE PROCEDURE psize_proc(p text) LANGUAGE plpgsql AS $$
BEGIN RAISE NOTICE 'parameter %', length(p); END $$;
CALL psize_proc('abc');
DO $$
DECLARE b text;
BEGIN
  SELECT big INTO b FROM pv WHERE id = 1;
  CALL psize_proc(b);
  CALL psize_proc(b || '');
  -- EXECUTE passes each USING value on.
  EXECUTE 'CALL psize_proc($1)' USING b;
  EXECUTE 'CALL psize_proc($1)' USING b || '';
  EXECUTE 'CALL psize_proc($1)' USING 'lit'::text;
END $$;
-- A value a query forms is held, and a FETCH reads a cursor's row.
CREATE FUNCTION formed_rows() RETURNS SETOF int LANGUAGE plpgsql AS $$
DECLARE
  c CURSOR FOR SELECT s, big, big || '' AS f, s || '' AS sf FROM pv;
  a text; b text; f text; sf text; r record; v text; w text;
BEGIN
  OPEN c;
  FETCH c INTO a, b, f, sf;
  RETURN NEXT length(a); RETURN NEXT length(b);
  RETURN NEXT length(f); RETURN NEXT length(sf);
  CLOSE c;
  OPEN c; FETCH c INTO r; CLOSE c;
  RETURN NEXT length(r.big); RETURN NEXT length(r.f);
  FOR v IN SELECT big || '' FROM pv LOOP RETURN NEXT length(v); END LOOP;
  SELECT big || '' INTO w FROM pv; RETURN NEXT length(w);
  SELECT repeat('z', 200) INTO w; RETURN NEXT length(w);
  FOR r IN SELECT big || '' AS b FROM pv LOOP RETURN NEXT length(r.b); END LOOP;
  EXECUTE 'SELECT big FROM pv' INTO r; RETURN NEXT length(r.big);
  EXECUTE 'SELECT big || '''' FROM pv' INTO w; RETURN NEXT length(w);
END $$;
SELECT formed_rows();
