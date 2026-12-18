-- team-everyone is a special group like a user group (DESIGN §2.4, v0.32). The team gets it
-- when it is made and keeps it: it cannot be deleted, its owner is root (nobody of the team),
-- and everybody of the team is in it (0028). Who is in a special group is nobody's to manage:
-- a user group has no members and no admins besides its user, team-everyone no admins.
-- Volumes, GPUs and quota take them as any group. Teams from before name theirs by hand.

-- Named once and never changed.
CREATE TRIGGER teams_everyone_fixed BEFORE UPDATE OF everyone_group_id ON teams
WHEN OLD.everyone_group_id IS NOT NULL AND NEW.everyone_group_id IS NOT OLD.everyone_group_id BEGIN
  SELECT RAISE(ABORT, 'team-everyone is fixed');
END;

-- A group of the team without an owner or admins.
DROP TRIGGER teams_everyone_group;
CREATE TRIGGER teams_everyone_group BEFORE UPDATE OF everyone_group_id ON teams
WHEN NEW.everyone_group_id IS NOT NULL
 AND (NOT EXISTS (SELECT 1 FROM groups WHERE id = NEW.everyone_group_id AND team_id = NEW.id
                   AND kind = 'normal' AND owner_user_id IS NULL)
      OR EXISTS (SELECT 1 FROM group_admins WHERE group_id = NEW.everyone_group_id)) BEGIN
  SELECT RAISE(ABORT, 'team-everyone is a group of the team without an owner or admins');
END;

-- It lives as long as its team. The CASCADE from deleting the team is let through: the team
-- row is gone when it runs (as for user groups in 0002).
CREATE TRIGGER everyone_group_no_delete BEFORE DELETE ON groups
WHEN EXISTS (SELECT 1 FROM teams WHERE everyone_group_id = OLD.id) BEGIN
  SELECT RAISE(ABORT, 'team-everyone lives as long as its team');
END;

-- Its name stays and nobody becomes its owner. The gid may move, as any group's.
CREATE TRIGGER everyone_group_immutable BEFORE UPDATE OF name, kind, owner_user_id ON groups
WHEN EXISTS (SELECT 1 FROM teams WHERE everyone_group_id = OLD.id)
 AND (NEW.name IS NOT OLD.name OR NEW.kind IS NOT OLD.kind OR NEW.owner_user_id IS NOT NULL) BEGIN
  SELECT RAISE(ABORT, 'team-everyone is immutable');
END;

-- Nobody is made admin of a special group.
CREATE TRIGGER special_groups_no_admins BEFORE INSERT ON group_admins
WHEN EXISTS (SELECT 1 FROM groups WHERE id = NEW.group_id AND kind = 'user')
  OR EXISTS (SELECT 1 FROM teams WHERE everyone_group_id = NEW.group_id) BEGIN
  SELECT RAISE(ABORT, 'a user group or team-everyone has no admins');
END;

-- Nobody is added to a user group: its user is in it by being its user.
CREATE TRIGGER user_group_no_members BEFORE INSERT ON group_members
WHEN EXISTS (SELECT 1 FROM groups WHERE id = NEW.group_id AND kind = 'user') BEGIN
  SELECT RAISE(ABORT, 'nobody is added to a user group');
END;
