-- A view written through INSTEAD OF triggers describes and returns its
-- RETURNING list with the pre- and post-change images, subqueries
-- included; a rule's RETURNING `relation.*` deparses to its columns.
CREATE SCHEMA view_returning;
SET search_path = view_returning;
CREATE TABLE ob (id int, v text);
INSERT INTO ob VALUES (1, 'one'), (2, 'two');
CREATE VIEW obv AS SELECT * FROM ob;
CREATE FUNCTION obt() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF TG_OP = 'UPDATE' THEN UPDATE ob SET v = NEW.v WHERE id = OLD.id; RETURN NEW;
  ELSIF TG_OP = 'DELETE' THEN DELETE FROM ob WHERE id = OLD.id; RETURN OLD;
  ELSE INSERT INTO ob VALUES (NEW.id, NEW.v); RETURN NEW;
  END IF;
END $$;
CREATE TRIGGER obvt INSTEAD OF INSERT OR UPDATE OR DELETE ON obv FOR EACH ROW EXECUTE FUNCTION obt();
UPDATE ob SET v = 'uno' WHERE id = 1 RETURNING (SELECT old.v), (SELECT new.v);
UPDATE obv SET v = 'eins' WHERE id = 1 RETURNING (SELECT old.v), (SELECT new.v);
UPDATE obv SET v = 'un' WHERE id = 1 RETURNING old.v, new.v, (SELECT old.v || new.v);
INSERT INTO obv VALUES (3, 'three') RETURNING (SELECT old.v), (SELECT new.v);
DELETE FROM obv WHERE id = 3 RETURNING (SELECT old.v), (SELECT new.v);
UPDATE obv SET v = 'x' WHERE id = 2 RETURNING WITH (OLD AS o, NEW AS n) (SELECT o.v), (SELECT n.v);
UPDATE obv SET v = 'y' WHERE id = 2 RETURNING old.*, new.*;
CREATE TABLE ob2 (id int, v text);
INSERT INTO ob2 VALUES (1, 'one');
CREATE VIEW obr AS SELECT * FROM ob2;
CREATE RULE obr_upd AS ON UPDATE TO obr DO INSTEAD UPDATE ob2 SET v = NEW.v WHERE id = OLD.id RETURNING ob2.*;
UPDATE obr SET v = 'dos' WHERE id = 1 RETURNING old.v, new.v;
SELECT pg_get_ruledef(oid) FROM pg_rewrite WHERE rulename = 'obr_upd';
SELECT pg_get_ruledef(oid, true) FROM pg_rewrite WHERE rulename = 'obr_upd';
RESET search_path;
DROP SCHEMA view_returning CASCADE;
