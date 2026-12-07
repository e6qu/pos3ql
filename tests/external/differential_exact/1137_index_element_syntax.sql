-- An index key is a column, a function call or a parenthesized expression,
-- as PostgreSQL's index_elem reads it: any other expression is a syntax
-- error at the token after the column or call.
CREATE TABLE ie (a int, b text);
CREATE INDEX ie_sum ON ie (abs(a) + 0);
CREATE INDEX ie_plus ON ie (a + 0);
CREATE INDEX ie_cast ON ie (abs(a)::text);
CREATE INDEX ie_column_cast ON ie (a::text);
CREATE INDEX ie_literal ON ie (1);
CREATE INDEX ie_negated ON ie (-a);
CREATE INDEX ie_case ON ie (CASE WHEN a > 0 THEN 1 END);
CREATE INDEX ie_qualified ON ie (ie.a);
CREATE INDEX ie_parenthesized_plus ON ie ((a) + 0);
CREATE INDEX ie_ok ON ie (a, abs(a), (a + 0), CAST(a AS text), lower(b) DESC,
  (b || 'x') COLLATE "C", coalesce(a, 0));
SELECT pg_get_indexdef('ie_ok'::regclass);
