-- Identities (DESIGN §2.11): org-level special groups with a gid. A resource that belongs
-- to an identity is only for its members; team admins and project membership get no
-- exception. The org admin adds identities and gives resources to them; every identity
-- has its own admins, who manage its members.

-- Where the gids of an org's identities come from. It may not overlap a range of a team in
-- the org (checked by the service and by the triggers below).
CREATE TABLE org_ranges (
  org_id  INTEGER PRIMARY KEY REFERENCES orgs(id) ON DELETE CASCADE,
  lo      INTEGER NOT NULL,
  hi      INTEGER NOT NULL,
  CHECK (lo >= 1000 AND lo <= hi)
) STRICT;

CREATE TABLE identities (
  id          INTEGER PRIMARY KEY,
  org_id      INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
  key         TEXT NOT NULL,          -- ^[a-z][a-z0-9_-]{0,28}$; id-<key> on the nodes
  gid         INTEGER NOT NULL,
  name_zh     TEXT NOT NULL,
  name_en     TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  public      INTEGER NOT NULL DEFAULT 0 CHECK (public IN (0, 1)),
  created_at  INTEGER NOT NULL,
  UNIQUE (org_id, key),
  UNIQUE (org_id, gid)
) STRICT;

CREATE TABLE identity_admins (
  identity_id INTEGER NOT NULL REFERENCES identities(id) ON DELETE CASCADE,
  account_id  INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  PRIMARY KEY (identity_id, account_id)
) STRICT;

-- A membership past `expires_at` no longer counts; nobody has to remove it.
CREATE TABLE identity_members (
  identity_id INTEGER NOT NULL REFERENCES identities(id) ON DELETE CASCADE,
  account_id  INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  expires_at  INTEGER,
  note        TEXT NOT NULL DEFAULT '',
  added_by    INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  added_at    INTEGER NOT NULL,
  -- the person and the identity's admins were told it is about to end
  warned_at   INTEGER,
  PRIMARY KEY (identity_id, account_id)
) STRICT;
CREATE INDEX identity_members_by_account ON identity_members(account_id);

CREATE TABLE identity_requests (
  id              INTEGER PRIMARY KEY,
  identity_id     INTEGER NOT NULL REFERENCES identities(id) ON DELETE CASCADE,
  account_id      INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  registration_id INTEGER REFERENCES registration_requests(id) ON DELETE SET NULL,
  note            TEXT NOT NULL DEFAULT '',
  status          TEXT NOT NULL DEFAULT 'pending'
                  CHECK (status IN ('pending', 'approved', 'rejected', 'cancelled')),
  reason          TEXT NOT NULL DEFAULT '',
  decided_by      INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  created_at      INTEGER NOT NULL,
  decided_at      INTEGER
) STRICT;
CREATE UNIQUE INDEX identity_requests_pending ON identity_requests(identity_id, account_id)
  WHERE status = 'pending';

-- A mount point can belong to one identity (isolation designed, built on the portal side).
ALTER TABLE mount_points ADD COLUMN identity_id INTEGER REFERENCES identities(id) ON DELETE RESTRICT;

-- Compute nodes and their GPUs (DESIGN §11). A node is a machine token that reported once.
CREATE TABLE nodes (
  id          INTEGER PRIMARY KEY,
  team_id     INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  token_id    INTEGER NOT NULL UNIQUE REFERENCES machine_tokens(id) ON DELETE CASCADE,
  hostname    TEXT NOT NULL,
  seen_at     INTEGER,
  gpu_mode    TEXT NOT NULL DEFAULT 'shared' CHECK (gpu_mode IN ('shared', 'mixed', 'reserved')),
  identity_id INTEGER REFERENCES identities(id) ON DELETE RESTRICT
) STRICT;

CREATE TABLE gpus (
  id          INTEGER PRIMARY KEY,
  node_id     INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  uuid        TEXT NOT NULL UNIQUE,
  idx         INTEGER NOT NULL,
  model       TEXT NOT NULL DEFAULT '',
  memory_mb   INTEGER NOT NULL DEFAULT 0,
  present     INTEGER NOT NULL DEFAULT 1 CHECK (present IN (0, 1)),
  identity_id INTEGER REFERENCES identities(id) ON DELETE RESTRICT  -- NULL: follow the node
) STRICT;
CREATE INDEX gpus_by_node ON gpus(node_id);

