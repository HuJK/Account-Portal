-- Cross-table invariants (DESIGN §2.4, §7.3). The service layer is the first line of
-- defence; these triggers are the backstop that no bug or hand-typed SQL can get past.
--
-- Left to the app layer on purpose (they would fight the team-delete CASCADE):
--   * deleting a normal group that is some user's primary gid (invariant 7)
--   * shrinking a range that still contains live uids / gids (§2.3)

-- (a) uid inside the team's uid ranges; primary gid is the own uid or a normal group.
CREATE TRIGGER users_check_insert
BEFORE INSERT ON users BEGIN
  SELECT RAISE(ABORT, 'uid out of managed_uid_range')
  WHERE NOT EXISTS (SELECT 1 FROM team_ranges
                    WHERE team_id = NEW.team_id AND kind = 'uid'
                      AND NEW.uid BETWEEN lo AND hi);
  SELECT RAISE(ABORT, 'invalid primary gid')
  WHERE NEW.gid <> NEW.uid
    AND NOT EXISTS (SELECT 1 FROM groups
                    WHERE team_id = NEW.team_id AND gid = NEW.gid AND kind = 'normal');
END;

CREATE TRIGGER users_check_update
BEFORE UPDATE OF uid, gid ON users BEGIN
  SELECT RAISE(ABORT, 'uid out of managed_uid_range')
  WHERE NOT EXISTS (SELECT 1 FROM team_ranges
                    WHERE team_id = NEW.team_id AND kind = 'uid'
                      AND NEW.uid BETWEEN lo AND hi);
  -- A private-group user whose uid changes still carries gid = old uid at this point;
  -- users_sync_user_group moves it right after, so let that case through.
  SELECT RAISE(ABORT, 'invalid primary gid')
  WHERE NEW.gid <> NEW.uid
    AND NOT (NEW.gid = OLD.uid AND OLD.gid = OLD.uid)
    AND NOT EXISTS (SELECT 1 FROM groups
                    WHERE team_id = NEW.team_id AND gid = NEW.gid AND kind = 'normal');
END;

-- normal group gid inside the team's gid ranges (user groups take their gid from the uid).
CREATE TRIGGER groups_gid_check_insert
BEFORE INSERT ON groups WHEN NEW.kind = 'normal' BEGIN
  SELECT RAISE(ABORT, 'gid out of managed_gid_range')
  WHERE NOT EXISTS (SELECT 1 FROM team_ranges
                    WHERE team_id = NEW.team_id AND kind = 'gid'
                      AND NEW.gid BETWEEN lo AND hi);
END;

CREATE TRIGGER groups_gid_check_update
BEFORE UPDATE OF gid ON groups WHEN NEW.kind = 'normal' BEGIN
  SELECT RAISE(ABORT, 'gid out of managed_gid_range')
  WHERE NOT EXISTS (SELECT 1 FROM team_ranges
                    WHERE team_id = NEW.team_id AND kind = 'gid'
                      AND NEW.gid BETWEEN lo AND hi);
END;

-- (b) creating a user creates its user group.
CREATE TRIGGER users_create_user_group
AFTER INSERT ON users BEGIN
  INSERT INTO groups (team_id, name, gid, kind, user_id, owner_user_id)
  VALUES (NEW.team_id, NEW.username, NEW.uid, 'user', NEW.id, NEW.id);
END;

-- (c) username / uid change → the user group follows; a gid equal to the old uid follows too.
CREATE TRIGGER users_sync_user_group
AFTER UPDATE OF username, uid ON users BEGIN
  UPDATE groups SET name = NEW.username, gid = NEW.uid WHERE user_id = NEW.id;
  UPDATE users  SET gid = NEW.uid
   WHERE id = NEW.id AND gid = OLD.uid AND NEW.uid <> OLD.uid;
END;

-- (d) a user group lives and dies with its user. The CASCADE from deleting the user is
--     let through because the parent row is already gone when it runs. So is the CASCADE
--     from deleting the team: it may reach the groups before it reaches the users, and
--     the team row is gone by then.
CREATE TRIGGER user_group_no_delete
BEFORE DELETE ON groups
WHEN OLD.kind = 'user'
 AND EXISTS (SELECT 1 FROM users WHERE id = OLD.user_id)
 AND EXISTS (SELECT 1 FROM teams WHERE id = OLD.team_id) BEGIN
  SELECT RAISE(ABORT, 'user group lifecycle is bound to its user');
END;

--     Immutable while its user exists, except for the gid following the user's uid
--     (trigger c). Once the user row is gone, the owner SET NULL that precedes the
--     CASCADE delete has to pass.
CREATE TRIGGER user_group_immutable
BEFORE UPDATE OF gid, kind, user_id, owner_user_id ON groups
WHEN OLD.kind = 'user'
 AND EXISTS (SELECT 1 FROM users WHERE id = OLD.user_id)
 AND (NEW.kind <> 'user'
      OR NEW.user_id IS NOT OLD.user_id
      OR NEW.owner_user_id IS NOT OLD.owner_user_id
      OR NEW.gid <> (SELECT uid FROM users WHERE id = OLD.user_id)) BEGIN
  SELECT RAISE(ABORT, 'user group is immutable');
END;

-- (e) ranges of one team never overlap, regardless of kind.
CREATE TRIGGER ranges_no_overlap_insert
BEFORE INSERT ON team_ranges BEGIN
  SELECT RAISE(ABORT, 'ranges overlap')
  WHERE EXISTS (SELECT 1 FROM team_ranges
                WHERE team_id = NEW.team_id
                  AND NOT (hi < NEW.lo OR lo > NEW.hi));
END;

