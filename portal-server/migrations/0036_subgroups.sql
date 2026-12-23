-- Subgroups (DESIGN §2.12, v0.42): a project group may sit below another one. Whoever is in
-- the subgroup is in the group above too, on the machines and in the portal, so a private
-- project can keep volumes of its own subgroups that the other subgroups do not reach. One
-- group above at most, so they make a tree; the table is its own so that this may be lifted
-- without moving data.
CREATE TABLE group_parents (
  group_id   INTEGER PRIMARY KEY REFERENCES groups(id) ON DELETE CASCADE,
  -- NO ACTION, checked at the end of the statement: a group with subgroups is not deleted
  -- alone, while deleting a whole team takes them all at once.
  parent_id  INTEGER NOT NULL REFERENCES groups(id)
) STRICT;
CREATE INDEX group_parents_by_parent ON group_parents (parent_id);

-- Every group with each group below it, itself included, at any depth.
CREATE VIEW group_below (group_id, below_id) AS
WITH RECURSIVE down (top, g) AS (
  SELECT id, id FROM groups
  UNION
  SELECT down.top, p.group_id FROM down JOIN group_parents p ON p.parent_id = down.g
)
SELECT top, g FROM down;

-- Who is in each group: its own members and those of every group below it.
CREATE VIEW group_members_all (group_id, user_id) AS
SELECT DISTINCT b.group_id, m.user_id FROM group_below b JOIN group_members m ON m.group_id = b.below_id;

-- Only project groups of one team, and never below itself, however far down.
CREATE TRIGGER group_parents_valid_i BEFORE INSERT ON group_parents BEGIN
  SELECT RAISE(ABORT, 'a subgroup and the group above it must be project groups of the same team')
  WHERE (SELECT team_id FROM groups WHERE id = NEW.group_id)
     IS NOT (SELECT team_id FROM groups WHERE id = NEW.parent_id)
     OR EXISTS (SELECT 1 FROM groups WHERE id IN (NEW.group_id, NEW.parent_id) AND kind = 'user')
     OR EXISTS (SELECT 1 FROM teams WHERE everyone_group_id IN (NEW.group_id, NEW.parent_id));
  SELECT RAISE(ABORT, 'a group cannot go below itself')
  WHERE EXISTS (SELECT 1 FROM group_below WHERE group_id = NEW.group_id AND below_id = NEW.parent_id);
END;
CREATE TRIGGER group_parents_no_update BEFORE UPDATE ON group_parents BEGIN
  SELECT RAISE(ABORT, 'delete the row and insert the new one');
END;

-- Who is in a group changes on the machines with it.
CREATE TRIGGER group_parents_serial_i AFTER INSERT ON group_parents BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE id = (SELECT team_id FROM groups WHERE id = NEW.group_id); END;
CREATE TRIGGER group_parents_serial_d AFTER DELETE ON group_parents BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE id = (SELECT team_id FROM groups WHERE id = OLD.group_id); END;
