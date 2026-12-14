-- What a project is for, and how much it may use (DESIGN §2.9, §10.11). Whoever asks for a
-- project says both; whoever approves it sees them. quota_bytes NULL: no limit (0 in the
-- API). A project gets 1 TiB unless somebody says otherwise, the ones there are as well; a
-- person's own group has none, their files count as theirs.
ALTER TABLE groups ADD COLUMN description TEXT NOT NULL DEFAULT '';
ALTER TABLE groups ADD COLUMN quota_bytes INTEGER;
UPDATE groups SET quota_bytes = 1099511627776 WHERE kind = 'normal';