CREATE TRIGGER ranges_no_overlap_update
BEFORE UPDATE OF team_id, lo, hi ON team_ranges BEGIN
  SELECT RAISE(ABORT, 'ranges overlap')
  WHERE EXISTS (SELECT 1 FROM team_ranges
                WHERE team_id = NEW.team_id AND id <> NEW.id
                  AND NOT (hi < NEW.lo OR lo > NEW.hi));
END;

-- (f) members / admins / owner belong to the group's team.
CREATE TRIGGER members_same_team
BEFORE INSERT ON group_members BEGIN
  SELECT RAISE(ABORT, 'member must be in the same team')
  WHERE (SELECT team_id FROM groups WHERE id = NEW.group_id)
     <> (SELECT team_id FROM users  WHERE id = NEW.user_id);
END;

CREATE TRIGGER admins_same_team
BEFORE INSERT ON group_admins BEGIN
  SELECT RAISE(ABORT, 'admin must be in the same team')
  WHERE (SELECT team_id FROM groups WHERE id = NEW.group_id)
     <> (SELECT team_id FROM users  WHERE id = NEW.user_id);
END;

CREATE TRIGGER owner_same_team_insert
BEFORE INSERT ON groups WHEN NEW.owner_user_id IS NOT NULL BEGIN
  SELECT RAISE(ABORT, 'owner must be in the same team')
  WHERE (SELECT team_id FROM users WHERE id = NEW.owner_user_id) <> NEW.team_id;
END;

CREATE TRIGGER owner_same_team_update
BEFORE UPDATE OF owner_user_id ON groups WHEN NEW.owner_user_id IS NOT NULL BEGIN
  SELECT RAISE(ABORT, 'owner must be in the same team')
  WHERE (SELECT team_id FROM users WHERE id = NEW.owner_user_id) <> NEW.team_id;
END;

-- (g) resource scope chain: group ⇒ its team, team ⇒ its org.
CREATE TRIGGER resources_scope_chain_insert
BEFORE INSERT ON resources BEGIN
  SELECT RAISE(ABORT, 'group not in resource team')
  WHERE NEW.group_id IS NOT NULL
    AND (SELECT team_id FROM groups WHERE id = NEW.group_id) IS NOT NEW.team_id;
  SELECT RAISE(ABORT, 'team not in resource org')
  WHERE NEW.team_id IS NOT NULL
    AND (SELECT org_id FROM teams WHERE id = NEW.team_id) IS NOT NEW.org_id;
END;

-- Deleting a team sets team_id to NULL before the group rows go and take group_id with
-- them. That moment is let through: the group's team no longer exists.
CREATE TRIGGER resources_scope_chain_update
BEFORE UPDATE OF org_id, team_id, group_id ON resources BEGIN
  SELECT RAISE(ABORT, 'group not in resource team')
  WHERE NEW.group_id IS NOT NULL
    AND (SELECT team_id FROM groups WHERE id = NEW.group_id) IS NOT NEW.team_id
    AND EXISTS (SELECT 1 FROM teams
                WHERE id = (SELECT team_id FROM groups WHERE id = NEW.group_id));
  SELECT RAISE(ABORT, 'team not in resource org')
  WHERE NEW.team_id IS NOT NULL
    AND (SELECT org_id FROM teams WHERE id = NEW.team_id) IS NOT NEW.org_id;
END;

-- (h) serial bump: any change that alters a snapshot increments teams.serial (the ETag).
CREATE TRIGGER users_serial_i AFTER INSERT ON users BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = NEW.team_id; END;
CREATE TRIGGER users_serial_u AFTER UPDATE ON users BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = NEW.team_id; END;
CREATE TRIGGER users_serial_d AFTER DELETE ON users BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = OLD.team_id; END;

CREATE TRIGGER groups_serial_i AFTER INSERT ON groups BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = NEW.team_id; END;
CREATE TRIGGER groups_serial_u AFTER UPDATE ON groups BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = NEW.team_id; END;
CREATE TRIGGER groups_serial_d AFTER DELETE ON groups BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = OLD.team_id; END;

CREATE TRIGGER group_members_serial_i AFTER INSERT ON group_members BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE id = (SELECT team_id FROM groups WHERE id = NEW.group_id); END;
CREATE TRIGGER group_members_serial_d AFTER DELETE ON group_members BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE id = (SELECT team_id FROM groups WHERE id = OLD.group_id); END;

CREATE TRIGGER ssh_keys_serial_i AFTER INSERT ON ssh_keys BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE id = (SELECT team_id FROM users WHERE id = NEW.user_id); END;
CREATE TRIGGER ssh_keys_serial_u AFTER UPDATE ON ssh_keys BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE id = (SELECT team_id FROM users WHERE id = NEW.user_id); END;
CREATE TRIGGER ssh_keys_serial_d AFTER DELETE ON ssh_keys BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE id = (SELECT team_id FROM users WHERE id = OLD.user_id); END;

CREATE TRIGGER user_host_groups_serial_i AFTER INSERT ON user_host_groups BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE id = (SELECT team_id FROM users WHERE id = NEW.user_id); END;
CREATE TRIGGER user_host_groups_serial_d AFTER DELETE ON user_host_groups BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE id = (SELECT team_id FROM users WHERE id = OLD.user_id); END;

CREATE TRIGGER team_ranges_serial_i AFTER INSERT ON team_ranges BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = NEW.team_id; END;
CREATE TRIGGER team_ranges_serial_u AFTER UPDATE ON team_ranges BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = NEW.team_id; END;
CREATE TRIGGER team_ranges_serial_d AFTER DELETE ON team_ranges BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = OLD.team_id; END;
