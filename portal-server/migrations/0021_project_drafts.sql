-- Projects are drafted first (DESIGN §2.9): the settings of the project group, who is in it
-- and the volumes it is to get. A draft holds nothing on the machines or the NAS, not even
-- its name or a gid. It becomes a project group with its volumes when it is created: by its
-- owner where the team does not review new projects, otherwise once somebody approves it.
-- Everything is checked again at that moment.
CREATE TABLE project_drafts (
  id            INTEGER PRIMARY KEY,
  team_id       INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  owner_user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  -- Who drafted it: where its volumes may go is decided with their permissions.
  account_id    INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
  name          TEXT NOT NULL,                   -- the group name it is to get
  display_name  TEXT NOT NULL DEFAULT '',
  visibility    TEXT NOT NULL DEFAULT 'public_read'
                CHECK (visibility IN ('public','public_read','private')),
  description   TEXT NOT NULL DEFAULT '',
  quota_bytes   INTEGER,                         -- NULL: no limit
  members       TEXT NOT NULL DEFAULT '[]',      -- JSON: user ids besides the owner
  status        TEXT NOT NULL DEFAULT 'draft' CHECK (status IN ('draft','submitted','rejected')),
  reason        TEXT NOT NULL DEFAULT '',        -- why it was sent back
  created_at    INTEGER NOT NULL,
  submitted_at  INTEGER
) STRICT;
CREATE INDEX project_drafts_team ON project_drafts (team_id, status);
CREATE INDEX project_drafts_owner ON project_drafts (owner_user_id);

-- The volumes a draft is to get, in the order they were added. No references to the
-- storage or the volume above: what is gone by the time the draft is applied is reported,
-- not silently dropped.
CREATE TABLE draft_volumes (
  id         INTEGER PRIMARY KEY,
  draft_id   INTEGER NOT NULL REFERENCES project_drafts(id) ON DELETE CASCADE,
  storage_id INTEGER NOT NULL,
  parent_id  INTEGER,                            -- NULL: the storage's top level
  name       TEXT NOT NULL,
  template   TEXT                                -- NULL: the place's default; '': none
) STRICT;
CREATE INDEX draft_volumes_draft ON draft_volumes (draft_id);

-- What a team tells its people about projects, per language: {"zh": markdown, "en": …}.
ALTER TABLE teams ADD COLUMN project_notes TEXT NOT NULL DEFAULT '{}';

-- Project groups that waited for approval, or were sent back, become drafts: they never
-- reached the machines and hold no volumes.
INSERT INTO project_drafts (team_id, owner_user_id, account_id, name, display_name, visibility,
                            description, quota_bytes, members, status, reason, created_at, submitted_at)
SELECT g.team_id, g.owner_user_id, (SELECT account_id FROM users WHERE id = g.owner_user_id),
       g.name, g.display_name, g.visibility, g.description, g.quota_bytes,
       (SELECT json_group_array(user_id) FROM group_members
         WHERE group_id = g.id AND user_id <> g.owner_user_id),
       CASE g.status WHEN 'pending' THEN 'submitted' ELSE 'rejected' END, g.status_reason,
       unixepoch(), unixepoch()
  FROM groups g
 WHERE g.kind = 'normal' AND g.status IN ('pending','rejected') AND g.owner_user_id IS NOT NULL;
DELETE FROM groups WHERE kind = 'normal' AND status IN ('pending','rejected');
