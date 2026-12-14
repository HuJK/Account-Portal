-- Core schema (DESIGN §7.2). All tables STRICT; foreign_keys=ON is set per connection.

CREATE TABLE orgs (
  id   INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE
) STRICT;

CREATE TABLE teams (
  id            INTEGER PRIMARY KEY,
  org_id        INTEGER NOT NULL REFERENCES orgs(id) ON DELETE RESTRICT,
  name          TEXT NOT NULL,
  serial        INTEGER NOT NULL DEFAULT 0,
  home_pattern  TEXT NOT NULL DEFAULT '/home/{username}',
  default_shell TEXT NOT NULL DEFAULT '/bin/bash',
  registration_mode TEXT NOT NULL DEFAULT 'closed'
                    CHECK (registration_mode IN ('closed','approval','open')),
  registration_code TEXT,
  max_owned_groups    INTEGER NOT NULL DEFAULT 10,   -- groups one user may own (§10.1)
  max_groups_per_user INTEGER,                       -- NULL = unlimited (§10.5 fallback)
  UNIQUE (org_id, name)
) STRICT;

CREATE TABLE team_ranges (
  id      INTEGER PRIMARY KEY,
  team_id INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  kind    TEXT NOT NULL CHECK (kind IN ('uid','gid')),
  lo      INTEGER NOT NULL CHECK (lo >= 1000),
  hi      INTEGER NOT NULL,
  CHECK (lo <= hi)
) STRICT;

CREATE TABLE accounts (
  id              INTEGER PRIMARY KEY,
  login           TEXT NOT NULL UNIQUE,
  password_hash   TEXT NOT NULL,            -- crypt(3) format; '!' = no password yet
  display_name    TEXT NOT NULL DEFAULT '',
  is_system_admin INTEGER NOT NULL DEFAULT 0 CHECK (is_system_admin IN (0,1))
) STRICT;

CREATE TABLE org_admins (
  org_id     INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  PRIMARY KEY (org_id, account_id)
) STRICT;

CREATE TABLE team_admins (
  team_id    INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  PRIMARY KEY (team_id, account_id)
) STRICT;

CREATE TABLE registration_requests (
  id         INTEGER PRIMARY KEY,
  team_id    INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  username   TEXT NOT NULL,
  detail     TEXT NOT NULL DEFAULT '{}',
  status     TEXT NOT NULL DEFAULT 'pending'
             CHECK (status IN ('pending','approved','rejected')),
  decided_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  decided_at INTEGER,
  created_at INTEGER NOT NULL
) STRICT;
CREATE UNIQUE INDEX reg_one_pending
  ON registration_requests (team_id, account_id) WHERE status = 'pending';

CREATE TABLE users (
  id         INTEGER PRIMARY KEY,
  team_id    INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  account_id INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  username   TEXT NOT NULL,
  uid        INTEGER NOT NULL,
  gid        INTEGER NOT NULL,
  crypt_hash TEXT NOT NULL DEFAULT '!',
  locked     INTEGER NOT NULL DEFAULT 0 CHECK (locked IN (0,1)),
  home       TEXT,                          -- NULL → team.home_pattern
  shell      TEXT,                          -- NULL → team.default_shell
  password_changed_at INTEGER,
  full_name  TEXT NOT NULL DEFAULT '',
  student_id TEXT NOT NULL DEFAULT '',
  email      TEXT NOT NULL DEFAULT '',
  phone      TEXT NOT NULL DEFAULT '',
  extra      TEXT NOT NULL DEFAULT '{}',    -- JSON, user editable
  admin_extra TEXT NOT NULL DEFAULT '{}',   -- JSON: note, vpn …, admin only (§2.6)
  UNIQUE (team_id, username),
  UNIQUE (team_id, uid)
) STRICT;

CREATE TABLE groups (
  id            INTEGER PRIMARY KEY,
  team_id       INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  name          TEXT NOT NULL,
  gid           INTEGER NOT NULL,
  kind          TEXT NOT NULL CHECK (kind IN ('normal','user')),
  user_id       INTEGER REFERENCES users(id) ON DELETE CASCADE,   -- kind='user' only
  owner_user_id INTEGER REFERENCES users(id) ON DELETE SET NULL,
  UNIQUE (team_id, name),
  UNIQUE (team_id, gid),
  CHECK ((kind = 'user') = (user_id IS NOT NULL))
) STRICT;

CREATE TABLE group_members (
  group_id INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
  user_id  INTEGER NOT NULL REFERENCES users(id)  ON DELETE CASCADE,
  PRIMARY KEY (group_id, user_id)
) STRICT;

CREATE TABLE group_admins (
  group_id INTEGER NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
  user_id  INTEGER NOT NULL REFERENCES users(id)  ON DELETE CASCADE,
  PRIMARY KEY (group_id, user_id)
) STRICT;

CREATE TABLE ssh_keys (
  id      INTEGER PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  key     TEXT NOT NULL,
  comment TEXT NOT NULL DEFAULT ''
) STRICT;

CREATE TABLE user_host_groups (            -- docker / sudo attributes (§2.8)
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  key     TEXT NOT NULL CHECK (key IN ('docker','sudo')),
  PRIMARY KEY (user_id, key)
) STRICT;

CREATE TABLE resources (
  id       INTEGER PRIMARY KEY,
  name     TEXT NOT NULL,
  kind     TEXT NOT NULL DEFAULT 'generic' CHECK (kind IN ('generic','storage')),
  org_id   INTEGER REFERENCES orgs(id)   ON DELETE SET NULL,
  team_id  INTEGER REFERENCES teams(id)  ON DELETE SET NULL,
  group_id INTEGER REFERENCES groups(id) ON DELETE SET NULL,
  meta     TEXT NOT NULL DEFAULT '{}',     -- storage: {"nfs_host": "10.0.0.7", "nfs_path": "/mnt/MainPool/Storage"}
  -- A storage is bound to one team; this also makes "a team with storage cannot be
  -- deleted" hold, because the SET NULL would violate it (§10.6 invariant 3).
  CHECK (kind <> 'storage' OR team_id IS NOT NULL)
) STRICT;

CREATE TABLE machine_tokens (
  id           INTEGER PRIMARY KEY,
  team_id      INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  resource_id  INTEGER REFERENCES resources(id) ON DELETE CASCADE,  -- non-NULL = storage token
  name         TEXT NOT NULL,
  token_hash   BLOB NOT NULL UNIQUE,       -- SHA-256(token)
  last_used_at INTEGER,
  revoked_at   INTEGER
) STRICT;

CREATE TABLE audit_log (
  id         INTEGER PRIMARY KEY,
  at         INTEGER NOT NULL,
  account_id INTEGER,
  action     TEXT NOT NULL,
  target     TEXT NOT NULL,
  detail     TEXT NOT NULL DEFAULT '{}'
) STRICT;
