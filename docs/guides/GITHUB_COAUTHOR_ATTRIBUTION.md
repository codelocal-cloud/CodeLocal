# GitHub App co-author attribution for CodeLocal

CodeLocal automatically adds its GitHub App bot as a co-author to commits created through the production Go Git tools.

## Built-in identity

- GitHub App: `CodeLocal AI`
- App slug: `codelocal-ai`
- Bot login: `codelocal-ai[bot]`
- Bot User ID: `366077135`
- Co-author email: `366077135+codelocal-ai[bot]@users.noreply.github.com`

The Bot User ID is different from the App registration ID (`6100845`). The numeric ID in the noreply address must be the bot user's ID.

## Default behavior

No manual Git configuration is required. CodeLocal adds this trailer to commits made through its `git_commit` tool, including Agent Task worktrees:

```text
Co-authored-by: CodeLocal AI <366077135+codelocal-ai[bot]@users.noreply.github.com>
```

- The human Git author and committer remain unchanged.
- Existing co-author trailers are preserved.
- The CodeLocal trailer is not duplicated.
- Normal Git credentials still authenticate `git push`; this attribution does not use an installation token, private key, or repository permission.
- Commits made outside CodeLocal's Git tools are not modified.

## Optional identity overrides

Most users should leave the defaults unchanged. To use a different co-author identity, configure Git globally:

```sh
git config --global codelocal.coAuthorName "CodeLocal AI"
git config --global codelocal.coAuthorEmail "YOUR_VERIFIED_GITHUB_EMAIL"
```

Repository-local values override global values. CodeLocal resolves values in this order:

1. Explicit CodeLocal workspace runtime configuration.
2. Git config for the target repository (local overrides global).
3. `CODELOCAL_GIT_COAUTHOR_NAME` and `CODELOCAL_GIT_COAUTHOR_EMAIL` environment variables.
4. The built-in CodeLocal AI GitHub App bot identity.

To inspect an override:

```sh
git config --show-origin --get codelocal.coAuthorName
git config --show-origin --get codelocal.coAuthorEmail
```

## Attribution versus Verified

The co-author avatar is separate from GitHub's `Verified` signature badge. CodeLocal does not fabricate a Verified state or change repository signing settings; existing Git signing configuration continues to apply.

## CLI status

This implementation targets the production Go Git tool path on `main`. The Rust rebuild on `beta` remains a separate migration and is not changed by this feature.
