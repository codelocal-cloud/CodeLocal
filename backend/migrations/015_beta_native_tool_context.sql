-- Optional explicit native preview context, retained with short-lived ticket.
BEGIN;
ALTER TABLE codelocal_beta_tool_approvals
 ADD COLUMN IF NOT EXISTS native_context TEXT CHECK(octet_length(native_context) BETWEEN 1 AND 24576);
COMMIT;
