-- Joining a project group takes the person's yes (DESIGN §2.4, v0.38): its managers invite,
-- the person accepts or declines. Adding somebody without asking takes the permission
-- groups.add_members (team admins have it). Leaving, or being taken out, needs nobody's yes.
CREATE TABLE group_invitations (
  group_id    INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
  user_id     INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  invited_by  INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  created_at  INTEGER NOT NULL,
  PRIMARY KEY (group_id, user_id)
) STRICT;
CREATE INDEX group_invitations_by_user ON group_invitations (user_id);

CREATE TRIGGER invitations_same_team
BEFORE INSERT ON group_invitations BEGIN
  SELECT RAISE(ABORT, 'an invitation must be for a user of the same team')
  WHERE (SELECT team_id FROM groups WHERE id = NEW.group_id)
     <> (SELECT team_id FROM users  WHERE id = NEW.user_id);
END;

-- Whoever is in the group has nothing left to accept.
CREATE TRIGGER invitations_gone_when_member
AFTER INSERT ON group_members BEGIN
  DELETE FROM group_invitations WHERE group_id = NEW.group_id AND user_id = NEW.user_id;
END;
