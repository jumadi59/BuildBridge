-- One-time pairing codes (M1). Only a domain-separated SHA-256 of the code is
-- stored; a code is single-use and expires.
CREATE TABLE pairing_codes (
    id         TEXT PRIMARY KEY NOT NULL,
    name       TEXT NOT NULL,
    code_hash  TEXT NOT NULL UNIQUE,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    used_at    TEXT
) STRICT;
