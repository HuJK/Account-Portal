-- Renaming, removing, archiving into the storage's trash and back, measuring and purging a
-- volume are jobs too (DESIGN §10.4, §10.8): only the machine that runs `portal-agent jobs`
-- changes the volumes' directories. The kind check widens, so the table is made anew.
CREATE TABLE volume_jobs_new (
  id          INTEGER PRIMARY KEY,
  team_id     INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  volume_id   INTEGER NOT NULL REFERENCES volumes(id) ON DELETE CASCADE,
  kind        TEXT NOT NULL
              CHECK (kind IN ('import','repair','rename','remove','archive','restore','measure','purge')),
  source      TEXT,                        -- import: the old directory, absolute path on the NAS
  -- rename, archive, restore: where the directory goes, relative to the storage root
  target      TEXT,
  mode        TEXT CHECK (mode IN ('contents','folder')),
  status      TEXT NOT NULL DEFAULT 'queued'
              CHECK (status IN ('queued','running','done','failed','cancelled')),
  cancel_requested INTEGER NOT NULL DEFAULT 0,
  scanned     INTEGER NOT NULL DEFAULT 0,  -- entries looked at
  changed     INTEGER NOT NULL DEFAULT 0,  -- entries moved, corrected or removed
  problems    TEXT NOT NULL DEFAULT '[]',  -- JSON: the first few things that went wrong
  message     TEXT NOT NULL DEFAULT '',
  created_by  INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  worker_token_id INTEGER REFERENCES machine_tokens(id) ON DELETE SET NULL,
  created_at  INTEGER NOT NULL,
  started_at  INTEGER,
  heartbeat_at INTEGER,                    -- when its machine last reported
  finished_at INTEGER,
  owner_uid   INTEGER,
  then_repair INTEGER NOT NULL DEFAULT 0,
  CHECK ((kind = 'import') = (source IS NOT NULL)),
  CHECK ((kind IN ('rename','archive','restore')) = (target IS NOT NULL))
) STRICT;
INSERT INTO volume_jobs_new (id, team_id, volume_id, kind, source, mode, status, cancel_requested,
  scanned, changed, problems, message, created_by, worker_token_id, created_at, started_at,
  heartbeat_at, finished_at, owner_uid, then_repair)
SELECT id, team_id, volume_id, kind, source, mode, status, cancel_requested, scanned, changed,
  problems, message, created_by, worker_token_id, created_at, started_at, heartbeat_at,
  finished_at, owner_uid, then_repair FROM volume_jobs;
DROP TABLE volume_jobs;
ALTER TABLE volume_jobs_new RENAME TO volume_jobs;
CREATE UNIQUE INDEX volume_jobs_open ON volume_jobs(volume_id) WHERE status IN ('queued','running');
CREATE INDEX volume_jobs_by_volume ON volume_jobs(volume_id, id);

-- What an archived volume holds in the trash, once measured; NULL: not yet.
ALTER TABLE volumes ADD COLUMN trash_bytes INTEGER;
