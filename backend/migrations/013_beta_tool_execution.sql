-- Previously decision-only tickets remain non-executable.
BEGIN;
ALTER TABLE codelocal_beta_tool_approvals
 ADD COLUMN IF NOT EXISTS execution_intent BOOLEAN NOT NULL DEFAULT false,
 ADD COLUMN IF NOT EXISTS result TEXT CHECK(octet_length(result)<=32768);
ALTER TABLE codelocal_beta_tool_approvals DROP CONSTRAINT IF EXISTS codelocal_beta_tool_approvals_state_check;
ALTER TABLE codelocal_beta_tool_approvals ADD CONSTRAINT codelocal_beta_tool_approvals_state_check
 CHECK(state IN ('pending','approved','denied','revoked','consumed'));
ALTER TABLE codelocal_beta_tool_approvals DROP CONSTRAINT IF EXISTS beta_tool_result_check;
ALTER TABLE codelocal_beta_tool_approvals ADD CONSTRAINT beta_tool_result_check
 CHECK((state='consumed' AND execution_intent AND result IS NOT NULL) OR (state<>'consumed' AND result IS NULL));
COMMIT;
