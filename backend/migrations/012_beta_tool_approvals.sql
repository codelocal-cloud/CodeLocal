-- Short-lived, session-bound tool decisions. No execution capability.
BEGIN;
CREATE TABLE IF NOT EXISTS codelocal_beta_tool_approvals (
 user_id TEXT NOT NULL REFERENCES codelocal_users(id) ON DELETE CASCADE,
 id TEXT NOT NULL CHECK(id ~ '^[0-9a-f]{32}$'),
 session_binding TEXT NOT NULL CHECK(session_binding ~ '^[0-9a-f]{64}$'),
 request_id TEXT NOT NULL CHECK(request_id ~ '^[0-9a-f]{64}$'),
 proposal TEXT NOT NULL CHECK(octet_length(proposal) BETWEEN 1 AND 4096),
 digest TEXT NOT NULL CHECK(digest ~ '^[0-9a-f]{64}$'),
 model TEXT NOT NULL CHECK(octet_length(model) BETWEEN 1 AND 217),
 endpoint_binding TEXT NOT NULL CHECK(endpoint_binding ~ '^[0-9a-f]{64}$'),
 target_binding TEXT NOT NULL CHECK(target_binding ~ '^[0-9a-f]{64}$'),
 state TEXT NOT NULL CHECK(state IN ('pending','approved','denied','revoked')),
 created_at BIGINT NOT NULL,
 expires_at BIGINT NOT NULL CHECK(expires_at>created_at),
 PRIMARY KEY(user_id,id),
 UNIQUE(user_id,request_id)
);
CREATE INDEX IF NOT EXISTS idx_beta_tool_approval_expiry ON codelocal_beta_tool_approvals(user_id,expires_at);
COMMIT;
