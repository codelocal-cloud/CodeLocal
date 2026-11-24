//! Narrow local Git revision inspection. No Git process, config, hooks,
//! credential helpers, object contents, network, or external worktree paths.
use super::{LocalReadError, LocalReader, bounded_bytes, open_beneath};
use crate::workspace::Registry;
use serde::Serialize;
use std::{io::ErrorKind, path::Path};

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
    #[test]
    fn external_gitdir_is_never_followed() {
        let (_t, _r, reader) = fixture();
        let git = reader.root.join(".git");
        fs::remove_dir_all(&git).unwrap();
        fs::write(git, "gitdir: /outside/repository").unwrap();
        assert!(reader.git_revision().is_err());
    }
}
