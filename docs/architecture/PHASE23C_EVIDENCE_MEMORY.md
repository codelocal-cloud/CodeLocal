# Phase 23C.1 — Evidence-bound source memory (local beta)

Manual CLI commands:

- `codelocal brain-remember <workspace-id> <file> <symbol> <line>` records an exact visible lexical declaration candidate, only if independently found in a fresh bounded scan.
- `codelocal brain-memories <workspace-id> [limit]` returns currently revalidated observations (1–32, default 8).
- `codelocal brain-forget <workspace-id> <memory-id>` removes one record within the current grant scope.
- `codelocal brain-memory-clear-all` explicitly purges this fixed beta memory file, including old/revoked scopes. It does not clear the manifest or lexical cache.

Observations contain relative path, symbol, lexical kind, line, SHA-256 of actual source bytes and recording time. No arbitrary prose, raw source, confidence flags or claimed task outcomes are accepted. Scope binds workspace ID, canonical root and grant timestamp. Revalidation bypasses the optional index cache, rewalks current ignore rules, and hides any record absent from the bounded scan or whose evidence/hash changed. Unavailable counts do not establish deletion. Exact duplicate recording is idempotent. Stale observations remain stored until forgotten or purged. No separate branch identity; changed source hash invalidates observations, not branch name alone.

Private Unix-only state `brain-memory-v1.json`: up to 512 records across scopes and 1 MiB, atomic 0600 writes, exclusive no-follow lock, bounded lock wait, validation of record identity and structure, fail-closed corrupt/linked state. No automatic eviction. Local user state is trusted, not cryptographically signed or encrypted. Explicit purge may remove corrupt state; it never follows the fixed file's symlink. Revoke blocks later reads; old records require purge if no longer accessible.

Optional `codelocal mcp --semantic` exposes `codelocal_brain_memories` for reads only, with current grant, exact human approval, input limit and one-use ticket. Default catalog remains eight; opt-in catalog twelve. No MCP mutation, remote exposure, autonomous promotion or cloud persistence.

Tests cover evidence existence, exact line, duplicate recording, scope isolation, stale/ignored source, revoked grant, purge, private permissions, corrupt/symlink state and approved MCP reads with stale suppression. This is a foundation for CORE-11, not complete Verified Experience: lexical observation is not compiler proof; verified task/workflow/failure-recovery receipts, security/regression gates, learned skills, repository/branch identity and cloud synchronization still require implementation.
