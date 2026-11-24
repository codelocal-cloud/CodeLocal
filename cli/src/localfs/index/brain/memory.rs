//! Explicit local, evidence-bound memories. A lexical observation is not proof
//! of compiler semantics or a verified task/workflow outcome.
use super::{LocalReader, current_grant, node_id, validated_segments};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const FILE: &str = "brain-memory-v1.json";
const LOCK: &str = "brain-memory-v1.lock";
const CAP: usize = 512;
const BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Evidence {
    path: String,
    symbol: String,
    kind: String,
    line: usize,
    content_hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Memory {
    id: String,
    scope: String,
    evidence: Evidence,
    recorded_at_ms: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u32,
    records: Vec<Memory>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: 1,
            records: Vec::new(),
        }
    }
}

fn digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn valid_symbol(s: &str) -> bool {
    super::super::identifier(s) == Some(s)
}
fn valid_evidence(e: &Evidence) -> bool {
    e.path.len() <= 1024
        && validated_segments(&e.path).is_ok_and(|p| p.join("/") == e.path)
        && super::source_language(&e.path).is_some()
        && valid_symbol(&e.symbol)
        && e.line > 0
        && digest(&e.content_hash)
        && matches!(
            e.kind.as_str(),
            "function"
                | "struct"
                | "enum"
                | "trait"
                | "type"
                | "module"
                | "constant"
                | "static"
                | "method"
                | "variable"
                | "class"
                | "interface"
        )
}
fn scope(reader: &LocalReader) -> Result<String, String> {
    let root = reader.root.to_str().ok_or("invalid workspace root")?;
    Ok(node_id(
        "memory-scope",
        &reader.workspace_id,
        &format!("{root}\0{}", reader.grant_at),
    ))
}
fn memory_id(scope: &str, e: &Evidence) -> String {
    node_id(
        "source-observation",
        scope,
        &format!(
            "{}\0{}\0{}\0{}\0{}",
            e.path, e.symbol, e.kind, e.line, e.content_hash
        ),
    )
}
fn valid_state(state: &State) -> bool {
    let mut ids = BTreeSet::new();
    state.version == 1
        && state.records.len() <= CAP
        && state.records.iter().all(|m| {
            digest(&m.scope)
                && valid_evidence(&m.evidence)
                && m.id == memory_id(&m.scope, &m.evidence)
                && ids.insert(&m.id)
        })
}

#[cfg(unix)]
fn checked_file(dir: &Path, file: &std::fs::File) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata().map_err(|_| "memory metadata unavailable")?;
    if !m.is_file()
        || m.mode() & 0o077 != 0
        || m.nlink() != 1
        || m.uid()
            != std::fs::metadata(dir)
                .map_err(|_| "memory directory unavailable")?
                .uid()
    {
        return Err("memory state is not a private regular file".into());
    }
    Ok(())
}
#[cfg(unix)]
fn lock(dir: &Path) -> Result<std::fs::File, String> {
    use fs2::FileExt;
    use rustix::fs::{CWD, Mode, OFlags, openat};
    use std::time::{Duration, Instant};
    let d = openat(
        CWD,
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| "memory state directory unavailable")?;
    let fd = openat(
        &d,
        LOCK,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|_| "memory lock unavailable")?;
    let file = std::fs::File::from(fd);
    checked_file(dir, &file)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(_) => return Err("memory lock failed or timed out".into()),
        }
    }
}
#[cfg(unix)]
fn read(dir: &Path) -> Result<State, String> {
    use crate::localfs::LocalReadError;
    let file = match crate::localfs::open_beneath(dir, &[FILE.into()]) {
        Ok(f) => f,
        Err(LocalReadError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(State::default());
        }
        Err(_) => return Err("memory state unavailable or unsafe".into()),
    };
    checked_file(dir, &file)?;
    let size = file
        .metadata()
        .map_err(|_| "memory metadata unavailable")?
        .len();
    let bytes = crate::localfs::bounded_bytes(file, size, BYTES)
        .map_err(|_| "memory state exceeds limit")?;
    let state: State = serde_json::from_slice(&bytes).map_err(|_| "memory state corrupt")?;
    if !valid_state(&state) {
        return Err("memory state invalid".into());
    }
    Ok(state)
}
#[cfg(unix)]
fn write(dir: &Path, state: &State) -> Result<(), String> {
    use std::{io::Write, os::unix::fs::PermissionsExt};
    let bytes = serde_json::to_vec(state).map_err(|_| "memory encoding failed")?;
    if bytes.len() as u64 > BYTES || !valid_state(state) {
        return Err("memory state limit or validation failed".into());
    }
    let mut temp =
        tempfile::NamedTempFile::new_in(dir).map_err(|_| "memory temporary file unavailable")?;
    temp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|_| "memory permissions failed")?;
    temp.write_all(&bytes).map_err(|_| "memory write failed")?;
    temp.as_file()
        .sync_all()
        .map_err(|_| "memory sync failed")?;
    temp.persist(dir.join(FILE))
        .map_err(|_| "memory commit failed")?;
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|_| "memory directory sync failed")?;
    Ok(())
}

