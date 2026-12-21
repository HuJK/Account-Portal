-- A system admin may disable an account (DESIGN §2.1, v0.39): while it is, it cannot sign
-- in to the portal, and every user linked to it is locked on the machines, whatever the
-- user's own `locked` says. Enabling it again leaves each user as it was.
ALTER TABLE accounts ADD COLUMN disabled_at INTEGER;

-- The machines of every team with a user of the account take the change at once.
CREATE TRIGGER accounts_disabled_serial AFTER UPDATE OF disabled_at ON accounts
WHEN OLD.disabled_at IS NOT NEW.disabled_at BEGIN
  UPDATE teams SET serial = serial + 1
   WHERE id IN (SELECT team_id FROM users WHERE account_id = NEW.id);
END;
