CREATE TABLE outer_values (n int);
INSERT INTO outer_values VALUES (1), (2);

CREATE FUNCTION note_value(n int) RETURNS int LANGUAGE plpgsql AS $$
BEGIN
  RAISE NOTICE 'scan %', n;
  RETURN n;
END
$$;

CREATE FUNCTION gate(actual int DEFAULT 0, expected int DEFAULT 1)
RETURNS boolean LANGUAGE plpgsql STABLE AS $$
BEGIN
  RAISE NOTICE 'gate %', actual;
  RETURN actual = expected;
END
$$;

-- Omitted stable defaults allow a one-time filter, including for a named
-- call and a call that takes a value from the enclosing query.
SELECT count(*) FROM generate_series(1, note_value(3)) WHERE gate();
SELECT count(*) FROM generate_series(1, note_value(3)) WHERE gate(expected => 0);
SELECT n, (SELECT count(*) FROM generate_series(1, note_value(3)) WHERE gate(outer_values.n))
FROM outer_values ORDER BY n;
SELECT n FROM outer_values WHERE gate();
SELECT count(*) FROM outer_values WHERE gate();
SELECT n FROM outer_values WHERE gate() LIMIT 0;
SELECT count(*) FROM generate_series(1, note_value(3)) WHERE gate() LIMIT 0;
SELECT n FROM outer_values WHERE gate(actual => 1) LIMIT note_value(1);
EXPLAIN (COSTS OFF) SELECT n FROM outer_values WHERE gate();
EXPLAIN (COSTS OFF) SELECT n FROM outer_values WHERE gate(expected => 0);

CREATE SEQUENCE gate_calls;
CREATE FUNCTION defaulted(actual bigint DEFAULT nextval('gate_calls'), expected bigint DEFAULT 2)
RETURNS boolean LANGUAGE plpgsql STABLE AS $$
BEGIN
  RETURN actual = expected;
END
$$;

-- Only omitted defaults contribute volatility. Each row uses the sequence
-- when the volatile input is omitted, and the explicit value skips it.
SELECT count(*) FROM generate_series(1, 3) WHERE defaulted();
SELECT currval('gate_calls');
SELECT count(*) FROM generate_series(1, note_value(3)) WHERE defaulted(actual => 0);
SELECT currval('gate_calls');
EXPLAIN (COSTS OFF) SELECT n FROM outer_values WHERE defaulted();

CREATE FUNCTION nested_gate(answer boolean DEFAULT defaulted())
RETURNS boolean LANGUAGE plpgsql STABLE AS $$ BEGIN RETURN answer; END $$;
SELECT setval('gate_calls', 1, false);
SELECT count(*) FROM generate_series(1, 3) WHERE nested_gate();
SELECT currval('gate_calls');

-- The default and the routine that calls it both depend on the sequence.
DROP SEQUENCE gate_calls;
DROP SEQUENCE gate_calls CASCADE;
SELECT to_regprocedure('defaulted(bigint,bigint)'), to_regprocedure('nested_gate(boolean)');
