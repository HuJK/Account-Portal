-- NFS shares as machines mount them (DESIGN §10.8). A storage whose path lies below one on
-- the same NAS is covered by it: the managers of a volume may then move old directories of
-- their own from that share into the volume. Nothing ties a row to a storage; one that
-- covers none has no effect.
CREATE TABLE mount_points (
  id       INTEGER PRIMARY KEY,
  team_id  INTEGER NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
  nfs_host TEXT NOT NULL,
  nfs_path TEXT NOT NULL,
  UNIQUE (team_id, nfs_host, nfs_path)
) STRICT;

-- An import a volume's manager asked for (not a team admin): the uid the old directory has
-- to belong to; the machine doing the job checks it.
ALTER TABLE volume_jobs ADD COLUMN owner_uid INTEGER;
