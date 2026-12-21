-- Source snapshots received from clients (M1). The archive itself lives in
-- `incoming/<job>.tar.zst`; this row records the verified identity.
CREATE TABLE snapshots (
    job_id     TEXT PRIMARY KEY NOT NULL REFERENCES jobs(id),
    sha256     TEXT NOT NULL,
    size       INTEGER NOT NULL,
    created_at TEXT NOT NULL
) STRICT;
