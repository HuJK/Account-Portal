-- Looking at one level of the tree, or at one group's volumes, without reading the table
-- (DESIGN §10.9).
CREATE INDEX volumes_parent ON volumes(parent_id);
CREATE INDEX volumes_group ON volumes(group_id);

-- Volumes somebody keeps on their overview page.
CREATE TABLE volume_pins (
  account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  volume_id  INTEGER NOT NULL REFERENCES volumes(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (account_id, volume_id)
) STRICT;
