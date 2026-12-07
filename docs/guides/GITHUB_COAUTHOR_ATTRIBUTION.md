# GitHub co-author attribution in CodeLocal CLI

CodeLocal Rust beta's local MCP server exposes four narrowly scoped Git tools:

- `codelocal_git_status`: reports the current branch and staged/unstaged/untracked counts without returning file paths
- `codelocal_git_stage`: stages only explicitly named workspace-relative paths
- `codelocal_git_commit`: commits already-staged changes and automatically adds one CodeLocal co-author trailer
- `codelocal_git_push`: pushes a named local branch to an already-configured remote

## Commit identity

Every commit created through `codelocal_git_commit` includes:

```text
Co-authored-by: CodeLocal AI <noreply@codelocal.cloud>
```

CodeLocal does not change `user.name`, `user.email`, author identity, committer identity, signing configuration, or repository Git config. Existing co-author trailers are preserved, and the CodeLocal trailer is not duplicated.

No per-user or per-repository Git configuration is required. The co-author identity is a product default.

## One-time GitHub account setup for the avatar

GitHub renders a co-author avatar only when the trailer email is associated with a GitHub user account. The CodeLocal organization must:

1. Create or designate a dedicated GitHub user named `CodeLocal AI`.
2. Set that account's avatar to the CodeLocal logo.
3. Add and verify `noreply@codelocal.cloud` on that account.

The email must be reachable for GitHub's verification step. If the organization uses a different verified email for the bot account, update `CODELOCAL_COAUTHOR_EMAIL` in `cli/src/localfs/git.rs` to that exact address before releasing the CLI.

The co-author trailer creates attribution; it does not create a GitHub account or avatar by itself. GitHub's **Verified** commit badge is separate and requires commit signing configured for the signing identity.

## Approval and safety

Git stage, commit, and push requests require an exact, one-use local human approval. Review requests with:

```sh
codelocal approvals
codelocal approvals approve <approval-id>
codelocal approvals deny <approval-id>
```

- Staging requires explicit paths; parent traversal, credentials, runtime state, and sensitive files are rejected.
- Commit requires staged changes and an explicit `expectedPaths` list that exactly matches the staged path set; this list is included in the approval request.
- Push is limited to one configured HTTPS/SSH destination and an existing local branch; the sanitized destination is pinned into the approval request. Custom transports, embedded URL credentials, and local remotes outside the workspace are blocked. Force push is not exposed.
- Push does not modify commit messages; it uploads the already-attributed commit.
- The human's existing Git author and committer remain unchanged.

These tools are part of the local Rust beta MCP server. They do not enable remote terminal execution or alter production `main`.
