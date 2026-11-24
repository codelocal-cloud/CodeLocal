//! Explicit, bounded multi-document snapshot. No original project manifests.
use super::{
    LocalReader, RESULT_CAP, SOURCE_CAP, bounded_bytes, open_beneath, request, safe_range, send,
    uri, valid_position, validated_segments,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

const FILES: usize = 32;
const TOTAL: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub enum RustGraphQuery {
    Definition,
    References,
    Callers,
    Callees,
}

struct Document {
    path: String,
    text: String,
}
type Documents = BTreeMap<String, Document>;

fn read_source(reader: &LocalReader, path: &str, budget: u64) -> Result<Document, String> {
    let segments = validated_segments(path).map_err(|e| e.to_string())?;
    let path = segments.join("/");
    if !path.ends_with(".rs") || path.len() > 1024 {
        return Err("expected bounded Rust source path".into());
    }
    let file = open_beneath(&reader.root, &segments).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|_| "source metadata unavailable")?;
    if !meta.is_file() {
        return Err("source must be a regular file".into());
    }
    let bytes =
        bounded_bytes(file, meta.len(), SOURCE_CAP.min(budget)).map_err(|e| e.to_string())?;
    let text = String::from_utf8(bytes).map_err(|_| "source must be UTF-8")?;
    if text.contains('\0') {
        return Err("binary source is unsupported".into());
    }
    Ok(Document { path, text })
}

fn snapshot(
    reader: &LocalReader,
    root_file: &str,
    query_file: &str,
    additional: &[String],
    dir: &Path,
) -> Result<(Documents, String, String), String> {
    if additional.len() > FILES - 2 {
        return Err("too many snapshot source files".into());
    }
    let mut paths = BTreeSet::new();
    let normalized = |path: &str| {
        validated_segments(path)
            .map(|s| s.join("/"))
            .map_err(|e| e.to_string())
    };
    let root_file = normalized(root_file)?;
    let query_file = normalized(query_file)?;
    paths.insert(root_file.clone());
    paths.insert(query_file.clone());
    for path in additional {
        paths.insert(normalized(path)?);
    }
    let mut documents = BTreeMap::new();
    let mut remaining = TOTAL;
    for path in paths {
        let doc = read_source(reader, &path, remaining)?;
        remaining -= doc.text.len() as u64;
        let dest = dir.join(&doc.path);
        std::fs::create_dir_all(dest.parent().ok_or("invalid snapshot parent")?)
            .map_err(|_| "snapshot directory unavailable")?;
        // Reject case-folding/normalization aliases rather than overwrite another
        // selected document on case-insensitive filesystems.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .map_err(|_| "snapshot file collision or write failure")?;
        file.write_all(doc.text.as_bytes())
            .map_err(|_| "snapshot write failed")?;
        documents.insert(uri(&dest)?, doc);
    }
    let project = dir.join("rust-project.json");
    std::fs::write(
        &project,
        json!({"crates":[{"root_module":dir.join(&root_file),
        "edition":"2024","deps":[],"cfg":[],"env":{},"is_workspace_member":true}]})
        .to_string(),
    )
    .map_err(|_| "snapshot project write failed")?;
    Ok((
        documents,
        uri(&dir.join(query_file))?,
        project.to_str().ok_or("invalid project path")?.into(),
    ))
}

fn location(uri: &Value, range: &Value, docs: &Documents) -> Option<Value> {
    let doc = docs.get(uri.as_str()?)?;
    Some(json!({"path":doc.path,"range":safe_range(range,&doc.text)?}))
}

fn locations(value: &Value, docs: &Documents) -> (Vec<Value>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    let items = value
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(value));
    for item in items {
        if item.is_null() {
            continue;
        }
        let (uri, range) = if item.get("targetUri").is_some() {
            (&item["targetUri"], &item["targetSelectionRange"])
        } else {
            (&item["uri"], &item["range"])
        };
        if let Some(location) = location(uri, range, docs) {
            if out.len() == RESULT_CAP {
                truncated = true;
                break;
            }
            out.push(location);
        }
    }
    (out, truncated)
}