fn transaction<T>(
    reader: &LocalReader,
    update: bool,
    op: impl FnOnce(&mut State, &str) -> Result<T, String>,
) -> Result<T, String> {
    #[cfg(unix)]
    {
        let dir = super::super::cache::private_state_dir(&reader.index_state_dir, &reader.root)
            .ok_or("private beta state directory required for memory")?;
        let _lock = lock(&dir)?;
        if !current_grant(reader) {
            return Err("workspace grant changed".into());
        }
        let mut state = read(&dir)?;
        let result = op(&mut state, &scope(reader)?)?;
        if !current_grant(reader) {
            return Err("workspace grant changed".into());
        }
        if update {
            write(&dir, &state)?;
        }
        Ok(result)
    }
    #[cfg(not(unix))]
    {
        let _ = (reader, update, op);
        Err("private memory storage is Unix-only".into())
    }
}

fn fresh_evidence(
    reader: &LocalReader,
    paths: &BTreeSet<String>,
) -> Result<BTreeMap<String, Vec<Evidence>>, String> {
    let mut evidence = BTreeMap::new();
    // Explicitly bypass the optional lexical metadata cache for evidence checks.
    reader
        .scan_sources_with_fingerprint(true, false, |index, hash, _| {
            if !paths.contains(&index.path) {
                return;
            }
            let observations = index
                .symbols
                .into_iter()
                .map(|s| Evidence {
                    path: index.path.clone(),
                    symbol: s.name,
                    kind: s.kind,
                    line: s.line,
                    content_hash: hash.clone(),
                })
                .collect();
            evidence.insert(index.path, observations);
        })
        .map_err(|e| e.to_string())?;
    Ok(evidence)
}

fn public(m: &Memory) -> Value {
    json!({"id":m.id,"kind":"source_observation","trust":"revalidated_lexical_evidence",
        "recordedAtMs":m.recorded_at_ms,"evidence":m.evidence})
}

impl LocalReader {
    /// User-explicit memory capture; no arbitrary statement or check-success flag.
    pub fn brain_remember(&self, path: &str, symbol: &str, line: usize) -> Result<Value, String> {
        let path = validated_segments(path)
            .map_err(|e| e.to_string())?
            .join("/");
        if path.len() > 1024 || !valid_symbol(symbol) || line == 0 {
            return Err("invalid source observation".into());
        }
        transaction(self, true, |state, scope| {
            let evidence = fresh_evidence(self, &BTreeSet::from([path.clone()]))?;
            let mut matches = evidence
                .get(&path)
                .into_iter()
                .flatten()
                .filter(|e| e.symbol == symbol && e.line == line);
            let e = matches
                .next()
                .ok_or("observation is not present in the current bounded source scan")?;
            if matches.next().is_some() {
                return Err("ambiguous source observation".into());
            }
            let id = memory_id(scope, e);
            if let Some(m) = state.records.iter().find(|m| m.id == id) {
                return Ok(public(m));
            }
            if state.records.len() >= CAP {
                return Err("memory capacity reached; forget or clear records first".into());
            }
            let recorded_at_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let m = Memory {
                id,
                scope: scope.into(),
                evidence: e.clone(),
                recorded_at_ms,
            };
            let result = public(&m);
            state.records.push(m);
            Ok(result)
        })
    }

    /// Only return records that are still visible and exactly match fresh bytes.
    pub fn brain_memories(&self, limit: usize) -> Result<Value, String> {
        if !(1..=32).contains(&limit) {
            return Err("memory result limit must be 1-32".into());
        }
        transaction(self, false, |state, scope| {
            let records: Vec<_> = state.records.iter().filter(|m| m.scope == scope).collect();
            let paths = records.iter().map(|m| m.evidence.path.clone()).collect();
            let evidence = if records.is_empty() {
                BTreeMap::new()
            } else {
                fresh_evidence(self, &paths)?
            };
            let mut live: Vec<_> = records
                .iter()
                .filter(|m| {
                    evidence
                        .get(&m.evidence.path)
                        .is_some_and(|observations| observations.contains(&m.evidence))
                })
                .copied()
                .collect();
            live.sort_by(|a, b| {
                b.recorded_at_ms
                    .cmp(&a.recorded_at_ms)
                    .then_with(|| a.id.cmp(&b.id))
            });
            let count = live.len();
            Ok(
                json!({"workspaceId":self.workspace_id,"records":live.into_iter().take(limit).map(public).collect::<Vec<_>>(),
                "revalidatedCount":count,"unavailableCount":records.len()-count,"truncated":count>limit,
                "complete":false,"analysis":"bounded_revalidated_source_observations"}),
            )
        })
    }

