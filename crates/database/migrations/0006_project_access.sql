-- Per-project authorization: which client may see and build which project. Access is
-- granted by registering a project nobody holds yet, or by the operator on the worker
-- (`jbb-agent access grant`).
CREATE TABLE project_access (
    project_id TEXT NOT NULL REFERENCES projects(id),
    client_id  TEXT NOT NULL REFERENCES clients(id),
    granted_at TEXT NOT NULL,
    PRIMARY KEY (project_id, client_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX project_access_client ON project_access(client_id);

-- Current users keep their access: everyone who created a job for a project or registered it.
INSERT INTO project_access (project_id, client_id, granted_at)
SELECT project_id, client_id, MIN(ts)
FROM (
    SELECT project_id, client_id, created_at AS ts FROM jobs
    UNION ALL
    SELECT resource_id, actor, ts FROM audit_events WHERE action = 'project.register' AND outcome = 'ok'
)
WHERE project_id IN (SELECT id FROM projects) AND client_id IN (SELECT id FROM clients)
GROUP BY project_id, client_id;