fn call_item(item: &Value, docs: &Documents) -> Option<Value> {
    let mut result = location(&item["uri"], &item["selectionRange"], docs)?;
    let name = item["name"].as_str()?;
    if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
        return None;
    }
    let kind = item["kind"].as_u64()?;
    if !(1..=26).contains(&kind) {
        return None;
    }
    let doc = docs.get(item["uri"].as_str()?)?;
    safe_range(&item["range"], &doc.text)?;
    result["name"] = json!(name);
    result["kind"] = json!(kind);
    Some(result)
}

fn calls(result: &Value, prepared: &Value, docs: &Documents, incoming: bool) -> (Vec<Value>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    if let Some(items) = result.as_array() {
        for item in items {
            let target = if incoming { &item["from"] } else { &item["to"] };
            let Some(mut node) = call_item(target, docs) else {
                continue;
            };
            let source = if incoming { target } else { prepared };
            let Some(doc) = source["uri"].as_str().and_then(|u| docs.get(u)) else {
                continue;
            };
            let mut ranges = Vec::new();
            if let Some(raw) = item["fromRanges"].as_array() {
                for range in raw {
                    if let Some(range) = safe_range(range, &doc.text) {
                        if ranges.len() == RESULT_CAP {
                            truncated = true;
                            break;
                        }
                        ranges.push(range);
                    }
                }
            }
            if out.len() == RESULT_CAP {
                truncated = true;
                break;
            }
            node["callSites"] = json!({"path":doc.path,"ranges":ranges});
            out.push(node);
        }
    }
    (out, truncated)
}

fn retry(
    input: &mut impl Write,
    output: &mut impl BufRead,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    for attempt in 0..8 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(250));
        }
        match request(input, output, id + attempt, method, params.clone()) {
            Ok(value)
                if attempt < 7
                    && (value.is_null() || value.as_array().is_some_and(Vec::is_empty)) =>
            {
                continue;
            }
            Ok(value) => return Ok(value),
            Err(e)
                if attempt < 7
                    && ["-32800", "-32801", "-32802"]
                        .iter()
                        .any(|code| e.ends_with(&format!("(code {code})"))) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Err("LSP startup retry exhausted".into())
}

struct Session {
    docs: Documents,
    root: String,
    project: String,
    document: String,
    point: (u64, u64),
    query: RustGraphQuery,
}

