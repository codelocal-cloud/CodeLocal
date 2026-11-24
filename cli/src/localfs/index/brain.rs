//! Beta Project Brain foundation: verified source fingerprints and bounded lexical graph.
//! No raw source bodies, cloud sync, or automatic promotion of model statements.
use super::{
    LocalReader, ScanStats, SourceIndex, WORKSPACE_BYTE_CAP, WORKSPACE_FILE_CAP,
    relative_candidates, source_language, validated_segments,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

mod memory;
pub use memory::clear_memories;

const FILE: &str = "brain-manifest-v1.json";
const MAX_BYTES: u64 = 2 * 1024 * 1024;
const GRAPH_NODES: usize = 1024;
const GRAPH_EDGES: usize = 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Source {
    path: String,
    language: String,
    content_hash: String,
    size: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Manifest {
    version: u32,
    workspace_id: String,
    root_hash: String,
    grant_at: u64,
    fingerprint: String,
    scan_truncated: bool,
    sources: Vec<Source>,
}

fn fingerprint(sources: &[Source]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"codelocal-beta-brain-v1\0");
    for source in sources {
        for value in [&source.path, &source.language, &source.content_hash] {
            hash.update(value.as_bytes());
            hash.update([0]);
        }
        hash.update(source.size.to_be_bytes());
    }
    hex::encode(hash.finalize())
}

fn valid_manifest(old: &Manifest, current: &Manifest) -> bool {
    old.version == 1
        && old.workspace_id == current.workspace_id
        && old.root_hash == current.root_hash
        && old.grant_at == current.grant_at
        && old.sources.len() <= WORKSPACE_FILE_CAP
        && old.sources.windows(2).all(|w| w[0].path < w[1].path)
        && old.sources.iter().all(|s| {
            s.path.len() <= 1024
                && validated_segments(&s.path).is_ok_and(|parts| parts.join("/") == s.path)
                && source_language(&s.path) == Some(s.language.as_str())
                && s.content_hash.len() == 64
                && s.content_hash.bytes().all(|b| b.is_ascii_hexdigit())
                && s.size <= super::FILE_CAP
        })
        && old.sources.iter().map(|s| s.size).sum::<u64>() <= WORKSPACE_BYTE_CAP
        && old.fingerprint == fingerprint(&old.sources)
}

fn read_manifest(dir: &Path) -> Option<Manifest> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let file = super::open_beneath(dir, &[FILE.into()]).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file()
            || meta.mode() & 0o077 != 0
            || meta.nlink() != 1
            || meta.uid() != std::fs::metadata(dir).ok()?.uid()
        {
            return None;
        }
        let bytes = super::bounded_bytes(file, meta.len(), MAX_BYTES).ok()?;
        serde_json::from_slice(&bytes).ok()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        None
    }
}

fn write_manifest(dir: &Path, manifest: &Manifest) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::{io::Write, os::unix::fs::PermissionsExt};
        let path = dir.join(FILE);
        if std::fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
            return Err("invalid manifest destination".into());
        }
        let bytes = serde_json::to_vec(manifest).map_err(|_| "manifest serialization failed")?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err("manifest exceeds size limit".into());
        }
        let mut temp =
            tempfile::NamedTempFile::new_in(dir).map_err(|_| "manifest temp file unavailable")?;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|_| "manifest permissions failed")?;
        temp.write_all(&bytes)
            .map_err(|_| "manifest write failed")?;
        temp.as_file()
            .sync_all()
            .map_err(|_| "manifest sync failed")?;
        temp.persist(path).map_err(|_| "manifest commit failed")?;
        std::fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|_| "manifest directory sync failed")?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, manifest);
        Err("private Project Brain state is Unix-only".into())
    }
}

