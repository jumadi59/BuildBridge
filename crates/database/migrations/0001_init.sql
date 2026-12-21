-- Jumbox Build Bridge schema v1 (forward-only migrations).
-- No secrets are stored here: tokens are SHA-256 digests, signing material is
-- referenced by name only.

CREATE TABLE clients (
    id          TEXT PRIMARY KEY NOT NULL,
    name        TEXT NOT NULL,
    token_hash  TEXT NOT NULL UNIQUE,
    created_at  TEXT NOT NULL,
    revoked_at  TEXT
) STRICT;

CREATE TABLE projects (
    id          TEXT PRIMARY KEY NOT NULL,
    name        TEXT NOT NULL,
    framework   TEXT NOT NULL,
    bundle_id   TEXT NOT NULL,
    manifest    TEXT NOT NULL,
    profile_ref TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL
) STRICT;

CREATE TABLE jobs (
    id               TEXT PRIMARY KEY NOT NULL,
    project_id       TEXT NOT NULL REFERENCES projects(id),
    client_id        TEXT NOT NULL REFERENCES clients(id),
    state            TEXT NOT NULL,
    version          TEXT NOT NULL,
    build_number     INTEGER,
    target           TEXT NOT NULL,
    config_json      TEXT NOT NULL,
    snapshot_hash    TEXT,
    idempotency_key  TEXT NOT NULL,
    request_hash     TEXT NOT NULL,
    cancel_requested INTEGER NOT NULL DEFAULT 0,
    next_seq         INTEGER NOT NULL DEFAULT 0,
    created_at       TEXT NOT NULL,
    queued_at        TEXT,
    started_at       TEXT,
    finished_at      TEXT,
    error_code       TEXT,
    error_message    TEXT,
    -- Database-enforced "one concurrent compilation": at most one row may hold
    -- a compile-slot state (NULLs are distinct in a UNIQUE index).
    compile_slot     INTEGER GENERATED ALWAYS AS (
        CASE WHEN state IN ('PREFLIGHT','PREPARING','BUILDING','PACKAGING','ARTIFACTS_READY')
             THEN 1 END
    ) VIRTUAL,
    UNIQUE (client_id, idempotency_key)
) STRICT;

CREATE UNIQUE INDEX jobs_one_compile_slot ON jobs(compile_slot);
CREATE INDEX jobs_queue_order ON jobs(state, queued_at);
CREATE INDEX jobs_project ON jobs(project_id);

CREATE TABLE reservations (
    team_id    TEXT NOT NULL,
    bundle_id  TEXT NOT NULL,
    platform   TEXT NOT NULL,
    version    TEXT NOT NULL,
    number     INTEGER NOT NULL CHECK (number > 0),
    job_id     TEXT NOT NULL REFERENCES jobs(id),
    created_at TEXT NOT NULL,
    PRIMARY KEY (team_id, bundle_id, platform, version, number)
) STRICT, WITHOUT ROWID;

CREATE INDEX reservations_scope ON reservations(team_id, bundle_id, platform);

CREATE TABLE events (
    job_id  TEXT NOT NULL REFERENCES jobs(id),
    seq     INTEGER NOT NULL,
    ts      TEXT NOT NULL,
    type    TEXT NOT NULL,
    stage   TEXT NOT NULL,
    level   TEXT NOT NULL,
    message TEXT NOT NULL,
    PRIMARY KEY (job_id, seq)
) STRICT, WITHOUT ROWID;

CREATE TABLE artifacts (
    id           TEXT PRIMARY KEY NOT NULL,
    job_id       TEXT NOT NULL REFERENCES jobs(id),
    kind         TEXT NOT NULL,
    name         TEXT NOT NULL,
    path         TEXT NOT NULL,
    sha256       TEXT NOT NULL,
    size         INTEGER NOT NULL,
    backup_state TEXT NOT NULL DEFAULT 'pending',
    created_at   TEXT NOT NULL
) STRICT;

CREATE INDEX artifacts_job ON artifacts(job_id);

CREATE TABLE audit_events (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    actor       TEXT NOT NULL,
    action      TEXT NOT NULL,
    resource_id TEXT,
    ts          TEXT NOT NULL,
    outcome     TEXT NOT NULL
) STRICT;