fn exchange(
    mut input: impl Write,
    mut output: impl BufRead,
    session: Session,
) -> Result<Value, String> {
    let Session {
        docs,
        root,
        project,
        document,
        point,
        query,
    } = session;
    let init = request(
        &mut input,
        &mut output,
        1,
        "initialize",
        json!({
            "processId":null,"rootUri":root,"workspaceFolders":[{"uri":root,"name":"snapshot"}],
            "capabilities":{"general":{"positionEncodings":["utf-16"]},"textDocument":{"callHierarchy":{"dynamicRegistration":false}}},
            "initializationOptions":{"linkedProjects":[project],"cargo":{"buildScripts":{"enable":false},"autoreload":false,"sysroot":null},
                "procMacro":{"enable":false},"checkOnSave":false,"diagnostics":{"enable":false}}
        }),
    )?;
    if init["capabilities"]["positionEncoding"]
        .as_str()
        .is_some_and(|v| v != "utf-16")
    {
        return Err("unsupported LSP position encoding".into());
    }
    send(
        &mut input,
        &json!({"jsonrpc":"2.0","method":"initialized","params":{}}),
    )?;
    // Explicitly open every selected document, not just the query module.
    for (uri, doc) in &docs {
        send(
            &mut input,
            &json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":uri,"languageId":"rust","version":1,"text":doc.text}}}),
        )?;
    }
    let mut params =
        json!({"textDocument":{"uri":document},"position":{"line":point.0,"character":point.1}});
    let (matches, truncated) = match query {
        RustGraphQuery::Definition | RustGraphQuery::References => {
            let method = if matches!(query, RustGraphQuery::Definition) {
                "textDocument/definition"
            } else {
                params["context"] = json!({"includeDeclaration":true});
                "textDocument/references"
            };
            locations(&retry(&mut input, &mut output, 10, method, params)?, &docs)
        }
        RustGraphQuery::Callers | RustGraphQuery::Callees => {
            if init["capabilities"]["callHierarchyProvider"].is_null() {
                return Err("call hierarchy not supported".into());
            }
            let result = retry(
                &mut input,
                &mut output,
                10,
                "textDocument/prepareCallHierarchy",
                params,
            )?;
            let prepared = result.as_array().map(Vec::as_slice).unwrap_or(&[]);
            let mut candidates = prepared
                .iter()
                .filter(|item| call_item(item, &docs).is_some());
            if let Some(item) = candidates.next() {
                // Do not silently pick one of multiple possible call hierarchy targets.
                if candidates.next().is_some() {
                    return Err("ambiguous call hierarchy target".into());
                }
                let incoming = matches!(query, RustGraphQuery::Callers);
                let method = if incoming {
                    "callHierarchy/incomingCalls"
                } else {
                    "callHierarchy/outgoingCalls"
                };
                let result = retry(&mut input, &mut output, 30, method, json!({"item":item}))?;
                calls(&result, item, &docs, incoming)
            } else {
                (Vec::new(), false)
            }
        }
    };
    Ok(
        json!({"provider":"rust-analyzer","scope":"explicit_rust_snapshot","complete":false,
        "positionEncoding":"utf-16","snapshotFiles":docs.len(),"matches":matches,"truncated":truncated}),
    )
}