fn delta(previous: Option<&Manifest>, current: &Manifest) -> Value {
    let old: BTreeMap<&str, &Source> = previous
        .into_iter()
        .flat_map(|p| p.sources.iter())
        .map(|s| (s.path.as_str(), s))
        .collect();
    let now: BTreeMap<&str, &Source> = current
        .sources
        .iter()
        .map(|s| (s.path.as_str(), s))
        .collect();
    let mut added = Vec::new();
    let mut changed = Vec::new();
    let mut unchanged = 0;
    for (path, source) in &now {
        match old.get(path) {
            None => added.push(*path),
            Some(prior) if *prior != *source => changed.push(*path),
            Some(_) => unchanged += 1,
        }
    }
    // Never reveal previously indexed paths that may now be ignored or revoked.
    // Missing means absent from the current bounded scan, NOT proven deleted.
    let missing = old.keys().filter(|p| !now.contains_key(*p)).count();
    json!({"baselineAvailable":previous.is_some(),"added":added,"changed":changed,
        "unchanged":unchanged,"missingFromScan":missing,
        "previousScanTruncated":previous.map(|p|p.scan_truncated)})
}

fn scan(
    reader: &LocalReader,
    mut visit: impl FnMut(SourceIndex),
) -> Result<(Manifest, ScanStats), String> {
    let mut sources = Vec::new();
    let stats = reader
        .scan_sources_with_fingerprint(true, true, |index, hash, size| {
            sources.push(Source {
                path: index.path.clone(),
                language: index.language.into(),
                content_hash: hash,
                size,
            });
            visit(index);
        })
        .map_err(|e| e.to_string())?;
    sources.sort_by(|a, b| a.path.cmp(&b.path));
    let root_hash = hex::encode(Sha256::digest(
        reader
            .root
            .to_str()
            .ok_or("invalid workspace root")?
            .as_bytes(),
    ));
    Ok((
        Manifest {
            version: 1,
            workspace_id: reader.workspace_id.clone(),
            root_hash,
            grant_at: reader.grant_at,
            fingerprint: fingerprint(&sources),
            scan_truncated: stats.truncated,
            sources,
        },
        stats,
    ))
}

fn current_grant(reader: &LocalReader) -> bool {
    crate::workspace::Registry::new(&reader.index_state_dir)
        .list()
        .ok()
        .is_some_and(|grants| {
            grants.iter().any(|g| {
                g.workspace_id == reader.workspace_id
                    && g.local_path == reader.root
                    && g.granted_at == reader.grant_at
                    && !g.managed
                    && !g.system
                    && !g.system_app
                    && !g.hidden
            })
        })
}

fn node_id(kind: &str, path: &str, extra: &str) -> String {
    let mut hash = Sha256::new();
    for value in [kind, path, extra] {
        hash.update(value.as_bytes());
        hash.update([0]);
    }
    hex::encode(hash.finalize())
}

impl LocalReader {
    /// Explicit cloud export: fixed numeric metadata only, never source paths,
    /// hashes, symbol names, notes, or local replay credentials.
    pub fn brain_summary(&self) -> Result<Value, String> {
        let (manifest, stats) = scan(self, |_| {})?;
        let mut counts = BTreeMap::from([
            ("Rust", 0u32),
            ("Go", 0),
            ("Python", 0),
            ("TypeScript", 0),
            ("JavaScript", 0),
        ]);
        for source in &manifest.sources {
            if let Some(count) = counts.get_mut(source.language.as_str()) {
                *count += 1;
            }
        }
        let memory = self.brain_memories(1)?;
        if !current_grant(self) {
            return Err("workspace grant changed during summary".into());
        }
        Ok(
            json!({"rustFiles":counts["Rust"],"goFiles":counts["Go"],"pythonFiles":counts["Python"],
            "typescriptFiles":counts["TypeScript"],"javascriptFiles":counts["JavaScript"],
            "observations":memory["revalidatedCount"],"semanticChecks":memory["semanticCheckCount"],
            "learnedChecks":memory["learnedCheckCount"],"scanTruncated":stats.truncated}),
        )
    }

