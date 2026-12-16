-- One model for servers and GPUs (DESIGN §11, v0.28). A claim is a holder, a node, some of
-- its GPUs (none: logging in only) and a time, possibly with no end (253402300799). Holders are
-- project groups, a user's own group, or team-everyone: group_id NULL, every user of the team.
-- Logging in to a node and seeing a GPU in a container both need a live claim and, as before,
-- the identity. Claims may overlap; whoever approves sees it and decides.
--
-- The node modes go. What they meant becomes claims of team-everyone with no end: `shared` and
-- `mixed` the server and all its GPUs, `reserved` the server only. Nobody gets anything else
-- than before.

CREATE TABLE gpu_requests_new (
  id           INTEGER PRIMARY KEY,
  team_id      INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  group_id     INTEGER REFERENCES groups(id) ON DELETE CASCADE,  -- NULL: team-everyone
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
       CASE WHEN start_at <= unixepoch() THEN unixepoch() END,
       CASE WHEN end_at <= unixepoch() THEN unixepoch() END
  FROM gpu_requests;
DROP TABLE gpu_requests;
ALTER TABLE gpu_requests_new RENAME TO gpu_requests;
CREATE INDEX gpu_requests_by_node ON gpu_requests(node_id, end_at);
CREATE INDEX gpu_requests_by_group ON gpu_requests(group_id);
CREATE INDEX gpu_requests_pending ON gpu_requests(team_id) WHERE status = 'pending';

INSERT INTO gpu_requests (team_id, group_id, node_id, gpus, start_at, end_at, purpose, status,
                          created_at, decided_at, started_seen)
SELECT n.team_id, NULL, n.id,
       CASE WHEN n.gpu_mode = 'reserved' THEN '[]'
            ELSE (SELECT json_group_array(g.id) FROM (SELECT id FROM gpus WHERE node_id = n.id ORDER BY idx) g)
       END,
       unixepoch(), 253402300799, '', 'approved', unixepoch(), unixepoch(), unixepoch()
  FROM nodes n;

ALTER TABLE nodes DROP COLUMN gpu_mode;

-- An approved claim that comes, goes, changes, or starts or ends (seen above) changes who may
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
