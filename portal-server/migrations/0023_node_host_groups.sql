-- docker / sudo per machine (DESIGN §2.8), and machines only an identity's members log into
-- (§2.11). A node set to its own list of docker / sudo uses it; every other machine of the
-- team, including one that never reported to the portal, uses the users' own attributes
-- (`user_host_groups`): the default machine.
ALTER TABLE nodes ADD COLUMN own_host_groups INTEGER NOT NULL DEFAULT 0 CHECK (own_host_groups IN (0, 1));

CREATE TABLE node_host_groups (
  node_id INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  key     TEXT NOT NULL CHECK (key IN ('docker', 'sudo')),
  PRIMARY KEY (node_id, user_id, key)
) STRICT;

-- They are in the account snapshot, so changing them moves the team serial (§6.2).
CREATE TRIGGER node_host_groups_serial_i AFTER INSERT ON node_host_groups BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = (SELECT team_id FROM nodes WHERE id = NEW.node_id); END;
CREATE TRIGGER node_host_groups_serial_d AFTER DELETE ON node_host_groups BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = (SELECT team_id FROM nodes WHERE id = OLD.node_id); END;
CREATE TRIGGER nodes_host_groups_serial_u AFTER UPDATE OF own_host_groups, hostname, identity_id ON nodes
WHEN OLD.own_host_groups IS NOT NEW.own_host_groups OR OLD.hostname IS NOT NEW.hostname
  OR OLD.identity_id IS NOT NEW.identity_id BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = NEW.team_id; END;

-- A node of an identity lets only its members log in (§2.11), so who holds an identity is in
-- the snapshot of every team of the org. A membership that ends moves the serial too: the
-- server notes it once a minute (`ended_seen`).
ALTER TABLE identity_members ADD COLUMN ended_seen INTEGER;
CREATE TRIGGER identity_members_serial_i AFTER INSERT ON identity_members BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE org_id = (SELECT org_id FROM identities WHERE id = NEW.identity_id); END;
CREATE TRIGGER identity_members_serial_u AFTER UPDATE OF expires_at, ended_seen ON identity_members BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE org_id = (SELECT org_id FROM identities WHERE id = NEW.identity_id); END;
CREATE TRIGGER identity_members_serial_d AFTER DELETE ON identity_members BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE org_id = (SELECT org_id FROM identities WHERE id = OLD.identity_id); END;
