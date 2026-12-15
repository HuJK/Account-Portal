-- The org's default identity (DESIGN §2.11): every member of the org holds it and nobody is
-- added to it; a node or mount point of no identity is the default's.
ALTER TABLE orgs ADD COLUMN default_identity_id INTEGER REFERENCES identities(id) ON DELETE SET NULL;
