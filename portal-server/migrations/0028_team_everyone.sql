-- team-everyone is a group (DESIGN §2.4, v0.31). A team names one of its project groups in its
-- settings, and the database keeps every user of the team in it, as it keeps a user's own group
-- with the user. Everything else takes it as any group: who may log in, who sees a GPU, who
-- reaches a volume, who manages it. So a claim always has a group. Claims of team-everyone from
-- before (group_id NULL) are given a group by hand before this runs.

ALTER TABLE teams ADD COLUMN everyone_group_id INTEGER REFERENCES groups(id) ON DELETE SET NULL;

-- A project group of the same team.
CREATE TRIGGER teams_everyone_group BEFORE UPDATE OF everyone_group_id ON teams
WHEN NEW.everyone_group_id IS NOT NULL
 AND NOT EXISTS (SELECT 1 FROM groups WHERE id = NEW.everyone_group_id AND team_id = NEW.id AND kind = 'normal') BEGIN
  SELECT RAISE(ABORT, 'team-everyone is a project group of the team');
END;

-- Everybody of the team is in it: all of them once it is named, and each user made after.
CREATE TRIGGER teams_everyone_members AFTER UPDATE OF everyone_group_id ON teams
WHEN NEW.everyone_group_id IS NOT NULL BEGIN
  INSERT OR IGNORE INTO group_members (group_id, user_id)
  SELECT NEW.everyone_group_id, id FROM users WHERE team_id = NEW.id;
END;
CREATE TRIGGER users_join_everyone AFTER INSERT ON users BEGIN
  INSERT OR IGNORE INTO group_members (group_id, user_id)
  SELECT everyone_group_id, NEW.id FROM teams WHERE id = NEW.team_id AND everyone_group_id IS NOT NULL;
END;

-- Nobody is taken out while they are in the team. The CASCADE from deleting the user, the
-- group or the team is let through: the parent row is gone when it runs (as in 0002).
CREATE TRIGGER everyone_members_stay BEFORE DELETE ON group_members
WHEN EXISTS (SELECT 1 FROM groups WHERE id = OLD.group_id)
 AND EXISTS (SELECT 1 FROM teams t JOIN users u ON u.team_id = t.id
              WHERE t.everyone_group_id = OLD.group_id AND u.id = OLD.user_id) BEGIN
  SELECT RAISE(ABORT, 'everybody of the team is in team-everyone');
END;

-- Every claim has a group.
CREATE TABLE gpu_requests_new (
  id           INTEGER PRIMARY KEY,
  team_id      INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  group_id     INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,  -- live ones block in the service
  node_id      INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  gpus         TEXT NOT NULL,          -- JSON array of gpus.id; [] = logging in only
  start_at     INTEGER NOT NULL,
  end_at       INTEGER NOT NULL,       -- 253402300799: no end
  purpose      TEXT NOT NULL DEFAULT '',
  status       TEXT NOT NULL DEFAULT 'pending'
               CHECK (status IN ('pending', 'approved', 'rejected', 'withdrawn', 'released')),
  extends      INTEGER REFERENCES gpu_requests_new(id) ON DELETE CASCADE,
  requested_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  decided_by   INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  reason       TEXT NOT NULL DEFAULT '',
  created_at   INTEGER NOT NULL,
  decided_at   INTEGER,
  released_at  INTEGER,
  -- reminders sent: 1 = a day before the end, 2 = an hour before, 3 = ended
  told         INTEGER NOT NULL DEFAULT 0,
  -- When the server noticed that an approved one started or ended (once a minute): who may
  -- log in is in the account snapshot, and these move its serial.
  started_seen INTEGER,
  ended_seen   INTEGER,
  CHECK (end_at > start_at)
) STRICT;

INSERT INTO gpu_requests_new (id, team_id, group_id, node_id, gpus, start_at, end_at, purpose, status, extends,
                              requested_by, decided_by, reason, created_at, decided_at, released_at, told,
                              started_seen, ended_seen)
SELECT id, team_id, group_id, node_id, gpus, start_at, end_at, purpose, status, extends,
       requested_by, decided_by, reason, created_at, decided_at, released_at, told,
       started_seen, ended_seen
  FROM gpu_requests;
DROP TABLE gpu_requests;
ALTER TABLE gpu_requests_new RENAME TO gpu_requests;
CREATE INDEX gpu_requests_by_node ON gpu_requests(node_id, end_at);
CREATE INDEX gpu_requests_by_group ON gpu_requests(group_id);
CREATE INDEX gpu_requests_pending ON gpu_requests(team_id) WHERE status = 'pending';

-- As in 0027: an approved claim that comes, goes, changes, or starts or ends changes who may
-- log in where; pending ones and reminders do not.
CREATE TRIGGER gpu_requests_serial_i AFTER INSERT ON gpu_requests WHEN NEW.status = 'approved' BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = NEW.team_id; END;
CREATE TRIGGER gpu_requests_serial_u AFTER UPDATE ON gpu_requests
WHEN (OLD.status = 'approved' OR NEW.status = 'approved')
 AND (OLD.status IS NOT NEW.status OR OLD.gpus IS NOT NEW.gpus OR OLD.group_id IS NOT NEW.group_id
      OR OLD.start_at IS NOT NEW.start_at OR OLD.end_at IS NOT NEW.end_at
      OR OLD.started_seen IS NOT NEW.started_seen OR OLD.ended_seen IS NOT NEW.ended_seen) BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = NEW.team_id; END;
CREATE TRIGGER gpu_requests_serial_d AFTER DELETE ON gpu_requests WHEN OLD.status = 'approved' BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = OLD.team_id; END;