-- Active and ended are not stored: they follow from `approved` and the time. A request to
-- extend is its own row (`extends`) until it is decided; approving moves the original's end.
CREATE TABLE gpu_requests (
  id           INTEGER PRIMARY KEY,
  team_id      INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  group_id     INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,  -- live ones block in the service
  node_id      INTEGER NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
  gpus         TEXT NOT NULL,          -- JSON array of gpus.id
  start_at     INTEGER NOT NULL,
  end_at       INTEGER NOT NULL,
  purpose      TEXT NOT NULL DEFAULT '',
  status       TEXT NOT NULL DEFAULT 'pending'
               CHECK (status IN ('pending', 'approved', 'rejected', 'withdrawn', 'released')),
  extends      INTEGER REFERENCES gpu_requests(id) ON DELETE CASCADE,
  requested_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  decided_by   INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  reason       TEXT NOT NULL DEFAULT '',
  created_at   INTEGER NOT NULL,
  decided_at   INTEGER,
  released_at  INTEGER,
  -- reminders sent: 1 = a day before the end, 2 = an hour before, 3 = ended
  told         INTEGER NOT NULL DEFAULT 0,
  CHECK (end_at > start_at)
) STRICT;
CREATE INDEX gpu_requests_by_node ON gpu_requests(node_id, end_at);
CREATE INDEX gpu_requests_by_group ON gpu_requests(group_id);
CREATE INDEX gpu_requests_pending ON gpu_requests(team_id) WHERE status = 'pending';

-- How long a request may be, and what is approved without anybody looking (NULL: nothing).
ALTER TABLE teams ADD COLUMN gpu_max_days INTEGER NOT NULL DEFAULT 14 CHECK (gpu_max_days BETWEEN 1 AND 365);
ALTER TABLE teams ADD COLUMN gpu_auto_gpus INTEGER CHECK (gpu_auto_gpus IS NULL OR gpu_auto_gpus >= 1);
ALTER TABLE teams ADD COLUMN gpu_auto_days INTEGER CHECK (gpu_auto_days IS NULL OR gpu_auto_days >= 1);

-- Backstop for §2.4 invariant 9: an identity's gid lies in its org's range, and that range
-- overlaps no range of a team in the org.
CREATE TRIGGER identities_gid_in_range BEFORE INSERT ON identities
WHEN NOT EXISTS (SELECT 1 FROM org_ranges r WHERE r.org_id = NEW.org_id AND NEW.gid BETWEEN r.lo AND r.hi)
BEGIN
  SELECT RAISE(ABORT, 'the gid of an identity lies in its org''s identity range');
END;
CREATE TRIGGER org_ranges_apart_i BEFORE INSERT ON org_ranges
WHEN EXISTS (SELECT 1 FROM team_ranges tr JOIN teams t ON t.id = tr.team_id
             WHERE t.org_id = NEW.org_id AND tr.lo <= NEW.hi AND NEW.lo <= tr.hi)
BEGIN
  SELECT RAISE(ABORT, 'the identity range overlaps a range of a team in the org');
END;
CREATE TRIGGER org_ranges_apart_u BEFORE UPDATE ON org_ranges
WHEN EXISTS (SELECT 1 FROM team_ranges tr JOIN teams t ON t.id = tr.team_id
             WHERE t.org_id = NEW.org_id AND tr.lo <= NEW.hi AND NEW.lo <= tr.hi)
BEGIN
  SELECT RAISE(ABORT, 'the identity range overlaps a range of a team in the org');
END;
CREATE TRIGGER team_ranges_apart_from_identities BEFORE INSERT ON team_ranges
WHEN EXISTS (SELECT 1 FROM org_ranges r JOIN teams t ON t.org_id = r.org_id
             WHERE t.id = NEW.team_id AND r.lo <= NEW.hi AND NEW.lo <= r.hi)
BEGIN
  SELECT RAISE(ABORT, 'the range overlaps the identity range of the org');
END;