impl LocalReader {
    /// Analyze an explicitly selected Rust crate root and up to 30 extra files.
    pub fn rust_graph(
        &self,
        root_file: &str,
        query_file: &str,
        line: u64,
        column: u64,
        query: RustGraphQuery,
        additional: &[String],
    ) -> Result<Value, String> {
        let temp = tempfile::Builder::new()
            .prefix("codelocal-graph-")
            .tempdir()
            .map_err(|_| "snapshot unavailable")?;
        let dir = std::fs::canonicalize(temp.path()).map_err(|_| "snapshot root unavailable")?;
        let (docs, document, project) = snapshot(self, root_file, query_file, additional, &dir)?;
        let line = line.checked_sub(1).ok_or("line must be at least one")?;
        let column = column.checked_sub(1).ok_or("column must be at least one")?;
        let doc = docs.get(&document).ok_or("query document missing")?;
        if !valid_position(&doc.text, line, column) {
            return Err("position outside source or UTF-16 boundary".into());
        }
        let path = doc.path.clone();
        let session = Session {
            docs,
            root: uri(&dir)?,
            project,
            document,
            point: (line, column),
            query,
        };
        let mut child = Command::new("rust-analyzer")
            .current_dir(&dir)
            .env("CARGO_NET_OFFLINE", "true")
            .env_remove("RUST_LOG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "Rust Analyzer unavailable")?;
        let input = child.stdin.take().expect("piped stdin");
        let output = BufReader::new(child.stdout.take().expect("piped stdout"));
        let (tx, rx) = mpsc::sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("rust-graph".into())
            .spawn(move || {
                let _ = tx.send(exchange(input, output, session));
            });
        let result = if worker.is_ok() {
            rx.recv_timeout(Duration::from_secs(25))
                .unwrap_or_else(|_| Err("Rust Analyzer graph timed out or exited".into()))
        } else {
            Err("graph worker unavailable".into())
        };
        let _ = child.kill();
        let _ = child.wait();
        let mut result = result?;
        result["path"] = json!(path);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::Registry;
    #[test]
    fn snapshot_denies_sensitive_missing_large_and_excess_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("lib.rs"), "fn ok() {}").unwrap();
        std::fs::write(root.join(".env.rs"), "secret").unwrap();
        std::fs::write(root.join("large.rs"), vec![b'x'; SOURCE_CAP as usize + 1]).unwrap();
        let registry = Registry::new(temp.path().join("state"));
        let grant = registry.grant(&root).unwrap();
        let reader = LocalReader::from_registry(&registry, &grant.workspace_id).unwrap();
        for path in [".env.rs", "../outside.rs", "missing.rs", "large.rs"] {
            let dest = tempfile::tempdir().unwrap();
            assert!(snapshot(&reader, "lib.rs", "lib.rs", &[path.into()], dest.path()).is_err());
        }
        let dest = tempfile::tempdir().unwrap();
        assert!(
            snapshot(
                &reader,
                "lib.rs",
                "lib.rs",
                &vec!["lib.rs".into(); FILES],
                dest.path()
            )
            .is_err()
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("lib.rs"), root.join("link.rs")).unwrap();
            assert!(read_source(&reader, "link.rs", TOTAL).is_err());
        }
    }

    #[test]
    fn graph_filters_unknown_uris_and_invalid_ranges() {
        let docs = BTreeMap::from([(
            "file:///snapshot".into(),
            Document {
                path: "src/lib.rs".into(),
                text: "fn x() {}".into(),
            },
        )]);
        let range = json!({"start":{"line":0,"character":3},"end":{"line":0,"character":4}});
        let result = json!([{"uri":"file:///outside","range":range},{"uri":"file:///snapshot","range":range}]);
        let (matches, truncated) = locations(&result, &docs);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["path"], "src/lib.rs");
        assert!(!truncated);
        let prepared = json!({"uri":"file:///snapshot","name":"x","kind":12,"range":range,"selectionRange":range});
        let (matches, _) = calls(
            &json!([{"to":prepared,"fromRanges":[range]}]),
            &prepared,
            &docs,
            false,
        );
        assert_eq!(matches[0]["callSites"]["path"], "src/lib.rs");
    }

    #[test]
    #[ignore = "requires locally installed rust-analyzer"]
    fn real_rust_analyzer_cross_file_graph() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            root.join("lib.rs"),
            "mod util;\npub fn caller() -> i32 { util::answer() }\n",
        )
        .unwrap();
        std::fs::write(root.join("util.rs"), "pub fn answer() -> i32 { 42 }\n").unwrap();
        let registry = Registry::new(temp.path().join("state"));
        let grant = registry.grant(&root).unwrap();
        let reader = LocalReader::from_registry(&registry, &grant.workspace_id).unwrap();
        let definition = reader
            .rust_graph(
                "lib.rs",
                "lib.rs",
                2,
                32,
                RustGraphQuery::Definition,
                &["util.rs".into()],
            )
            .unwrap();
        assert!(
            definition["matches"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["path"] == "util.rs"),
            "{definition}"
        );
        let refs = reader
            .rust_graph("lib.rs", "util.rs", 1, 9, RustGraphQuery::References, &[])
            .unwrap();
        assert!(
            refs["matches"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["path"] == "lib.rs"),
            "{refs}"
        );
        let incoming = reader
            .rust_graph("lib.rs", "util.rs", 1, 9, RustGraphQuery::Callers, &[])
            .unwrap();
        assert!(
            incoming["matches"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["name"] == "caller"),
            "{incoming}"
        );
        let outgoing = reader
            .rust_graph(
                "lib.rs",
                "lib.rs",
                2,
                8,
                RustGraphQuery::Callees,
                &["util.rs".into()],
            )
            .unwrap();
        assert!(
            outgoing["matches"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["name"] == "answer"),
            "{outgoing}"
        );
        assert!(
            reader
                .rust_graph(
                    "lib.rs",
                    "../outside.rs",
                    1,
                    1,
                    RustGraphQuery::Definition,
                    &[]
                )
                .is_err()
        );
    }
}
