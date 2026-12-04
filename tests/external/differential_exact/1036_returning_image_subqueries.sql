-- RETURNING subqueries read the old and new row images (`old`, `new` and
-- their WITH aliases) through a rule-rewritten view write, an UPDATE ... FROM
-- and a DELETE ... USING; an aggregate over an image is the outer query's.
CREATE SCHEMA returning_rule;
SET search_path = returning_rule;
CREATE TABLE ob2(id int, v text);
INSERT INTO ob2 VALUES (1,'one');
CREATE VIEW obr AS SELECT * FROM ob2;
CREATE RULE obr_upd AS ON UPDATE TO obr DO INSTEAD UPDATE ob2 SET v=NEW.v WHERE id=OLD.id RETURNING ob2.*;
PREPARE p1 AS UPDATE obr SET v='x' WHERE id=1 RETURNING (SELECT old.v);
UPDATE obr SET v='y' WHERE id=1 RETURNING (SELECT new.v);
UPDATE obr SET v='z' WHERE id=1 RETURNING (SELECT old.v), (SELECT new.v);
UPDATE obr SET v='w' WHERE id=1 RETURNING (SELECT max(old.v) FROM ob2 x);
UPDATE obr SET v='q' WHERE id=1 RETURNING old.v = (SELECT new.v);
UPDATE obr SET v='q' WHERE id=1 RETURNING (SELECT old);
DROP VIEW obr CASCADE;
DROP TABLE ob2;
CREATE TABLE ob3(id int, v text);
INSERT INTO ob3 VALUES (1,'one'), (5, 'five');
UPDATE ob3 SET v='x' FROM (SELECT 1 AS k) s WHERE id = s.k RETURNING (SELECT new.v), (SELECT old.v), (SELECT s.k);
UPDATE ob3 SET v='y' FROM (SELECT 1 AS k) s WHERE id = s.k RETURNING WITH (OLD AS o) (SELECT o.v || new.v);
DELETE FROM ob3 USING (SELECT 5 AS k) s WHERE id = s.k RETURNING (SELECT old.v), (SELECT new.v);
RESET search_path;
DROP SCHEMA returning_rule CASCADE;
CREATE SCHEMA returning_aggregate;
SET search_path = returning_aggregate;
CREATE TABLE ob(id int, v text);
INSERT INTO ob VALUES (1,'one');
UPDATE ob SET v='w' WHERE id=1 RETURNING (SELECT max(old.v) FROM ob x);
UPDATE ob SET v='w' WHERE id=1 RETURNING (SELECT max(v) FROM ob x);
UPDATE ob SET v='w' WHERE id=1 RETURNING (SELECT max(ob.v) FROM ob x);
UPDATE ob SET v='w' FROM (SELECT 1 AS k) s WHERE id=s.k RETURNING (SELECT max(s.k) FROM ob x);
DELETE FROM ob WHERE id = 7 RETURNING (SELECT count(new.v));
INSERT INTO ob VALUES (2, 'two') RETURNING (SELECT sum(id) FROM ob x);
INSERT INTO ob VALUES (3, 'three') RETURNING (SELECT sum(ob.id));
RESET search_path;
DROP SCHEMA returning_aggregate CASCADE;
