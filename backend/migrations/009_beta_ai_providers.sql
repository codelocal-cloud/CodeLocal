-- Beta-only user-owned BYOK settings and authenticated encryption envelopes.
BEGIN;
CREATE TABLE IF NOT EXISTS codelocal_beta_ai_providers (
 user_id TEXT NOT NULL REFERENCES codelocal_users(id) ON DELETE CASCADE,
 id TEXT NOT NULL CHECK (id ~ '^[0-9a-f]{32}$'),
 settings JSONB NOT NULL CHECK (jsonb_typeof(settings)='object' AND octet_length(settings::text)<=16384),
 nonce BYTEA NOT NULL CHECK (octet_length(nonce)=12),
 ciphertext BYTEA NOT NULL CHECK (octet_length(ciphertext) BETWEEN 17 AND 4112),
 key_id TEXT NOT NULL CHECK (key_id ~ '^[0-9a-f]{64}$'),
 last_test_status TEXT NOT NULL DEFAULT '' CHECK (last_test_status IN ('','ok','error')),
 last_test_message TEXT NOT NULL DEFAULT '' CHECK (octet_length(last_test_message)<=256),
 created_at BIGINT NOT NULL,
 updated_at BIGINT NOT NULL,
 PRIMARY KEY(user_id,id)
);
COMMIT;
