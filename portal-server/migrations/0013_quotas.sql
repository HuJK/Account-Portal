-- Space quotas per user and per project on the ZFS dataset behind a mount point
-- (DESIGN §10.11).
ALTER TABLE mount_points ADD COLUMN dataset TEXT;                    -- e.g. MainPool/DS; NULL: no quotas here
-- observe: only read what is used; enforce: also set the quotas on the NAS
ALTER TABLE mount_points ADD COLUMN quota_mode TEXT NOT NULL DEFAULT 'observe'
      CHECK (quota_mode IN ('off','observe','enforce'));
ALTER TABLE mount_points ADD COLUMN quota_user_default INTEGER;      -- bytes a user may use; NULL: no limit
ALTER TABLE mount_points ADD COLUMN quota_group_default INTEGER;                      -- projects: no limit
ALTER TABLE mount_points ADD COLUMN quota_seen_at INTEGER;           -- when a machine last reported
ALTER TABLE mount_points ADD COLUMN quota_problem TEXT NOT NULL DEFAULT '';

-- A limit of its own for one user or one project; bytes NULL: no limit for this one.
CREATE TABLE quota_overrides (
  mount_id   INTEGER NOT NULL REFERENCES mount_points(id) ON DELETE CASCADE,
  kind       TEXT NOT NULL CHECK (kind IN ('user','group')),
  subject_id INTEGER NOT NULL,             -- users.id or groups.id
  bytes      INTEGER,
  PRIMARY KEY (mount_id, kind, subject_id)
) STRICT;

-- What the NAS said at the last report: per uid / gid, bytes used and the quota in force.
CREATE TABLE quota_usage (
  mount_id INTEGER NOT NULL REFERENCES mount_points(id) ON DELETE CASCADE,
  kind     TEXT NOT NULL CHECK (kind IN ('user','group')),
  xid      INTEGER NOT NULL,               -- uid or gid
  used     INTEGER NOT NULL,
  quota    INTEGER NOT NULL,               -- 0: none
  PRIMARY KEY (mount_id, kind, xid)
) STRICT;
