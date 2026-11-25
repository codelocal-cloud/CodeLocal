-- Explicitly published historical aggregate status; no executable plan.
BEGIN;
CREATE TABLE IF NOT EXISTS codelocal_beta_agent_snapshots(
 user_id TEXT NOT NULL,
 device_id TEXT NOT NULL,
 workspace_id TEXT NOT NULL,
 credential_id TEXT NOT NULL,
 snapshot TEXT NOT NULL CHECK(octet_length(snapshot) BETWEEN 1 AND 2048),
 updated_at BIGINT NOT NULL,
 PRIMARY KEY(user_id,device_id,workspace_id),
 FOREIGN KEY(user_id,device_id,workspace_id) REFERENCES codelocal_workspaces(user_id,device_id,workspace_id) ON DELETE CASCADE
);
COMMIT;
