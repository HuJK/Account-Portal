-- Sessions of the Management API and audit scoping (DESIGN §4.1, §8).

-- A session is a random id in a cookie; only its SHA-256 is stored.
CREATE TABLE sessions (
  token_hash BLOB PRIMARY KEY,
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE INDEX sessions_account ON sessions (account_id);

-- Which org / team an audit row belongs to, so admins can read the rows of their scope.
-- Plain numbers on purpose: the log outlives the org or team it talks about.
ALTER TABLE audit_log ADD COLUMN org_id  INTEGER;
ALTER TABLE audit_log ADD COLUMN team_id INTEGER;
CREATE INDEX audit_log_team ON audit_log (team_id, id);
CREATE INDEX audit_log_org  ON audit_log (org_id, id);
