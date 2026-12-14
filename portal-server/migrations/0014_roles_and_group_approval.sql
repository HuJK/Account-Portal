-- Roles (DESIGN §3.1): the usual three-part model. A permission is one thing that can be
-- done ("groups.approve"); a role is a named set of permissions; a binding gives a role to
-- an account in a scope, here a team. System, org and team admins stay what they were: they
-- hold every permission in their scope without a row here.
CREATE TABLE roles (
  key         TEXT PRIMARY KEY,
  name        TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  permissions TEXT NOT NULL,               -- JSON array of permission names
  builtin     INTEGER NOT NULL DEFAULT 0   -- shipped with the portal, not to be edited
) STRICT;

CREATE TABLE role_bindings (
  role_key   TEXT NOT NULL REFERENCES roles(key) ON DELETE CASCADE,
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  team_id    INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (role_key, account_id, team_id)
) STRICT;
CREATE INDEX role_bindings_account ON role_bindings (account_id);

INSERT INTO roles (key, name, description, permissions, builtin) VALUES
('reviewer', 'Reviewer', 'Decides registration requests and requests for new project groups.',
 '["registrations.decide","groups.approve"]', 1),
('auditor', 'Auditor', 'Reads the team''s audit log.', '["audit.view"]', 1);

-- New project groups can wait for somebody to approve them (DESIGN §2.9).
ALTER TABLE teams ADD COLUMN group_approval INTEGER NOT NULL DEFAULT 0;
ALTER TABLE groups ADD COLUMN status TEXT NOT NULL DEFAULT 'active'
      CHECK (status IN ('active','pending','rejected'));
ALTER TABLE groups ADD COLUMN status_reason TEXT NOT NULL DEFAULT '';
