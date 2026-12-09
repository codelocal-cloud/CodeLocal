//! Local Git operations are confined to an explicitly granted root checkout.
//! Mutating operations are only reachable through the one-use MCP approval gate.
use super::{LocalReadError, LocalReader, bounded_bytes, open_beneath, validated_segments};
use crate::workspace::Registry;
use serde::Serialize;
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    io::ErrorKind,
    path::Path,
    process::{Command, Output},
};

const HEAD_CAP: u64 = 1024;
const PACKED_CAP: u64 = 1024 * 1024;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitRevision {
    workspace_id: String,
    repository: &'static str,
    state: &'static str,
    branch: Option<String>,
    commit: Option<String>,
    coverage: &'static str,
}

fn object_id(raw: &str) -> bool {
    matches!(raw.len(), 40 | 64)
        && raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && !raw.bytes().all(|b| b == b'0')
}

fn branch_name(reference: &str) -> Option<&str> {
    let branch = reference.strip_prefix("refs/heads/")?;
    if branch.is_empty()
        || branch.len() > 512
        || branch.contains("..")
        || branch.contains("@{")
        || branch.ends_with('.')
        || branch.bytes().any(|b| {
            b <= 32 || b == 127 || matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
        })
        || branch
            .split('/')
            .any(|p| p.is_empty() || p.starts_with('.') || p.ends_with(".lock") || p.len() > 255)
    {
        return None;
    }
    Some(branch)
}
fn read(root: &Path, segments: &[String], cap: u64) -> Result<Option<String>, String> {
    let file = match open_beneath(root, segments) {
        Ok(f) => f,
        Err(LocalReadError::Io(e)) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Git metadata path unavailable or unsafe".into()),
    };
    let m = file.metadata().map_err(|_| "Git metadata unavailable")?;
    if !m.is_file() {
        return Err("Git metadata must be a regular file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if m.nlink() != 1 {
            return Err("linked Git metadata refused".into());
        }
    }
    let bytes =
        bounded_bytes(file, m.len(), cap).map_err(|_| "Git metadata exceeds bounded read")?;
    if bytes.contains(&0) {
        return Err("invalid Git metadata".into());
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| "Git metadata must be UTF-8".into())
}
fn packed_ref(text: &str, reference: &str) -> Result<Option<String>, String> {
    let mut found = None;
    for line in text.lines() {
        if line.starts_with('#') || line.starts_with('^') || line.is_empty() {
            continue;
        }
        let (oid, name) = line.split_once(' ').ok_or("malformed packed Git refs")?;
        if !object_id(oid) || name.is_empty() {
            return Err("malformed packed Git refs".into());
        }
        if name == reference {
            if found.is_some() {
                return Err("duplicate packed Git ref".into());
            }
            found = Some(oid.to_owned());
        }
    }
    Ok(found)
}
fn head(root: &Path) -> Result<Option<String>, String> {
    read(root, &[".git".into(), "HEAD".into()], HEAD_CAP)
}
fn current_grant(reader: &LocalReader) -> bool {
    LocalReader::from_registry(
        &Registry::new(&reader.index_state_dir),
        &reader.workspace_id,
    )
    .is_ok_and(|r| r.root == reader.root && r.grant_at == reader.grant_at)
}
impl LocalReader {
    /// Only inspect a root checkout with an ordinary .git directory. This
    /// does not verify that the named object exists or that the tree is clean.
    pub fn git_revision(&self) -> Result<GitRevision, String> {
        #[cfg(not(unix))]
        return Err("secure Git metadata inspection is currently Unix-only".into());
        #[cfg(unix)]
        {
            if !current_grant(self) {
                return Err("workspace grant changed".into());
            }
            let git = self.root.join(".git");
            match std::fs::symlink_metadata(&git) {
                Ok(m) if m.is_dir() && !m.file_type().is_symlink() => (),
                Ok(_) => {
                    return Err(
                        "linked worktrees, symlinked or external Git directories are unsupported"
                            .into(),
                    );
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return Err("no root Git checkout in granted workspace".into());
                }
                Err(_) => return Err("Git directory unavailable".into()),
            }
            let raw = head(&self.root)?.ok_or("Git HEAD missing")?;
            let value = raw.strip_suffix('\n').unwrap_or(&raw);
            let value = value.strip_suffix('\r').unwrap_or(value);
            let (state, branch, commit) = if let Some(reference) = value.strip_prefix("ref: ") {
                let branch =
                    branch_name(reference).ok_or("unsupported or malformed Git HEAD reference")?;
                let mut parts = vec![".git".to_owned()];
                parts.extend(reference.split('/').map(str::to_owned));
                let oid = match read(&self.root, &parts, HEAD_CAP)? {
                    Some(oid) => {
                        let oid = oid.trim_end_matches(['\r', '\n']);
                        if !object_id(oid) {
                            return Err("malformed loose Git ref".into());
                        }
                        Some(oid.to_owned())
                    }
                    None => match read(
                        &self.root,
                        &[".git".into(), "packed-refs".into()],
                        PACKED_CAP,
                    )? {
                        Some(text) => packed_ref(&text, reference)?,
                        None => None,
                    },
                };
                (
                    if oid.is_some() {
                        "symbolic_head"
                    } else {
                        "unresolved_head"
                    },
                    Some(branch.to_owned()),
                    oid,
                )
            } else if object_id(value) {
                ("detached_head", None, Some(value.to_owned()))
            } else {
                return Err("malformed Git HEAD".into());
            };
            if head(&self.root)?.as_deref() != Some(raw.as_str()) || !current_grant(self) {
                return Err("Git HEAD or workspace authorization changed during inspection".into());
            }
            Ok(GitRevision {
                workspace_id: self.workspace_id.clone(),
                repository: ".",
                state,
                branch,
                commit,
                coverage: "head_ref_only_not_object_verified",
            })
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitStatus {
    workspace_id: String,
    branch: Option<String>,
    staged_files: usize,
    unstaged_files: usize,
    untracked_files: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitStageResult {
    staged_files: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitResult {
    commit: String,
    branch: Option<String>,
    co_author_name: &'static str,
    co_author_email: &'static str,
    co_author_added: bool,
    co_author_present: bool,
    warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GitPushResult {
    remote: String,
    branch: String,
    destination: String,
    pushed: bool,
}

const MAX_GIT_PATHS: usize = 100;
const MAX_STAGED_PATH_BYTES: usize = 256 * 1024;
const MAX_COMMIT_MESSAGE_BYTES: usize = 5000;
const CODELOCAL_COAUTHOR_NAME: &str = "CodeLocal AI";
const CODELOCAL_COAUTHOR_EMAIL: &str = "366077135+codelocal-ai[bot]@users.noreply.github.com";
const LEGACY_COAUTHOR_EMAIL: &str = "noreply@codelocal.cloud";

fn ensure_root_checkout(reader: &LocalReader) -> Result<(), String> {
    #[cfg(not(unix))]
    {
        let _ = reader;
        return Err("mutating Git operations currently require a Unix root checkout".into());
    }
    #[cfg(unix)]
    {
        if !current_grant(reader) {
            return Err("workspace grant changed".into());
        }
        let git = reader.root.join(".git");
        match std::fs::symlink_metadata(&git) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => Ok(()),
            Ok(_) => Err(
                "linked worktrees, symlinked or external Git directories are unsupported".into(),
            ),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Err("no root Git checkout in granted workspace".into())
            }
            Err(_) => Err("Git directory unavailable".into()),
        }
    }
}

fn git_success(output: Output, operation: &str) -> Result<Output, String> {
    if output.status.success() {
        Ok(output)
    } else {
        Err(format!(
            "Git {operation} failed (exit code {}); command output was suppressed to avoid exposing credentials",
            output.status.code().unwrap_or(-1)
        ))
    }
}

fn safe_push_destination(raw: &str, workspace_root: &Path) -> Result<String, String> {
    if raw.is_empty()
        || raw.len() > 2048
        || raw.chars().any(char::is_control)
        || raw.contains('?')
        || raw.contains('#')
    {
        return Err("Git push remote has an invalid or unbounded destination".into());
    }
    if let Some(rest) = raw.strip_prefix("https://") {
        let (authority, path) = rest
            .split_once('/')
            .ok_or("HTTPS Git remote must include a repository path")?;
        if authority.is_empty() || authority.contains('@') || path.trim_matches('/').is_empty() {
            return Err(
                "HTTPS Git remote must not embed credentials and must include a repository path"
                    .into(),
            );
        }
        return Ok(raw.to_owned());
    }
    if let Some(rest) = raw.strip_prefix("ssh://") {
        let (authority, path) = rest
            .split_once('/')
            .ok_or("SSH Git remote must include a repository path")?;
        let host = match authority.split_once('@') {
            Some(("git", host)) => host,
            Some(_) => return Err(
                "SSH Git remote must use the standard git user; embedded credentials are blocked"
                    .into(),
            ),
            None => authority,
        };
        if host.is_empty() || host.contains('@') || path.trim_matches('/').is_empty() {
            return Err("SSH Git remote has an invalid host or repository path".into());
        }
        return Ok(raw.to_owned());
    }
    if raw.starts_with("git@") {
        let (user_host, path) = raw
            .split_once(':')
            .ok_or("SCP-style Git remote must include host:path")?;
        let (user, host) = user_host
            .split_once('@')
            .ok_or("SCP-style Git remote must include a host")?;
        if user != "git" || host.is_empty() || path.is_empty() || path.starts_with('/') {
            return Err("SCP-style Git remote must use git@host:repository".into());
        }
        return Ok(raw.to_owned());
    }
    if let Some(path) = raw.strip_prefix("file://") {
        let destination = Path::new(path)
            .canonicalize()
            .map_err(|_| "local Git remote path does not exist".to_string())?;
        let workspace_root = workspace_root
            .canonicalize()
            .map_err(|_| "granted workspace root is unavailable".to_string())?;
        if destination.starts_with(workspace_root) {
            return Ok(format!("file://{}", destination.display()));
        }
        return Err("local Git remotes are allowed only inside the granted workspace".into());
    }
    Err("Git push supports HTTPS/SSH remotes only; custom transports and arbitrary local paths are blocked".into())
}

fn trailer_parts(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once(':')?;
    let key = key.trim();
    let value = value.trim();
    if key.is_empty()
        || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || value.is_empty()
    {
        return None;
    }
    Some((key, value))
}

fn trailer_block_start(lines: &[&str]) -> Option<usize> {
    let start = lines.iter().rposition(|line| line.trim().is_empty())? + 1;
    (start > 1
        && start < lines.len()
        && lines[start..]
            .iter()
            .all(|line| trailer_parts(line).is_some()))
    .then_some(start)
}

fn code_local_trailer_email(line: &str) -> Option<&str> {
    let (key, value) = trailer_parts(line)?;
    if !key.eq_ignore_ascii_case("co-authored-by") {
        return None;
    }
    let (name, email) = value.strip_suffix('>')?.rsplit_once('<')?;
    (!name.trim().is_empty()).then_some(email)
}

fn has_code_local_trailer(message: &str) -> bool {
    let lines: Vec<_> = message.trim_end().lines().collect();
    trailer_block_start(&lines).is_some_and(|start| {
        lines[start..]
            .iter()
            .filter_map(|line| code_local_trailer_email(line))
            .filter(|email| email.eq_ignore_ascii_case(CODELOCAL_COAUTHOR_EMAIL))
            .count()
            == 1
    })
}

fn with_code_local_trailer(message: &str) -> (String, bool) {
    let body = message.trim_end();
    let lines: Vec<_> = body.lines().collect();
    let trailer = format!(
        "Co-authored-by: {} <{}>",
        CODELOCAL_COAUTHOR_NAME, CODELOCAL_COAUTHOR_EMAIL
    );
    let prepared = match trailer_block_start(&lines) {
        Some(start) => {
            let mut updated = lines[..start].to_vec();
            updated.extend(lines[start..].iter().copied().filter(|line| {
                !code_local_trailer_email(line).is_some_and(|email| {
                    email.eq_ignore_ascii_case(CODELOCAL_COAUTHOR_EMAIL)
                        || email.eq_ignore_ascii_case(LEGACY_COAUTHOR_EMAIL)
                })
            }));
            updated.push(&trailer);
            updated.join("\n")
        }
        None => format!("{body}\n\n{trailer}"),
    };
    let changed = prepared != body;
    (prepared, changed)
}

impl LocalReader {
    fn run_git<I, S>(&self, args: I) -> Result<Output, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        ensure_root_checkout(self)?;
        let output = Command::new("git")
            .args(args)
            .current_dir(&self.root)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat")
            .env("PAGER", "cat")
            .output()
            .map_err(|_| "Git executable unavailable".to_string())?;
        if !current_grant(self) {
            return Err("workspace grant changed during Git operation".into());
        }
        Ok(output)
    }

    fn run_git_checked<I, S>(&self, args: I, operation: &str) -> Result<Output, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        git_success(self.run_git(args)?, operation)
    }

    fn current_branch(&self) -> Result<String, String> {
        let output = self.run_git_checked(["branch", "--show-current"], "branch inspection")?;
        let branch = String::from_utf8(output.stdout)
            .map_err(|_| "Git branch name is not UTF-8".to_string())?
            .trim()
            .to_owned();
        if branch_name(&format!("refs/heads/{branch}")).is_none() {
            return Err("Git checkout is detached or has an unsupported branch name".into());
        }
        Ok(branch)
    }

    pub fn validate_git_paths(paths: &[String]) -> Result<Vec<String>, String> {
        if paths.is_empty() || paths.len() > MAX_GIT_PATHS {
            return Err(format!(
                "Git path list must contain 1 to {MAX_GIT_PATHS} paths"
            ));
        }
        let mut normalized = BTreeSet::new();
        for path in paths {
            let segments = validated_segments(path).map_err(|_| {
                "Git paths must stay inside the workspace and exclude credentials/runtime files"
                    .to_string()
            })?;
            normalized.insert(segments.join("/"));
        }
        Ok(normalized.into_iter().collect())
    }

    pub fn validate_git_commit_message(message: &str) -> Result<(), String> {
        if message.trim().is_empty()
            || message.len() > MAX_COMMIT_MESSAGE_BYTES
            || message.contains('\0')
        {
            return Err(format!(
                "Git commit message must contain 1 to {MAX_COMMIT_MESSAGE_BYTES} bytes and no NUL characters"
            ));
        }
        Ok(())
    }

    fn staged_paths(&self) -> Result<Vec<String>, String> {
        let output = self.run_git_checked(
            ["diff", "--cached", "--name-only", "-z"],
            "staged-path inspection",
        )?;
        if output.stdout.len() > MAX_STAGED_PATH_BYTES {
            return Err("staged path list exceeds the bounded Git inspection limit".into());
        }
        let mut paths = BTreeSet::new();
        for raw in output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
        {
            let path = std::str::from_utf8(raw)
                .map_err(|_| "staged Git path is not UTF-8; refusing to commit".to_string())?;
            let segments = validated_segments(path).map_err(|_| {
                "staged changes include a credential, runtime or unsafe path; refusing to commit"
                    .to_string()
            })?;
            paths.insert(segments.join("/"));
        }
        Ok(paths.into_iter().collect())
    }

    pub fn git_status(&self) -> Result<GitStatus, String> {
        let output = self.run_git_checked(
            [
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--no-renames",
            ],
            "status",
        )?;
        let mut staged_files = 0;
        let mut unstaged_files = 0;
        let mut untracked_files = 0;
        for record in output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|part| part.len() >= 3)
        {
            let x = record[0];
            let y = record[1];
            if x == b'?' && y == b'?' {
                untracked_files += 1;
            } else {
                staged_files += usize::from(x != b' ');
                unstaged_files += usize::from(y != b' ');
            }
        }
        let branch = self.current_branch().ok();
        Ok(GitStatus {
            workspace_id: self.workspace_id.clone(),
            branch,
            staged_files,
            unstaged_files,
            untracked_files,
        })
    }

    pub fn git_stage(&self, paths: &[String]) -> Result<GitStageResult, String> {
        let paths = Self::validate_git_paths(paths)?;
        let mut args = vec!["add".to_owned(), "--all".to_owned(), "--".to_owned()];
        args.extend(paths.iter().map(|path| format!(":(literal){path}")));
        self.run_git_checked(args.iter().map(String::as_str), "stage")?;
        let status = self.git_status()?;
        Ok(GitStageResult {
            staged_files: status.staged_files,
        })
    }

    pub fn git_commit(
        &self,
        message: &str,
        expected_paths: &[String],
    ) -> Result<GitCommitResult, String> {
        Self::validate_git_commit_message(message)?;
        let staged = self.staged_paths()?;
        if staged.is_empty() {
            return Err("no staged changes to commit".into());
        }
        let expected = Self::validate_git_paths(expected_paths)?;
        if expected.into_iter().collect::<BTreeSet<_>>()
            != staged.into_iter().collect::<BTreeSet<_>>()
        {
            return Err(
                "staged path set does not exactly match expectedPaths; nothing committed".into(),
            );
        }
        let (commit_message, co_author_added) = with_code_local_trailer(message);
        self.run_git_checked(["commit", "--message", commit_message.as_str()], "commit")?;
        let sha = String::from_utf8(
            self.run_git_checked(["rev-parse", "HEAD"], "commit verification")?
                .stdout,
        )
        .map_err(|_| "Git commit ID is not UTF-8".to_string())?
        .trim()
        .to_owned();
        if !object_id(&sha) {
            return Err("Git returned an invalid commit ID after commit".into());
        }
        let committed_message = String::from_utf8(
            self.run_git_checked(
                ["show", "-s", "--format=%B", "HEAD"],
                "commit message verification",
            )?
            .stdout,
        )
        .map_err(|_| "committed Git message is not UTF-8".to_string())?;
        let co_author_present = has_code_local_trailer(&committed_message);
        Ok(GitCommitResult {
            commit: sha,
            branch: self.current_branch().ok(),
            co_author_name: CODELOCAL_COAUTHOR_NAME,
            co_author_email: CODELOCAL_COAUTHOR_EMAIL,
            co_author_added,
            co_author_present,
            warning: (!co_author_present).then(|| {
                "commit was created, but its final trailer block does not contain exactly one configured CodeLocal co-author"
                    .to_string()
            }),
        })
    }

    pub fn resolve_push_target(
        &self,
        remote: Option<&str>,
        branch: Option<&str>,
    ) -> Result<(String, String, String), String> {
        let remote = remote.unwrap_or("origin");
        if remote.is_empty()
            || remote.len() > 128
            || remote.starts_with('-')
            || remote
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err("invalid Git remote name".into());
        }
        let remotes = self.run_git_checked(["remote"], "remote inspection")?;
        let remotes = String::from_utf8(remotes.stdout)
            .map_err(|_| "Git remote name is not UTF-8".to_string())?;
        if !remotes.lines().any(|candidate| candidate == remote) {
            return Err("requested Git remote is not configured in this workspace".into());
        }
        let destinations = self.run_git_checked(
            ["remote", "get-url", "--push", "--all", remote],
            "push destination inspection",
        )?;
        let destinations = String::from_utf8(destinations.stdout)
            .map_err(|_| "Git push destination is not UTF-8".to_string())?;
        let destinations = destinations.lines().collect::<Vec<_>>();
        if destinations.len() != 1 {
            return Err("Git remote must resolve to exactly one push destination".into());
        }
        let destination = safe_push_destination(destinations[0], &self.root)?;
        let branch = match branch {
            Some(value) => value.to_owned(),
            None => self.current_branch()?,
        };
        if branch_name(&format!("refs/heads/{branch}")).is_none() {
            return Err("invalid Git branch name".into());
        }
        let reference = format!("refs/heads/{branch}");
        let exists = self.run_git(["show-ref", "--verify", "--quiet", reference.as_str()])?;
        if !exists.status.success() {
            return Err("requested local Git branch does not exist".into());
        }
        Ok((remote.to_owned(), branch, destination))
    }

