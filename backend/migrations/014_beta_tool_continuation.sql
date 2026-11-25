-- A consumed tool result may be shared once, after separate exact consent.
BEGIN;
ALTER TABLE codelocal_beta_tool_approvals
 ADD COLUMN IF NOT EXISTS continuation_claimed_at BIGINT,
 ADD COLUMN IF NOT EXISTS continuation_digest TEXT CHECK(continuation_digest ~ '^[0-9a-f]{64}$');
ALTER TABLE codelocal_beta_tool_approvals DROP CONSTRAINT IF EXISTS beta_tool_continuation_check;
ALTER TABLE codelocal_beta_tool_approvals ADD CONSTRAINT beta_tool_continuation_check
 CHECK((continuation_claimed_at IS NULL AND continuation_digest IS NULL) OR
 (state='consumed' AND continuation_claimed_at IS NOT NULL AND continuation_digest IS NOT NULL));
COMMIT;
