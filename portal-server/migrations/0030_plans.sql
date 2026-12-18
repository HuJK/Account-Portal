-- Plans (DESIGN §11.2, v0.33): what a group holds is a set of plans, each some servers and some
-- of their GPUs for a time, edited in place. A claim was one server; a plan has a list of them.
-- A request to extend was a row with the new end only; a pending change is a row with the whole
-- version asked for, which takes the plan's place once approved.

CREATE TABLE gpu_requests_new (
  id           INTEGER PRIMARY KEY,
  team_id      INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  group_id     INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,  -- live ones block in the service
  nodes        TEXT NOT NULL,          -- JSON array of nodes.id: logging in there; never empty
  gpus         TEXT NOT NULL,          -- JSON array of gpus.id, each on one of the nodes
  start_at     INTEGER NOT NULL,
  end_at       INTEGER NOT NULL,       -- 253402300799: no end
  purpose      TEXT NOT NULL DEFAULT '',
  status       TEXT NOT NULL DEFAULT 'pending'
               CHECK (status IN ('pending', 'approved', 'rejected', 'withdrawn', 'released')),
  -- A change of that plan waiting for a decision (or decided against): the whole new version.
  change_of    INTEGER REFERENCES gpu_requests_new(id) ON DELETE CASCADE,
  requested_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  decided_by   INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  reason       TEXT NOT NULL DEFAULT '',
  created_at   INTEGER NOT NULL,
  decided_at   INTEGER,
  released_at  INTEGER,
  -- reminders sent: 1 = a day before the end, 2 = an hour before, 3 = ended
  told         INTEGER NOT NULL DEFAULT 0,
  started_seen INTEGER,
  ended_seen   INTEGER,
  CHECK (end_at > start_at)
) STRICT;

-- One server each; a request to extend becomes a change with the plan's start and the new end.
INSERT INTO gpu_requests_new (id, team_id, group_id, nodes, gpus, start_at, end_at, purpose, status, change_of,
                              requested_by, decided_by, reason, created_at, decided_at, released_at, told,
                              started_seen, ended_seen)
SELECT r.id, r.team_id, r.group_id, json_array(r.node_id), r.gpus,
       CASE WHEN r.extends IS NULL THEN r.start_at ELSE (SELECT o.start_at FROM gpu_requests o WHERE o.id = r.extends) END,
       r.end_at, r.purpose, r.status, r.extends,
       r.requested_by, r.decided_by, r.reason, r.created_at, r.decided_at, r.released_at, r.told,
       r.started_seen, r.ended_seen
  FROM gpu_requests r
 ORDER BY r.extends IS NOT NULL, r.id;
DROP TABLE gpu_requests;
ALTER TABLE gpu_requests_new RENAME TO gpu_requests;
CREATE INDEX gpu_requests_by_end ON gpu_requests(end_at);
CREATE INDEX gpu_requests_by_group ON gpu_requests(group_id);
CREATE INDEX gpu_requests_pending ON gpu_requests(team_id) WHERE status = 'pending';

-- As in 0028: an approved plan that comes, goes, changes, or starts or ends changes who may log in
-- where; pending ones and reminders do not.
CREATE TRIGGER gpu_requests_serial_i AFTER INSERT ON gpu_requests WHEN NEW.status = 'approved' BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = NEW.team_id; END;
CREATE TRIGGER gpu_requests_serial_u AFTER UPDATE ON gpu_requests
WHEN (OLD.status = 'approved' OR NEW.status = 'approved')
 AND (OLD.status IS NOT NEW.status OR OLD.nodes IS NOT NEW.nodes OR OLD.gpus IS NOT NEW.gpus
      OR OLD.group_id IS NOT NEW.group_id OR OLD.start_at IS NOT NEW.start_at OR OLD.end_at IS NOT NEW.end_at
      OR OLD.started_seen IS NOT NEW.started_seen OR OLD.ended_seen IS NOT NEW.ended_seen) BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = NEW.team_id; END;
CREATE TRIGGER gpu_requests_serial_d AFTER DELETE ON gpu_requests WHEN OLD.status = 'approved' BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = OLD.team_id; END;
