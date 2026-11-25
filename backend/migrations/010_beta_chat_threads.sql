-- Isolated beta conversation storage; no legacy production data migration.
BEGIN;
CREATE TABLE IF NOT EXISTS codelocal_beta_chat_threads (
 user_id TEXT NOT NULL REFERENCES codelocal_users(id) ON DELETE CASCADE,
 id TEXT NOT NULL CHECK (id ~ '^[0-9a-f]{32}$'),
 title TEXT NOT NULL CHECK (octet_length(title) BETWEEN 1 AND 240),
 model TEXT NOT NULL CHECK (octet_length(model) BETWEEN 1 AND 217),
 endpoint_binding TEXT NOT NULL CHECK (endpoint_binding ~ '^[0-9a-f]{64}$'),
 created_at BIGINT NOT NULL,
 updated_at BIGINT NOT NULL,
 revision BIGINT NOT NULL DEFAULT 0 CHECK (revision >= 0),
 active_request TEXT CHECK (active_request ~ '^[0-9a-f]{64}$'),
 active_until BIGINT NOT NULL DEFAULT 0,
 CHECK ((active_request IS NULL AND active_until=0) OR (active_request IS NOT NULL AND active_until>0)),
 PRIMARY KEY(user_id,id)
);
CREATE INDEX IF NOT EXISTS idx_beta_threads_updated ON codelocal_beta_chat_threads(user_id,updated_at DESC,id);
CREATE TABLE IF NOT EXISTS codelocal_beta_chat_turns (
 user_id TEXT NOT NULL,
 thread_id TEXT NOT NULL,
 request_id TEXT NOT NULL CHECK (request_id ~ '^[0-9a-f]{64}$'),
 sequence BIGINT NOT NULL CHECK (sequence > 0),
 user_text TEXT NOT NULL CHECK (octet_length(user_text) BETWEEN 1 AND 8192),
 assistant_text TEXT NOT NULL CHECK (octet_length(assistant_text) BETWEEN 1 AND 131072),
 truncated BOOLEAN NOT NULL DEFAULT false,
 created_at BIGINT NOT NULL,
 PRIMARY KEY(user_id,thread_id,sequence),
 UNIQUE(user_id,request_id),
 FOREIGN KEY(user_id,thread_id) REFERENCES codelocal_beta_chat_threads(user_id,id) ON DELETE CASCADE
);
-- Keep attempt identities independent of thread deletion/clear.
CREATE TABLE IF NOT EXISTS codelocal_beta_chat_attempts (
 user_id TEXT NOT NULL REFERENCES codelocal_users(id) ON DELETE CASCADE,
 request_id TEXT NOT NULL CHECK (request_id ~ '^[0-9a-f]{64}$'),
 created_at BIGINT NOT NULL,
 PRIMARY KEY(user_id,request_id)
);
COMMIT;
