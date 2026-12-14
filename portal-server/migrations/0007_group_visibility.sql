-- A project group's default for the other_mode of the volumes created for it (DESIGN §10.2):
-- public → rw, public_read → ro, private → none; never above the volume's group_mode.
ALTER TABLE groups ADD COLUMN visibility TEXT NOT NULL DEFAULT 'public_read'
  CHECK (visibility IN ('public', 'public_read', 'private'));