    /// Explicitly update the private single-workspace manifest baseline.
    pub fn brain_refresh(&self) -> Result<Value, String> {
        let dir = super::cache::private_state_dir(&self.index_state_dir, &self.root)
            .ok_or("private beta state directory required for Project Brain")?;
        let (manifest, stats) = scan(self, |_| {})?;
        let previous = read_manifest(&dir).filter(|old| valid_manifest(old, &manifest));
        if !current_grant(self) {
            return Err("workspace grant changed during scan".into());
        }
        let changes = delta(previous.as_ref(), &manifest);
        write_manifest(&dir, &manifest)?;
        Ok(
            json!({"workspaceId":self.workspace_id,"fingerprint":manifest.fingerprint,
            "sourceCount":manifest.sources.len(),"sources":manifest.sources,"scan":stats,
            "delta":changes,"persisted":true,"analysis":"bounded_source_manifest"}),
        )
    }

    /// Rank fresh source metadata; scores are lexical heuristics, not semantic relevance.
    pub fn brain_context(&self, query: &str, limit: usize) -> Result<Value, String> {
        if query.is_empty() || query.len() > 128 || query.chars().any(char::is_control) {
            return Err("query must contain 1-128 printable bytes".into());
        }
        if !(1..=32).contains(&limit) {
            return Err("context limit must be 1-32".into());
        }
        let terms: BTreeSet<String> = query.split_whitespace().map(str::to_lowercase).collect();
        if terms.is_empty() || terms.len() > 8 {
            return Err("query must contain 1-8 terms".into());
        }
        let mut ranked: Vec<(u32, String, Value)> = Vec::new();
        let (manifest, stats) = scan(self, |index| {
            let path = index.path.to_lowercase();
            let mut score = 0;
            let mut evidence = Vec::new();
            let mut evidence_truncated = false;
            for term in &terms {
                let path_score = if path == *term {
                    80
                } else if path.contains(term) {
                    35
                } else {
                    0
                };
                let mut best = path_score;
                for symbol in &index.symbols {
                    let name = symbol.name.to_lowercase();
                    let weight = if name == *term {
                        100
                    } else if name.contains(term) {
                        50
                    } else {
                        0
                    };
                    if weight == 0 {
                        continue;
                    }
                    best = best.max(weight);
                    if evidence.len() < 8 {
                        evidence.push(json!({"kind":"declaration_candidate","name":symbol.name,
                            "line":symbol.line,"symbolKind":symbol.kind,"term":term}));
                    } else {
                        evidence_truncated = true;
                    }
                }
                for import in &index.imports {
                    if import.reference.to_lowercase().contains(term) {
                        best = best.max(20);
                        if evidence.len() < 8 {
                            evidence.push(
                                json!({"kind":"import_candidate","reference":import.reference,
                                "line":import.line,"term":term}),
                            );
                        } else {
                            evidence_truncated = true;
                        }
                    }
                }
                score += best;
            }
            if score > 0 {
                ranked.push((
                    score,
                    index.path.clone(),
                    json!({"path":index.path,"language":index.language,
                    "score":score,"evidence":evidence,"evidenceTruncated":evidence_truncated}),
                ));
            }
        })?;
        if !current_grant(self) {
            return Err("workspace grant changed during scan".into());
        }
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let matching_files = ranked.len();
        let sources: BTreeMap<&str, &str> = manifest
            .sources
            .iter()
            .map(|s| (s.path.as_str(), s.content_hash.as_str()))
            .collect();
        let results: Vec<Value> = ranked
            .into_iter()
            .take(limit)
            .map(|(_, path, mut value)| {
                value["contentHash"] = json!(sources.get(path.as_str()));
                value
            })
            .collect();
        Ok(
            json!({"workspaceId":self.workspace_id,"fingerprint":manifest.fingerprint,
            "analysis":"ranked_lexical_candidates","complete":false,"matchingFiles":matching_files,
            "truncated":stats.truncated || matching_files>limit,"scan":stats,"results":results}),
        )
    }

