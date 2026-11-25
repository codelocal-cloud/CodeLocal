-- Preserve historical deduplication IDs; older unresolved attempts stay unscoped.
BEGIN;
ALTER TABLE codelocal_beta_chat_attempts
 ADD COLUMN IF NOT EXISTS thread_id TEXT CHECK (thread_id ~ '^[0-9a-f]{32}$');
UPDATE codelocal_beta_chat_attempts a SET thread_id=t.thread_id
 FROM codelocal_beta_chat_turns t
 WHERE a.user_id=t.user_id AND a.request_id=t.request_id AND a.thread_id IS NULL;
UPDATE codelocal_beta_chat_attempts a SET thread_id=t.id
 FROM codelocal_beta_chat_threads t
 WHERE a.user_id=t.user_id AND a.request_id=t.active_request AND a.thread_id IS NULL;
COMMIT;
