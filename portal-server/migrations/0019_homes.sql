-- Home directories made when a user is made (DESIGN §6.4). Where they go is the team's:
-- `home_nfs` is the NAS directory that holds what `home_pattern` names on the nodes up to
-- `{username}` (/home/ ↔ 10.0.0.7:/pool/Home); NULL: homes are not made. The machine that
-- runs `portal-agent jobs` makes a missing one, copies `home_skel` (a directory on that
-- machine) into it and gives it to the user. One that is there is never touched.
ALTER TABLE teams ADD COLUMN home_nfs TEXT;
ALTER TABLE teams ADD COLUMN home_skel TEXT NOT NULL DEFAULT '/etc/skel';
ALTER TABLE teams ADD COLUMN home_mode TEXT NOT NULL DEFAULT '0750';
-- NULL: nothing to do; 'pending': to be made; then 'done' or 'failed' with a message.
ALTER TABLE users ADD COLUMN home_state TEXT CHECK (home_state IN ('pending','done','failed'));
ALTER TABLE users ADD COLUMN home_message TEXT NOT NULL DEFAULT '';
-- However a user comes about (by hand, a registration, an import).
CREATE TRIGGER users_home_pending AFTER INSERT ON users
WHEN (SELECT home_nfs FROM teams WHERE id = NEW.team_id) IS NOT NULL
BEGIN
  UPDATE users SET home_state = 'pending' WHERE id = NEW.id;
END;
