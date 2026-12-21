-- Distribution (M2). Signing profiles hold REFERENCES only: the App Store
-- Connect API private key lives in an owner-only file on the worker and is
-- never stored in the database.
CREATE TABLE signing_profiles (
    id           TEXT PRIMARY KEY NOT NULL,
    team_id      TEXT NOT NULL,
    signing_mode TEXT NOT NULL,
    keychain_ref TEXT,
    api_key_id   TEXT NOT NULL,
    issuer_id    TEXT NOT NULL,
    api_key_ref  TEXT NOT NULL,
    -- JSON object: group ref (as used in the manifest) -> App Store Connect group name.
    beta_groups  TEXT NOT NULL DEFAULT '{}',
    created_at   TEXT NOT NULL,
    updated_at   TEXT NOT NULL
) STRICT;

CREATE TABLE deployments (
    job_id          TEXT PRIMARY KEY NOT NULL REFERENCES jobs(id),
    attempt         INTEGER NOT NULL DEFAULT 1,
    state           TEXT NOT NULL,
    profile_ref     TEXT NOT NULL,
    apple_app_id    TEXT,
    apple_build_id  TEXT,
    group_ref       TEXT,
    detail          TEXT,
    last_checked_at TEXT,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL
) STRICT;
