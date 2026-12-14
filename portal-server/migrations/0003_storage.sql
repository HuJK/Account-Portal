-- Storage volumes and templates (DESIGN §10.2, §10.3, §10.6).

CREATE TABLE volume_templates (
  key  TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  spec TEXT NOT NULL                       -- JSON, see portal_core::storage::TemplateSpec
) STRICT;

-- One table for every level: what sits directly in a storage (parent_id NULL) and
-- everything below. Who may create volumes directly in a storage, and its default
-- template, are in resources.meta (child_policy, child_template).
CREATE TABLE volumes (
  id          INTEGER PRIMARY KEY,
  resource_id INTEGER NOT NULL REFERENCES resources(id) ON DELETE RESTRICT,  -- the storage
  -- Kept when archived. Deleting the group clears it on archived volumes; a live one
  -- blocks the deletion through the CHECK below.
  group_id    INTEGER REFERENCES groups(id) ON DELETE SET NULL,
  parent_id   INTEGER REFERENCES volumes(id) ON DELETE RESTRICT,
  template    TEXT NOT NULL DEFAULT '',    -- template key at creation or '', informational
  name        TEXT NOT NULL,
  path        TEXT NOT NULL,               -- relative to the storage root: the parent's path and the name; fixed at creation
  group_mode  TEXT NOT NULL CHECK (group_mode IN ('ro','rw')),
  other_mode  TEXT NOT NULL CHECK (other_mode IN ('none','ro','rw')),
  -- who may create volumes below it, besides its managers
  child_policy TEXT NOT NULL DEFAULT 'managers'
               CHECK (child_policy IN ('managers','members','everyone')),
  -- whose a volume created below is by default: a project's, or the creator's user group
  child_owner TEXT NOT NULL DEFAULT 'project' CHECK (child_owner IN ('project','creator')),
  child_template TEXT,                     -- template a volume created below gets by default
  created_by  INTEGER REFERENCES users(id) ON DELETE SET NULL,
  archived_at INTEGER,
  UNIQUE (resource_id, path),
  CHECK (other_mode <> 'rw' OR group_mode = 'rw'),            -- other ≤ group
  CHECK (group_id IS NOT NULL OR archived_at IS NOT NULL)
) STRICT;

-- A volume sits on a storage, and its group belongs to the storage's team.
CREATE TRIGGER volumes_check_insert
BEFORE INSERT ON volumes BEGIN
  SELECT RAISE(ABORT, 'volume must sit on a storage resource')
  WHERE (SELECT kind FROM resources WHERE id = NEW.resource_id) IS NOT 'storage';
  SELECT RAISE(ABORT, 'volume group not in storage team')
  WHERE NEW.group_id IS NOT NULL
    AND (SELECT team_id FROM groups WHERE id = NEW.group_id)
        IS NOT (SELECT team_id FROM resources WHERE id = NEW.resource_id);
END;

CREATE TRIGGER volumes_check_update
BEFORE UPDATE OF resource_id, group_id ON volumes BEGIN
  SELECT RAISE(ABORT, 'volume must sit on a storage resource')
  WHERE (SELECT kind FROM resources WHERE id = NEW.resource_id) IS NOT 'storage';
  SELECT RAISE(ABORT, 'volume group not in storage team')
  WHERE NEW.group_id IS NOT NULL
    AND (SELECT team_id FROM groups WHERE id = NEW.group_id)
        IS NOT (SELECT team_id FROM resources WHERE id = NEW.resource_id);
END;

CREATE TRIGGER volumes_serial_i AFTER INSERT ON volumes BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE id = (SELECT team_id FROM resources WHERE id = NEW.resource_id); END;
CREATE TRIGGER volumes_serial_u AFTER UPDATE ON volumes BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE id = (SELECT team_id FROM resources WHERE id = NEW.resource_id); END;
CREATE TRIGGER volumes_serial_d AFTER DELETE ON volumes BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE id = (SELECT team_id FROM resources WHERE id = OLD.resource_id); END;

-- The default templates. They are rows, not an enum: adding one is an INSERT. A template
-- says what a volume created with it brings along, not where it goes. Others get what the
-- group's visibility gives. Under preprocessed/ and adapters/ anyone in the team opens a
-- volume of their own (their user group) for their own preprocessing or fine-tuning.
INSERT INTO volume_templates (key, name, spec) VALUES
('dataset', 'Dataset', '{"key":"dataset","name":"Dataset","group_mode":"rw","subs":[{"name":"raw","group_mode":"rw"},{"name":"preprocessed","group_mode":"rw","children":{"create":"everyone","owner":"creator"}}]}'),
('model-weight', 'ModelWeight', '{"key":"model-weight","name":"ModelWeight","group_mode":"rw","subs":[{"name":"adapters","group_mode":"rw","children":{"create":"everyone","owner":"creator"}}]}');
