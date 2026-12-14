-- The dataset behind a mount point as a whole at the last report (DESIGN §10.11): bytes used
-- (snapshots and datasets below included), bytes still available, and of what is used what
-- only snapshots hold. NULL: not read yet.
ALTER TABLE mount_points ADD COLUMN space_used INTEGER;
ALTER TABLE mount_points ADD COLUMN space_available INTEGER;
ALTER TABLE mount_points ADD COLUMN space_snapshots INTEGER;