    /// Live lexical graph of currently visible source files and declaration/import candidates.
    pub fn brain_graph(&self) -> Result<Value, String> {
        let mut symbol_nodes = Vec::new();
        let mut symbol_edges = Vec::new();
        let mut imports = Vec::new();
        let mut truncated = false;
        let (manifest, stats) = scan(self, |index| {
            let file_id = node_id("file", &index.path, "");
            for symbol in index.symbols {
                if symbol_nodes.len() >= GRAPH_NODES - WORKSPACE_FILE_CAP {
                    truncated = true;
                    break;
                }
                let key = format!("{}:{}", symbol.line, symbol.name);
                let id = node_id("symbol", &index.path, &key);
                symbol_nodes.push(json!({"id":id,"kind":"symbol","path":index.path,
                    "name":symbol.name,"symbolKind":symbol.kind,"line":symbol.line}));
                symbol_edges.push(json!({"from":file_id,"to":id,"relation":"contains_candidate"}));
            }
            for import in index.imports {
                if imports.len() >= GRAPH_EDGES {
                    truncated = true;
                    break;
                }
                imports.push((index.path.clone(), index.language, import));
            }
        })?;
        if !current_grant(self) {
            return Err("workspace grant changed during scan".into());
        }
        let paths: BTreeSet<String> = manifest.sources.iter().map(|s| s.path.clone()).collect();
        let mut nodes: Vec<Value> = manifest
            .sources
            .iter()
            .map(|s| {
                json!({"id":node_id("file",&s.path,""),"kind":"file","path":s.path,
                "language":s.language,"contentHash":s.content_hash})
            })
            .collect();
        nodes.extend(symbol_nodes);
        let mut edges = symbol_edges;
        for (source, lang, import) in imports {
            if !matches!(lang, "JavaScript" | "TypeScript") {
                continue;
            }
            let candidates = relative_candidates(&source, &import.reference, &paths);
            for target in &candidates {
                if edges.len() >= GRAPH_EDGES {
                    truncated = true;
                    break;
                }
                edges.push(
                    json!({"from":node_id("file",&source,""),"to":node_id("file",target,""),
                    "relation":"imports_candidate","reference":import.reference,"line":import.line,
                    "ambiguous":candidates.len()>1}),
                );
            }
        }
        Ok(
            json!({"workspaceId":self.workspace_id,"fingerprint":manifest.fingerprint,
            "analysis":"lexical_candidate_graph","complete":false,"truncated":truncated||stats.truncated,
            "scan":stats,"nodes":nodes,"edges":edges}),
        )
    }
}

