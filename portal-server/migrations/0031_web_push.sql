-- Browser notifications by Web Push (DESIGN §2.10, v0.33). The server's key pair (VAPID, P-256),
-- made on its first start; the browsers each person allowed, with what it takes to encrypt for
-- them. A notification is sent to them once (pushed_at); those from before are not sent.

CREATE TABLE push_key (
  id     INTEGER PRIMARY KEY CHECK (id = 1),
  pkcs8  BLOB NOT NULL
) STRICT;

CREATE TABLE push_subscriptions (
  id          INTEGER PRIMARY KEY,
  account_id  INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  endpoint    TEXT NOT NULL UNIQUE,   -- the push service's URL for this browser
  p256dh      BLOB NOT NULL,          -- the browser's public key, 65 octets
  auth        BLOB NOT NULL,          -- 16 octets
  lang        TEXT NOT NULL DEFAULT 'zh' CHECK (lang IN ('zh', 'en')),
  origin      TEXT NOT NULL DEFAULT '',  -- where the page was, for a click without a public address
  created_at  INTEGER NOT NULL,
  failures    INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX push_subscriptions_by_account ON push_subscriptions(account_id);

ALTER TABLE notifications ADD COLUMN pushed_at INTEGER;
UPDATE notifications SET pushed_at = created_at;
CREATE INDEX notifications_unpushed ON notifications(id) WHERE pushed_at IS NULL;
