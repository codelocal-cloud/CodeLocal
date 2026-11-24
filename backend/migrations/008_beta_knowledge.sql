-- Explicitly published, numeric-only beta knowledge snapshots.
BEGIN;
CREATE TABLE IF NOT EXISTS codelocal_beta_knowledge_snapshots (
 user_id TEXT NOT NULL,
 device_id TEXT NOT NULL,
 workspace_id TEXT NOT NULL,
 rust_files INTEGER NOT NULL CHECK (rust_files BETWEEN 0 AND 512),
 go_files INTEGER NOT NULL CHECK (go_files BETWEEN 0 AND 512),
 python_files INTEGER NOT NULL CHECK (python_files BETWEEN 0 AND 512),
 typescript_files INTEGER NOT NULL CHECK (typescript_files BETWEEN 0 AND 512),
 javascript_files INTEGER NOT NULL CHECK (javascript_files BETWEEN 0 AND 512),
 observations INTEGER NOT NULL CHECK (observations BETWEEN 0 AND 512),
 semantic_checks INTEGER NOT NULL CHECK (semantic_checks BETWEEN 0 AND observations),
 learned_checks INTEGER NOT NULL CHECK (learned_checks BETWEEN 0 AND semantic_checks),
 scan_truncated BOOLEAN NOT NULL,
 updated_at BIGINT NOT NULL,
 PRIMARY KEY(user_id,device_id,workspace_id),
 FOREIGN KEY(user_id,device_id,workspace_id) REFERENCES codelocal_workspaces(user_id,device_id,workspace_id) ON DELETE CASCADE,
 CHECK (rust_files + go_files + python_files + typescript_files + javascript_files <= 512)
);
COMMIT;