    pub fn git_push(
        &self,
        remote: &str,
        branch: &str,
        approved_destination: &str,
    ) -> Result<GitPushResult, String> {
        let (remote, branch, destination) = self.resolve_push_target(Some(remote), Some(branch))?;
        if destination != approved_destination {
            return Err("Git push destination changed after human approval".into());
        }
        self.run_git_checked(
            ["push", "--porcelain", remote.as_str(), branch.as_str()],
            "push",
        )?;
        Ok(GitPushResult {
            remote,
            branch,
            destination,
            pushed: true,
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    fn fixture() -> (tempfile::TempDir, Registry, LocalReader) {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("repo");
        fs::create_dir_all(root.join(".git/refs/heads")).unwrap();
        let registry = Registry::new(t.path().join("state"));
        let g = registry.grant(&root).unwrap();
        let reader = LocalReader::from_registry(&registry, &g.workspace_id).unwrap();
        (t, registry, reader)
    }
    #[test]
    fn loose_packed_detached_and_unresolved_head() {
        let (_t, _r, reader) = fixture();
        let git = reader.root.join(".git");
        let oid = "a".repeat(40);
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(reader.git_revision().unwrap().state, "unresolved_head");
        fs::write(git.join("refs/heads/main"), format!("{oid}\n")).unwrap();
        let revision = reader.git_revision().unwrap();
        assert_eq!(revision.branch.as_deref(), Some("main"));
        assert_eq!(revision.commit.as_deref(), Some(oid.as_str()));
        fs::remove_file(git.join("refs/heads/main")).unwrap();
        fs::write(
            git.join("packed-refs"),
            format!("# pack-refs with: peeled fully-peeled sorted\n{oid} refs/heads/main\n"),
        )
        .unwrap();
        assert_eq!(reader.git_revision().unwrap(), revision);
        fs::write(git.join("HEAD"), format!("{oid}\n")).unwrap();
        assert_eq!(reader.git_revision().unwrap().state, "detached_head");
    }
    #[test]
    fn traversal_symlinks_and_revoked_grants_fail_closed() {
        use std::os::unix::fs::symlink;
        let (t, r, reader) = fixture();
        let git = reader.root.join(".git");
        for value in [
            "ref: refs/heads/../private\n",
            "ref: refs/heads/.hidden\n",
            "ref: refs/heads/a.lock\n",
            "ref: /private\n",
            "ref: refs/heads/a\\b\n",
        ] {
            fs::write(git.join("HEAD"), value).unwrap();
            assert!(reader.git_revision().is_err(), "{value}");
        }
        let outside = t.path().join("outside");
        fs::write(&outside, "a".repeat(40)).unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        symlink(&outside, git.join("refs/heads/main")).unwrap();
        assert!(reader.git_revision().is_err());
        fs::remove_file(git.join("refs/heads/main")).unwrap();
        fs::hard_link(&outside, git.join("refs/heads/main")).unwrap();
        assert!(reader.git_revision().is_err());
        fs::remove_file(git.join("refs/heads/main")).unwrap();
        fs::write(git.join("refs/heads/main"), "a".repeat(40)).unwrap();
        assert!(reader.git_revision().is_ok());
        assert!(r.revoke(reader.workspace_id()).unwrap());
        assert!(reader.git_revision().is_err());
    }
    fn real_repository(temp: &tempfile::TempDir) -> (std::path::PathBuf, Registry, LocalReader) {
        let root = temp.path().join("working-copy");
        fs::create_dir_all(root.join("src")).unwrap();
        let init = Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(init.status.success());
        let branch = Command::new("git")
            .args(["branch", "-M", "main"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(branch.status.success());
        for (key, value) in [
            ("user.name", "Human Developer"),
            ("user.email", "human@example.com"),
        ] {
            let config = Command::new("git")
                .args(["config", key, value])
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(config.status.success());
        }
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        let registry = Registry::new(temp.path().join("real-state"));
        let grant = registry.grant(&root).unwrap();
        let reader = LocalReader::from_registry(&registry, &grant.workspace_id).unwrap();
        (root, registry, reader)
    }

    fn git_output(root: &Path, args: &[&str]) -> Output {
        let output = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    #[test]
    fn commit_adds_one_code_local_trailer_and_preserves_human_identity() {
        let temp = tempfile::tempdir().unwrap();
        let (root, _registry, reader) = real_repository(&temp);
        let paths = vec!["src/main.rs".to_owned()];
        git_output(&root, &["config", "committer.name", "Human Operator"]);
        git_output(
            &root,
            &["config", "committer.email", "operator@example.com"],
        );
        reader.git_stage(&paths).unwrap();
        let result = reader
            .git_commit("feat: add a local CLI feature", &paths)
            .unwrap();
        assert!(result.co_author_added);
        assert!(result.co_author_present);
        let author = git_output(&root, &["show", "-s", "--format=%an <%ae>", "HEAD"]);
        assert_eq!(
            String::from_utf8_lossy(&author.stdout).trim(),
            "Human Developer <human@example.com>"
        );
        let committer = git_output(&root, &["show", "-s", "--format=%cn <%ce>", "HEAD"]);
        assert_eq!(
            String::from_utf8_lossy(&committer.stdout).trim(),
            "Human Operator <operator@example.com>"
        );
        let message = git_output(&root, &["show", "-s", "--format=%B", "HEAD"]);
        let trailer = format!(
            "Co-authored-by: {} <{}>",
            CODELOCAL_COAUTHOR_NAME, CODELOCAL_COAUTHOR_EMAIL
        );
        assert_eq!(
            String::from_utf8_lossy(&message.stdout)
                .lines()
                .filter(|line| *line == trailer)
                .count(),
            1
        );
    }

    #[test]
    fn existing_code_local_trailer_is_not_duplicated() {
        let message = format!(
            "feat: already attributed\n\nCo-authored-by: CodeLocal AI <{}>\n",
            CODELOCAL_COAUTHOR_EMAIL
        );
        let (prepared, changed) = with_code_local_trailer(&message);
        assert!(!changed);
        assert_eq!(prepared, message.trim_end());
    }

    #[test]
    fn normalizes_legacy_and_duplicate_trailers_and_preserves_other_authors() {
        let bot = format!("Co-authored-by: CodeLocal AI <{CODELOCAL_COAUTHOR_EMAIL}>");
        let original = format!(
            "feat: integrate update\n\nReviewed-by: Jane <jane@example.com>\nCo-authored-by: Human <human2@example.com>\nCo-Authored-By: CodeLocal AI <{LEGACY_COAUTHOR_EMAIL}>\n{bot}\n{bot}"
        );
        let (prepared, changed) = with_code_local_trailer(&original);
        assert!(changed);
        assert_eq!(
            prepared,
            format!(
                "feat: integrate update\n\nReviewed-by: Jane <jane@example.com>\nCo-authored-by: Human <human2@example.com>\n{bot}"
            )
        );
        assert!(has_code_local_trailer(&prepared));
    }

    #[test]
    fn coauthor_example_in_the_body_does_not_suppress_the_real_trailer() {
        let bot = format!("Co-authored-by: CodeLocal AI <{CODELOCAL_COAUTHOR_EMAIL}>");
        let body = format!("docs: explain attribution\n\nPaste this example:\n{bot}\nThen commit.");
        assert!(!has_code_local_trailer(&body));
        assert_eq!(
            with_code_local_trailer(&body),
            (format!("{body}\n\n{bot}"), true)
        );
    }

    #[test]
    fn push_destinations_reject_credentials_custom_transports_and_external_files() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        assert_eq!(
            safe_push_destination(
                "https://github.com/codelocal-cloud/CodeLocal.git",
                &workspace
            )
            .unwrap(),
            "https://github.com/codelocal-cloud/CodeLocal.git"
        );
        assert!(
            safe_push_destination("https://token@github.com/org/repo.git", &workspace).is_err()
        );
        assert!(safe_push_destination("ext::sh -c id", &workspace).is_err());
        assert!(safe_push_destination("/tmp/arbitrary.git", &workspace).is_err());

        let outside = temp.path().join("outside.git");
        fs::create_dir_all(&outside).unwrap();
        let outside_url = format!("file://{}", outside.display());
        assert!(safe_push_destination(&outside_url, &workspace).is_err());

        let inside = workspace.join("mirror.git");
        fs::create_dir_all(&inside).unwrap();
        let inside_url = format!("file://{}", inside.display());
        assert!(safe_push_destination(&inside_url, &workspace).is_ok());
    }

    #[test]
    fn git_paths_reject_traversal_and_sensitive_files() {
        assert!(LocalReader::validate_git_paths(&["../outside".into()]).is_err());
        assert!(LocalReader::validate_git_paths(&[".env".into()]).is_err());
        assert!(LocalReader::validate_git_paths(&[".ssh/id_ed25519".into()]).is_err());
        assert!(LocalReader::validate_git_paths(&["src/main.rs".into()]).is_ok());
    }

    #[test]
    fn push_uses_only_the_named_configured_remote_and_branch() {
        let temp = tempfile::tempdir().unwrap();
        let (root, _registry, reader) = real_repository(&temp);
        let bare = root.join("remote.git");
        let init = Command::new("git")
            .args(["init", "--bare", "--quiet"])
            .arg(&bare)
            .output()
            .unwrap();
        assert!(init.status.success());
        let remote_url = format!("file://{}", bare.display());
        git_output(&root, &["remote", "add", "origin", &remote_url]);
        let paths = vec!["src/main.rs".to_owned()];
        reader.git_stage(&paths).unwrap();
        reader.git_commit("feat: prepare push", &paths).unwrap();
        let (remote, branch, destination) = reader
            .resolve_push_target(Some("origin"), Some("main"))
            .unwrap();
        let pushed = reader.git_push(&remote, &branch, &destination).unwrap();
        assert!(pushed.pushed);
        assert_eq!(pushed.remote, "origin");
        assert_eq!(pushed.branch, "main");
        let remote_head = Command::new("git")
            .arg("--git-dir")
            .arg(&bare)
            .args(["rev-parse", "refs/heads/main"])
            .output()
            .unwrap();
        assert!(remote_head.status.success());
    }

    #[test]
    fn external_gitdir_is_never_followed() {
        let (_t, _r, reader) = fixture();
        let git = reader.root.join(".git");
        fs::remove_dir_all(&git).unwrap();
        fs::write(git, "gitdir: /outside/repository").unwrap();
        assert!(reader.git_revision().is_err());
    }
}
