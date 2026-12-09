# GitHub co-author attribution in CodeLocal CLI

CodeLocal Rust beta's local MCP server exposes four narrowly scoped Git tools:

- `codelocal_git_status`: reports the current branch and staged/unstaged/untracked counts without returning file paths
- `codelocal_git_stage`: stages only explicitly named workspace-relative paths
- `codelocal_git_commit`: commits already-staged changes and automatically adds one CodeLocal co-author trailer
- `codelocal_git_push`: pushes a named local branch to an already-configured remote

## Commit identity

Every commit created through `codelocal_git_commit` includes:

```text
Co-authored-by: CodeLocal AI <366077135+codelocal-ai[bot]@users.noreply.github.com>
```

CodeLocal does not change `user.name`, `user.email`, author identity, committer identity, signing configuration, or repository Git config. Existing co-author trailers are preserved, and the CodeLocal trailer is not duplicated.

No per-user or per-repository Git configuration is required. The co-author identity is a product default.

## GitHub avatar

The trailer uses the CodeLocal GitHub App bot account, `codelocal-ai[bot]`, with GitHub user ID `366077135` (not the App registration ID). No mailbox verification or Git user identity change is needed for this built-in bot address. The trailer only affects co-author attribution; GitHub's **Verified** badge still depends on the commit signature.

CodeLocal preserves other co-authors and replaces the former CodeLocal address and any duplicate CodeLocal entries in the trailer block. Commits made outside the CodeLocal Git tool are not rewritten.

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
