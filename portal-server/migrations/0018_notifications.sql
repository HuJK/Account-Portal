-- What a person is told (DESIGN §2.10): the results of what they asked for, changes that
-- concern them, NAS work of theirs that ended. Per portal account; the page says it in its
-- own language from `kind` and `data`. Only the newest 200 of an account are kept.
CREATE TABLE notifications (
  id          INTEGER PRIMARY KEY,
  account_id  INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  team_id     INTEGER REFERENCES teams(id) ON DELETE CASCADE,
  kind        TEXT NOT NULL,
  data        TEXT NOT NULL DEFAULT '{}',   -- JSON
  link        TEXT NOT NULL DEFAULT '',     -- a route of the web interface
  created_at  INTEGER NOT NULL,
  read_at     INTEGER
) STRICT;
CREATE INDEX notifications_by_account ON notifications(account_id, id);
CREATE INDEX notifications_unread ON notifications(account_id) WHERE read_at IS NULL;
