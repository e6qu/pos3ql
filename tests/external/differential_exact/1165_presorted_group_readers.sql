CREATE TABLE ordered_group_rows(k int, id int, divisor int);
INSERT INTO ordered_group_rows VALUES
    (2, 8, 2), (1, 5, 5), (4, 9, 0), (1, 2, 2),
    (3, 10, 1), (2, 3, 4), (4, 1, 1);
CREATE INDEX ordered_group_rows_keys ON ordered_group_rows(k, id);
CREATE TABLE ordered_group_keys(k int PRIMARY KEY);
INSERT INTO ordered_group_keys VALUES (1), (2), (3), (4);
ANALYZE ordered_group_rows, ordered_group_keys;
CHECKPOINT;
SET enable_hashagg = off;
SET enable_seqscan = off;

-- A GroupAggregate on an index scan can return its first group before a
-- later group's aggregate arguments raise an error.
BEGIN;
DECLARE first_group SCROLL CURSOR FOR
SELECT k, sum(100 / divisor) FROM ordered_group_rows
GROUP BY k ORDER BY k LIMIT 1;
FETCH NEXT FROM first_group;
FETCH FIRST FROM first_group;
CLOSE first_group;
COMMIT;

WITH groups AS MATERIALIZED (
    SELECT k, sum(100 / divisor) AS total FROM ordered_group_rows
    GROUP BY k ORDER BY k
)
SELECT k, total FROM groups LIMIT 1;

-- Retained variable states see the input order within each group. HAVING,
-- OFFSET, and backward fetches use the surviving groups.
BEGIN;
DECLARE grouped SCROLL CURSOR FOR
SELECT k, array_agg(id) FROM ordered_group_rows
WHERE k >= 1 GROUP BY k HAVING count(*) > 1 ORDER BY k OFFSET 1;
FETCH NEXT FROM grouped;
FETCH ALL FROM grouped;
FETCH PRIOR FROM grouped;
FETCH FIRST FROM grouped;
CLOSE grouped;
COMMIT;

-- A merge join already orders the joined rows for the grouping. The
-- cursor stops before the last group's transition.
SET enable_hashjoin = off;
SET enable_nestloop = off;
BEGIN;
DECLARE joined_groups SCROLL CURSOR FOR
SELECT r.k, sum(100 / r.divisor)
FROM ordered_group_rows r JOIN ordered_group_keys p ON p.k = r.k
GROUP BY r.k ORDER BY r.k LIMIT 2;
FETCH NEXT FROM joined_groups;
FETCH NEXT FROM joined_groups;
FETCH FIRST FROM joined_groups;
CLOSE joined_groups;
COMMIT;
RESET enable_nestloop;
RESET enable_hashjoin;
RESET enable_seqscan;
RESET enable_hashagg;
