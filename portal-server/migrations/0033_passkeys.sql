-- Passkeys (DESIGN §8, v0.35): signing in to the portal with a key on a phone, a laptop or a
-- security key, the user verified there, instead of the password. Only the public key is kept.

-- The account's user handle for passkeys: random, made with its first passkey; it says nothing
-- about the person.
ALTER TABLE accounts ADD COLUMN webauthn_id BLOB;
CREATE UNIQUE INDEX accounts_webauthn_id ON accounts (webauthn_id) WHERE webauthn_id IS NOT NULL;

CREATE TABLE passkeys (
  id             INTEGER PRIMARY KEY,
  account_id     INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
  credential_id  BLOB NOT NULL UNIQUE,
  public_key     BLOB NOT NULL,                    -- the COSE_Key as the authenticator sent it
  alg            INTEGER NOT NULL CHECK (alg IN (-7, -8, -257)),
  sign_count     INTEGER NOT NULL DEFAULT 0,
  name           TEXT NOT NULL DEFAULT '',
  transports     TEXT NOT NULL DEFAULT '[]',       -- JSON: how the browser may reach it
  backed_up      INTEGER NOT NULL DEFAULT 0,       -- synced to the maker's cloud
  created_at     INTEGER NOT NULL,
  last_used_at   INTEGER
) STRICT;
CREATE INDEX passkeys_by_account ON passkeys (account_id);

-- What a browser is asked to sign, used once: for making a passkey (the account's) or for
-- signing in (nobody's yet). They last minutes.
CREATE TABLE webauthn_challenges (
  challenge   BLOB PRIMARY KEY,
  account_id  INTEGER REFERENCES accounts(id) ON DELETE CASCADE,
  purpose     TEXT NOT NULL CHECK (purpose IN ('register', 'login')),
  expires_at  INTEGER NOT NULL
) STRICT;
