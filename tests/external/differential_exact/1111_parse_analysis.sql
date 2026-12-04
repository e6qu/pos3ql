-- The extended protocol's Parse analyses the statement: analysis errors and
-- literal notices arrive at Parse, for an EXPLAIN's statement, a CALL's
-- arguments and LIMIT and OFFSET too.
SELECT current_date + $1 \parse s1
SELECT 1 WHERE 'x' \parse s2
EXPLAIN (COSTS OFF) SELECT ''::tsquery \parse s3
CREATE TABLE t (a int, q tsquery);
CREATE PROCEDURE pr(tsquery) LANGUAGE sql AS 'SELECT 1';
CALL pr('') \parse s5
SELECT 1 WHERE 'x' = 1 \parse s7
EXPLAIN SELECT 1 WHERE 'x' \parse s8
CALL pr(1/0) \parse s10
SELECT 'x'::varchar(0) \parse s12
SELECT 1::numeric(1001) \parse s13
SELECT nope FROM t \parse s14
SELECT a + 'x' FROM t \parse s15
INSERT INTO t VALUES ('x') \parse s16
UPDATE t SET a = 'x' \parse s17
SELECT 1 FROM t LIMIT 'x' \parse s19
SELECT 1 FROM t OFFSET 'y' LIMIT 'x' \parse s19b
SELECT q = '' FROM t \parse s20
SELECT 'a'::char(0) \parse s22
SELECT ''::tsquery, ''::tsquery \parse s24
SELECT ''::tsquery, ''::tsquery \parse s25
CREATE PROCEDURE pr2(a int, b tsquery) LANGUAGE sql AS 'SELECT 1';
CALL pr2(b => '', a => 1) \parse s26
CALL pr2(1, 'x & ') \parse s27
