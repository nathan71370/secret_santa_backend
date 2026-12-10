-- Sign-in sessions (OpenID Connect). The cookie carries a random 256-bit
-- identifier; only its SHA-256 is stored here, so a copy of this table does
-- not let anyone impersonate a session. Tokens are kept to renew the session
-- at the provider (refresh token) and to end it there (ID token).
CREATE TABLE sessions (
    id_hash           TEXT PRIMARY KEY,
    sub               TEXT NOT NULL,
    email             TEXT NOT NULL,
    name              TEXT NOT NULL,
    picture           TEXT,
    is_admin          INTEGER NOT NULL DEFAULT 0,
    access_token      TEXT NOT NULL,
    refresh_token     TEXT,
    id_token          TEXT NOT NULL,
    -- Past this instant the next request renews the tokens.
    access_expires_at TEXT NOT NULL,
    -- 30 days after sign-in; expired rows are swept.
    expires_at        TEXT NOT NULL,
    created_at        TEXT NOT NULL
);

CREATE INDEX sessions_expires_at ON sessions (expires_at);
