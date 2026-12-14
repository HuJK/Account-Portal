-- Work on the NAS for a volume, done by a machine running `portal-agent jobs` (DESIGN §10.8):
-- moving an old directory in ('import') and setting group and modes of what is in it ('repair').
CREATE TABLE volume_jobs (
  id          INTEGER PRIMARY KEY,
  team_id     INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  volume_id   INTEGER NOT NULL REFERENCES volumes(id) ON DELETE CASCADE,
  kind        TEXT NOT NULL CHECK (kind IN ('import','repair')),
  source      TEXT,                        -- import: the old directory, absolute path on the NAS
  mode        TEXT CHECK (mode IN ('contents','folder')),
  status      TEXT NOT NULL DEFAULT 'queued'
              CHECK (status IN ('queued','running','done','failed','cancelled')),
  cancel_requested INTEGER NOT NULL DEFAULT 0,
  scanned     INTEGER NOT NULL DEFAULT 0,  -- entries looked at
  changed     INTEGER NOT NULL DEFAULT 0,  -- entries moved or corrected
  problems    TEXT NOT NULL DEFAULT '[]',  -- JSON: the first few things that went wrong
  message     TEXT NOT NULL DEFAULT '',
  created_by  INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  worker_token_id INTEGER REFERENCES machine_tokens(id) ON DELETE SET NULL,
  created_at  INTEGER NOT NULL,
  started_at  INTEGER,
  heartbeat_at INTEGER,                    -- when its machine last reported
  finished_at INTEGER,
  CHECK ((kind = 'import') = (source IS NOT NULL))
) STRICT;

-- One job at a time per volume.
CREATE UNIQUE INDEX volume_jobs_open ON volume_jobs(volume_id) WHERE status IN ('queued','running');
CREATE INDEX volume_jobs_by_volume ON volume_jobs(volume_id, id);