pub fn clear_manifest(state: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(state) {
        Ok(meta) if !meta.is_dir() => return Err(std::io::Error::other("invalid state directory")),
        Ok(_) => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    }
    match std::fs::remove_file(state.join(FILE)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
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
    fn manifest_tracks_changes_without_returning_stale_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.rs"), "fn one() {} // SECRET_BODY").unwrap();
        fs::write(root.join("b.rs"), "fn two() {}").unwrap();
        let registry = Registry::new(temp.path().join("state"));
        let grant = registry.grant(&root).unwrap();
        let reader = || LocalReader::from_registry(&registry, &grant.workspace_id).unwrap();
        let first = reader().brain_refresh().unwrap();
        assert_eq!(first["sourceCount"], 2);
        assert_eq!(first["delta"]["baselineAvailable"], false);
        let second = reader().brain_refresh().unwrap();
        assert_eq!(second["fingerprint"], first["fingerprint"]);
        assert_eq!(second["delta"]["unchanged"], 2);
        fs::write(root.join("a.rs"), "fn new() {}").unwrap();
        fs::write(root.join(".gitignore"), "b.rs\n").unwrap();
        fs::write(root.join("c.rs"), "fn extra() {}").unwrap();
        let third = reader().brain_refresh().unwrap();
        assert_eq!(third["delta"]["changed"], json!(["a.rs"]));
        assert_eq!(third["delta"]["added"], json!(["c.rs"]));
        assert_eq!(third["delta"]["missingFromScan"], 1);
        assert!(!third.to_string().contains("b.rs"));
        let path = registry.state_dir().join(FILE);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!fs::read_to_string(&path).unwrap().contains("SECRET_BODY"));
        fs::remove_file(&path).unwrap();
        let outside = temp.path().join("outside");
        fs::write(&outside, "untouched").unwrap();
        symlink(&outside, &path).unwrap();
        assert!(reader().brain_refresh().is_err());
        assert_eq!(fs::read_to_string(outside).unwrap(), "untouched");
        assert!(clear_manifest(registry.state_dir()).unwrap());
        assert!(registry.revoke(&grant.workspace_id).unwrap());
        assert!(LocalReader::from_registry(&registry, &grant.workspace_id).is_err());
    }

    #[test]
    fn context_ranks_exact_symbols_and_revalidates_visibility() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.rs"), "pub fn connect() {} // PRIVATE_BODY").unwrap();
        fs::write(root.join("connect_helper.rs"), "fn helper() {}").unwrap();
        fs::write(root.join(".env.rs"), "fn connect() {}").unwrap();
        let registry = Registry::new(temp.path().join("state"));
        let grant = registry.grant(&root).unwrap();
        let reader = LocalReader::from_registry(&registry, &grant.workspace_id).unwrap();
        let result = reader.brain_context("connect", 1).unwrap();
        assert_eq!(result["results"][0]["path"], "a.rs");
        assert_eq!(result["results"][0]["evidence"][0]["line"], 1);
        assert_eq!(
            result["results"][0]["contentHash"].as_str().unwrap().len(),
            64
        );
        assert_eq!(result["matchingFiles"], 2);
        assert_eq!(result["truncated"], true);
        assert!(!result.to_string().contains("PRIVATE_BODY"));
        fs::write(root.join(".gitignore"), "a.rs\n").unwrap();
        let fresh = reader.brain_context("connect", 8).unwrap();
        assert_eq!(fresh["results"][0]["path"], "connect_helper.rs");
        assert_eq!(fresh["matchingFiles"], 1);
        assert_ne!(fresh["fingerprint"], result["fingerprint"]);
        assert!(reader.brain_context("", 8).is_err());
        assert!(reader.brain_context("connect", 33).is_err());
        assert!(registry.revoke(&grant.workspace_id).unwrap());
        assert!(reader.brain_context("connect", 8).is_err());
    }

    #[test]
    fn cloud_summary_is_numeric_and_does_not_export_source_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("private.rs"),
            "pub fn private_symbol() {} // PRIVATE_BODY",
        )
        .unwrap();
        fs::write(root.join("another.ts"), "function helper() {}").unwrap();
        fs::write(root.join(".env.rs"), "fn secret() {}").unwrap();
        let registry = Registry::new(temp.path().join("state"));
        let grant = registry.grant(&root).unwrap();
        let reader = LocalReader::from_registry(&registry, &grant.workspace_id).unwrap();
        reader
            .brain_remember("private.rs", "private_symbol", 1)
            .unwrap();
        let summary = reader.brain_summary().unwrap();
        assert_eq!(
            summary,
            json!({"rustFiles":1,"goFiles":0,"pythonFiles":0,"typescriptFiles":1,"javascriptFiles":0,
            "observations":1,"semanticChecks":0,"learnedChecks":0,"scanTruncated":false})
        );
        assert!(!summary.to_string().contains("private"));
        fs::write(root.join(".gitignore"), "private.rs\n").unwrap();
        assert_eq!(reader.brain_summary().unwrap()["observations"], 0);
    }

    #[test]
    fn graph_contains_only_live_nodes_and_candidate_edges() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("main.ts"),
            "import {foo} from './util';\nfunction main() {}",
        )
        .unwrap();
        fs::write(root.join("util.ts"), "export function foo() {}").unwrap();
        fs::write(root.join(".env.ts"), "function secret() {}").unwrap();
        let registry = Registry::new(temp.path().join("state"));
        let grant = registry.grant(&root).unwrap();
        let reader = LocalReader::from_registry(&registry, &grant.workspace_id).unwrap();
        let graph = reader.brain_graph().unwrap();
        assert_eq!(graph["nodes"].as_array().unwrap().len(), 4);
        let ids: BTreeSet<&str> = graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["id"].as_str().unwrap())
            .collect();
        assert!(
            graph["edges"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| ids.contains(e["from"].as_str().unwrap())
                    && ids.contains(e["to"].as_str().unwrap()))
        );
        assert!(
            graph["edges"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["relation"] == "imports_candidate")
        );
        assert!(!graph.to_string().contains(".env.ts"));
        assert_eq!(graph["complete"], false);
    }
}