    pub fn brain_forget(&self, id: &str) -> Result<bool, String> {
        if !digest(id) {
            return Err("invalid memory ID".into());
        }
        transaction(self, true, |state, scope| {
            let before = state.records.len();
            state.records.retain(|m| m.scope != scope || m.id != id);
            Ok(before != state.records.len())
        })
    }
}

/// Explicit global purge of this fixed beta memory file, including revoked scopes.
pub fn clear_memories(state: &Path) -> Result<bool, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::symlink_metadata(state) {
            Ok(m) if m.is_dir() && m.permissions().mode() & 0o077 == 0 => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            _ => return Err("private beta state directory required".into()),
        }
        let dir = std::fs::canonicalize(state).map_err(|_| "memory state directory unavailable")?;
        let _lock = lock(&dir)?;
        match std::fs::remove_file(dir.join(FILE)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(_) => Err("memory purge failed".into()),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = state;
        Err("private memory storage is Unix-only".into())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::workspace::Registry;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    #[test]
    fn observations_are_durable_exact_and_scoped() {
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a");
        let b = temp.path().join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        for root in [&a, &b] {
            fs::write(root.join("main.rs"), "pub fn actual() {} // PRIVATE_BODY\n").unwrap();
        }
        let reg = Registry::new(temp.path().join("state"));
        let ga = reg.grant(&a).unwrap();
        let gb = reg.grant(&b).unwrap();
        let reader = || LocalReader::from_registry(&reg, &ga.workspace_id).unwrap();
        let other = LocalReader::from_registry(&reg, &gb.workspace_id).unwrap();
        assert!(reader().brain_remember("main.rs", "imaginary", 1).is_err());
        assert!(reader().brain_remember("main.rs", "actual", 2).is_err());
        let m = reader().brain_remember("main.rs", "actual", 1).unwrap();
        assert_eq!(m, reader().brain_remember("main.rs", "actual", 1).unwrap());
        assert_eq!(reader().brain_memories(8).unwrap()["revalidatedCount"], 1);
        assert_eq!(other.brain_memories(8).unwrap()["revalidatedCount"], 0);
        assert!(!other.brain_forget(m["id"].as_str().unwrap()).unwrap());
        let other_memory = other.brain_remember("main.rs", "actual", 1).unwrap();
        assert_ne!(m["id"], other_memory["id"]);
        let p = reg.state_dir().join(FILE);
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!fs::read_to_string(&p).unwrap().contains("PRIVATE_BODY"));
        fs::write(a.join("main.rs"), "pub fn actual() {} // changed\n").unwrap();
        let stale = reader().brain_memories(8).unwrap();
        assert_eq!(stale["unavailableCount"], 1);
        assert_eq!(stale["records"], json!([]));
        assert!(!stale.to_string().contains("main.rs"));
        let updated = reader().brain_remember("main.rs", "actual", 1).unwrap();
        assert_ne!(updated["id"], m["id"]);
        fs::write(a.join(".gitignore"), "main.rs\n").unwrap();
        assert_eq!(reader().brain_memories(8).unwrap()["revalidatedCount"], 0);
        assert!(reader().brain_remember("main.rs", "actual", 1).is_err());
        assert!(reader().brain_forget(m["id"].as_str().unwrap()).unwrap());
        let old = reader();
        assert!(reg.revoke(&ga.workspace_id).unwrap());
        assert!(old.brain_memories(8).is_err());
        assert_eq!(other.brain_memories(8).unwrap()["revalidatedCount"], 1);
        assert!(clear_memories(reg.state_dir()).unwrap());
        assert_eq!(other.brain_memories(8).unwrap()["revalidatedCount"], 0);
    }

    #[test]
    fn corrupt_or_linked_state_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("main.rs"), "fn actual() {}").unwrap();
        let reg = Registry::new(temp.path().join("state"));
        let grant = reg.grant(&root).unwrap();
        let reader = LocalReader::from_registry(&reg, &grant.workspace_id).unwrap();
        let p = reg.state_dir().join(FILE);
        fs::write(&p, "corrupt").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(reader.brain_memories(8).is_err());
        assert!(reader.brain_remember("main.rs", "actual", 1).is_err());
        assert_eq!(fs::read_to_string(&p).unwrap(), "corrupt");
        fs::remove_file(&p).unwrap();
        let outside = temp.path().join("outside");
        fs::write(&outside, "untouched").unwrap();
        symlink(&outside, &p).unwrap();
        assert!(reader.brain_memories(8).is_err());
        assert!(clear_memories(reg.state_dir()).unwrap());
        assert_eq!(fs::read_to_string(outside).unwrap(), "untouched");
    }
}
