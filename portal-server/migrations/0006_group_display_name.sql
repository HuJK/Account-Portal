-- A project's display name (DESIGN §2.6): capitals, spaces, dots, CJK. `name` stays the
-- POSIX group name written to /etc/group. Empty = show `name`.
ALTER TABLE groups ADD COLUMN display_name TEXT NOT NULL DEFAULT '';
