-- An import that is followed by a repair of group and modes once it is done (DESIGN §10.8).
ALTER TABLE volume_jobs ADD COLUMN then_repair INTEGER NOT NULL DEFAULT 0;
