-- What a mount point's quotas cover is its own setting (DESIGN §10.11): per user (ZFS
-- userquota), per project group and per person's own group (groupquota). A dataset that
-- holds only homes counts users; one that holds only managed storage counts groups. What a
-- mount point does not cover is left alone on the NAS.
ALTER TABLE mount_points ADD COLUMN quota_users INTEGER NOT NULL DEFAULT 1;
ALTER TABLE mount_points ADD COLUMN quota_projects INTEGER NOT NULL DEFAULT 1;
ALTER TABLE mount_points ADD COLUMN quota_user_groups INTEGER NOT NULL DEFAULT 0;

-- A person's own group (user group) gets 100 GiB; only an admin changes it. ZFS counts a
-- group quota over every file with that gid in the dataset, and a user group's gid is its
-- user's primary group, so their home and old folders count too.
UPDATE groups SET quota_bytes = 107374182400 WHERE kind = 'user' AND quota_bytes IS NULL;
-- However a user comes about (by hand, a registration, an import), their group gets it.
CREATE TRIGGER groups_user_quota AFTER INSERT ON groups
WHEN NEW.kind = 'user' AND NEW.quota_bytes IS NULL
BEGIN
  UPDATE groups SET quota_bytes = 107374182400 WHERE id = NEW.id;
END;
