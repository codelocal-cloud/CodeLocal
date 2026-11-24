//! Bounded LSP framing and single-file Rust Analyzer client.
//! Manual local CLI only; the installed analyzer is trusted host software.
use super::{LocalReader, bounded_bytes, open_beneath, validated_segments};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

mod multi;
pub use multi::RustGraphQuery;

const SOURCE_CAP: u64 = 256 * 1024;
const MESSAGE_CAP: usize = 2 * 1024 * 1024;
const RESULT_CAP: usize = 200;
const HOVER_CAP: usize = 8192;

#[derive(Clone, Copy, Debug)]
pub enum RustLspQuery {
    Symbols,
    Diagnostics,
    Definition(u64, u64),
    References(u64, u64),
    Hover(u64, u64),
}

impl RustLspQuery {
    fn point(self) -> Option<(u64, u64)> {
        match self {
            Self::Symbols | Self::Diagnostics => None,
            Self::Definition(l, c) | Self::References(l, c) | Self::Hover(l, c) => Some((l, c)),
        }
    }
    fn method(self) -> &'static str {
        match self {
            Self::Symbols => "textDocument/documentSymbol",
            Self::Diagnostics => "textDocument/diagnostic",
            Self::Definition(..) => "textDocument/definition",
            Self::References(..) => "textDocument/references",
            Self::Hover(..) => "textDocument/hover",
        }
    }
}

fn send(writer: &mut impl Write, value: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|_| "LSP encode failed")?;
    if bytes.len() > MESSAGE_CAP {
        return Err("LSP request exceeds limit".into());
    }
    write!(writer, "Content-Length: {}\r\n\r\n", bytes.len())
        .and_then(|_| writer.write_all(&bytes))
        .and_then(|_| writer.flush())
        .map_err(|_| "LSP write failed".into())
}

fn receive(reader: &mut impl BufRead) -> Result<Value, String> {
    let mut length = None;
    let mut headers = 0;
    loop {
        let mut line = Vec::new();
        let n = reader
            .by_ref()
            .take(4097)
            .read_until(b'\n', &mut line)
            .map_err(|_| "LSP header read failed")?;
        headers += n;
        if n == 0 || headers > 4096 || !line.ends_with(b"\r\n") {
            return Err("invalid LSP header".into());
        }
        if line == b"\r\n" {
            break;
        }
        let header = std::str::from_utf8(&line).map_err(|_| "invalid LSP header")?;
        let (name, raw) = header
            .trim_end()
            .split_once(':')
            .ok_or("invalid LSP header")?;
        if name.eq_ignore_ascii_case("Content-Length") {
            if length.is_some() {
                return Err("duplicate LSP Content-Length".into());
            }
            let size = raw
                .trim()
                .parse::<usize>()
                .map_err(|_| "invalid LSP length")?;
            if size == 0 || size > MESSAGE_CAP {
                return Err("LSP response exceeds limit".into());
            }
            length = Some(size);
        }
    }
    let mut body = vec![0; length.ok_or("missing LSP Content-Length")?];
    reader
        .read_exact(&mut body)
        .map_err(|_| "truncated LSP body")?;
    serde_json::from_slice(&body).map_err(|_| "invalid LSP JSON".into())
}

fn request(
    input: &mut impl Write,
    output: &mut impl BufRead,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    send(
        input,
        &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
    )?;
    for _ in 0..256 {
        let msg = receive(output)?;
        if msg["jsonrpc"] != "2.0" {
            return Err("invalid LSP protocol version".into());
        }
        if msg.get("method").is_some() {
            if let Some(server_id) = msg.get("id") {
                // No server-requested execution, edits, or access to client configuration.
                let reply = match msg["method"].as_str() {
                    Some("window/workDoneProgress/create" | "client/registerCapability") => {
                        json!({"jsonrpc":"2.0","id":server_id,"result":null})
                    }
                    _ => {
                        json!({"jsonrpc":"2.0","id":server_id,"error":{"code":-32601,"message":"Unsupported client request"}})
                    }
                };
                send(input, &reply)?;
            }
            continue;
        }
        if msg["id"] == id {
            if msg.get("error").is_some() {
                return Err(format!(
                    "Rust Analyzer rejected {method} (code {})",
                    msg["error"]["code"].as_i64().unwrap_or(-32603)
                ));
            }
            return msg
                .get("result")
                .cloned()
                .ok_or_else(|| "missing LSP result".into());
        }
    }
    Err("LSP message budget exceeded".into())
}

fn uri(path: &Path) -> Result<String, String> {
    url::Url::from_file_path(path)
        .map(|url| url.to_string())
        .map_err(|_| "invalid temporary LSP path".into())
}

fn position(value: &Value) -> Option<(u64, u64)> {
    Some((value["line"].as_u64()?, value["character"].as_u64()?))
}

fn valid_position(text: &str, line: u64, column: u64) -> bool {
    let Ok(line) = usize::try_from(line) else {
        return false;
    };
    let Some(text) = text.split('\n').nth(line) else {
        return false;
    };
    let text = text.strip_suffix('\r').unwrap_or(text);
    let mut offset = 0u64;
    if column == 0 {
        return true;
    }
    for c in text.chars() {
        offset += c.len_utf16() as u64;
        if offset == column {
            return true;
        }
        if offset > column {
            return false;
        }
    }
    false
}

fn safe_range(value: &Value, text: &str) -> Option<Value> {
    let start = position(&value["start"])?;
    let end = position(&value["end"])?;
    if start > end || !valid_position(text, start.0, start.1) || !valid_position(text, end.0, end.1)
    {
        return None;
    }
    Some(
        json!({"start":{"line":start.0+1,"column":start.1+1},"end":{"line":end.0+1,"column":end.1+1}}),
    )
}

fn collect_symbols(
    list: &[Value],
    text: &str,
    out: &mut Vec<Value>,
    depth: usize,
    truncated: &mut bool,
) {
    if depth > 32 {
        *truncated = true;
        return;
    }
    for item in list {
        if out.len() >= RESULT_CAP {
            *truncated = true;
            return;
        }
        if let (Some(name), Some(kind), Some(range)) = (
            item["name"].as_str(),
            item["kind"].as_u64(),
            safe_range(&item["selectionRange"], text),
        ) && !name.is_empty()
            && name.len() <= 256
            && !name.chars().any(char::is_control)
            && (1..=26).contains(&kind)
        {
            out.push(json!({"name":name,"kind":kind,"range":range,"depth":depth}));
        }
        if let Some(children) = item["children"].as_array() {
            collect_symbols(children, text, out, depth + 1, truncated);
        }
    }
}

fn definitions(result: &Value, document: &str, text: &str) -> (Vec<Value>, bool) {
    let mut matches = Vec::new();
    let mut truncated = false;
    let items = result
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(result));
    for item in items {
        let (target, range) = if item.get("targetUri").is_some() {
            (&item["targetUri"], &item["targetSelectionRange"])
        } else {
            (&item["uri"], &item["range"])
        };
        if target.as_str() != Some(document) {
            continue;
        }
        if let Some(range) = safe_range(range, text) {
            if matches.len() >= RESULT_CAP {
                truncated = true;
                break;
            }
            matches.push(range);
        }
    }
    (matches, truncated)
}

// Hover is local-only text, never interpreted as HTML or executable instructions.
// Strip control characters (except line breaks/tabs), and bound UTF-8 output.
fn hover_result(result: &Value, text: &str) -> (Vec<Value>, bool) {
    if result.is_null() {
        return (Vec::new(), false);
    }
    let contents = &result["contents"];
    let items = contents
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(std::slice::from_ref(contents));
    let mut body = String::new();
    let mut truncated = false;
    for item in items {
        let Some(value) = item.as_str().or_else(|| item["value"].as_str()) else {
            continue;
        };
        for ch in value.chars().chain(std::iter::once('\n')) {
            if ch.is_control() && !matches!(ch, '\n' | '\t') {
                continue;
            }
            if body.len() + ch.len_utf8() > HOVER_CAP {
                truncated = true;
                break;
            }
            body.push(ch);
        }
        if truncated {
            break;
        }
    }
    if body.trim().is_empty() {
        return (Vec::new(), truncated);
    }
    let range = if result.get("range").is_some() {
        let Some(range) = safe_range(&result["range"], text) else {
            return (Vec::new(), truncated);
        };
        range
    } else {
        Value::Null
    };
    (
        vec![json!({"text":body.trim_end(),"range":range,"format":"plain_text"})],
        truncated,
    )
}

const DIAGNOSTIC_MESSAGE_CAP: usize = 2048;

fn diagnostic_items(value: &Value, text: &str) -> Result<(Vec<Value>, bool), String> {
    let items = value.as_array().ok_or("invalid LSP diagnostic items")?;
    let mut matches = Vec::new();
    let mut truncated = false;
    for item in items {
        if matches.len() >= RESULT_CAP {
            truncated = true;
            break;
        }
        let (Some(range), Some(message)) =
            (safe_range(&item["range"], text), item["message"].as_str())
        else {
            truncated = true;
            continue;
        };
        let mut bounded = String::new();
        let mut message_truncated = false;
        for ch in message.chars() {
            if ch.is_control() && !matches!(ch, '\n' | '\t') {
                continue;
            }
            if bounded.len() + ch.len_utf8() > DIAGNOSTIC_MESSAGE_CAP {
                message_truncated = true;
                break;
            }
            bounded.push(ch);
        }
        if bounded.trim().is_empty() {
            truncated = true;
            continue;
        }
        let severity = match item["severity"].as_u64() {
            Some(1) => "error",
            Some(2) => "warning",
            Some(3) => "information",
            Some(4) => "hint",
            _ => "unknown",
        };
        let code = if let Some(number) = item["code"].as_i64() {
            json!(number)
        } else if let Some(code) = item["code"].as_str().filter(|c| {
            !c.is_empty()
                && c.len() <= 128
                && c.chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':'))
        }) {
            json!(code)
        } else {
            Value::Null
        };
        truncated |= message_truncated;
        matches.push(json!({"range":range,"severity":severity,"message":bounded,
            "messageTruncated":message_truncated,"code":code}));
    }
    Ok((matches, truncated))
}

fn exchange(
    mut input: impl Write,
    mut output: impl BufRead,
    root: String,
    document: String,
    project: String,
    text: String,
    selection: (RustLspQuery, Option<(u64, u64)>),
) -> Result<Value, String> {
    let (query, point) = selection;
    let init = request(
        &mut input,
        &mut output,
        1,
        "initialize",
        json!({
            "processId":null,"rootUri":root,"workspaceFolders":[{"uri":root,"name":"isolated"}],
            "capabilities":{"general":{"positionEncodings":["utf-16"]},"textDocument":{"documentSymbol":{"hierarchicalDocumentSymbolSupport":true},"hover":{"contentFormat":["plaintext"]},"diagnostic":{"dynamicRegistration":false,"relatedDocumentSupport":false}}},
            "initializationOptions":{"linkedProjects":[project],"cargo":{"buildScripts":{"enable":false},"autoreload":false,"sysroot":null},
                "procMacro":{"enable":false},"checkOnSave":false,"diagnostics":{"enable":matches!(query,RustLspQuery::Diagnostics)}}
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
    send(
        &mut input,
        &json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":document,"languageId":"rust","version":1,"text":text}}}),
    )?;
    if matches!(query, RustLspQuery::Diagnostics)
        && init["capabilities"]["diagnosticProvider"].is_null()
    {
        return Err("Rust Analyzer does not advertise pull diagnostics".into());
    }
    let method = query.method();
    let mut params = json!({"textDocument":{"uri":document}});
    if matches!(query, RustLspQuery::Diagnostics)
        && let Some(identifier) = init["capabilities"]["diagnosticProvider"]["identifier"].as_str()
    {
        params["identifier"] = json!(identifier);
    }
    if let Some((line, column)) = point {
        params["position"] = json!({"line":line,"character":column});
    }
    if matches!(query, RustLspQuery::References(..)) {
        params["context"] = json!({"includeDeclaration":true});
    }
    // Rust Analyzer loads the synthetic project asynchronously. Retry transient
    // cancellations and empty point/diagnostic results during bounded startup.
    let mut result = Value::Null;
    for attempt in 0..8 {
        if attempt != 0 {
            std::thread::sleep(Duration::from_millis(250));
        }
        match request(&mut input, &mut output, 2 + attempt, method, params.clone()) {
            Ok(value) => {
                let diagnostics = matches!(query, RustLspQuery::Diagnostics);
                let empty = value.is_null()
                    || value.as_array().is_some_and(Vec::is_empty)
                    || (diagnostics && value["items"].as_array().is_some_and(Vec::is_empty));
                result = value;
                if (point.is_none() && !diagnostics) || !empty {
                    break;
                }
            }
            Err(error)
                if attempt < 7
                    && (error.ends_with("(code -32801)")
                        || error.ends_with("(code -32800)")
                        || error.ends_with("(code -32802)")) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
    let (matches, truncated) = if matches!(query, RustLspQuery::Diagnostics) {
        if result["kind"] != "full" {
            return Err("expected full LSP diagnostic report".into());
        }
        diagnostic_items(&result["items"], &text)?
    } else if matches!(query, RustLspQuery::Hover(..)) {
        hover_result(&result, &text)
    } else if point.is_some() {
        definitions(&result, &document, &text)
    } else {
        let mut symbols = Vec::new();
        let mut truncated = false;
        if !result.is_null() {
            collect_symbols(
                result.as_array().ok_or("invalid document symbol result")?,
                &text,
                &mut symbols,
                0,
                &mut truncated,
            );
        }
        (symbols, truncated)
    };
    let mut output = json!({"provider":"rust-analyzer","scope":"isolated_single_document","positionEncoding":"utf-16","matches":matches,"truncated":truncated});
    if matches!(query, RustLspQuery::Diagnostics) {
        output["coverage"] = json!("native_analyzer_snapshot");
        output["complete"] = json!(false);
    }
    Ok(output)
}

impl LocalReader {
    pub fn rust_lsp(&self, path: &str, point: Option<(u64, u64)>) -> Result<Value, String> {
        self.rust_lsp_query(
            path,
            point.map_or(RustLspQuery::Symbols, |(l, c)| {
                RustLspQuery::Definition(l, c)
            }),
        )
    }

    pub fn rust_lsp_query(&self, path: &str, query: RustLspQuery) -> Result<Value, String> {
        let segments = validated_segments(path).map_err(|e| e.to_string())?;
        let relative = segments.join("/");
        if !relative.ends_with(".rs") {
            return Err("only Rust .rs files are supported".into());
        }
        let file = open_beneath(&self.root, &segments).map_err(|e| e.to_string())?;
        let meta = file
            .metadata()
            .map_err(|_| "LSP source metadata unavailable")?;
        if !meta.is_file() {
            return Err("LSP source is not a regular file".into());
        }
        let bytes = bounded_bytes(file, meta.len(), SOURCE_CAP).map_err(|e| e.to_string())?;
        use sha2::{Digest, Sha256};
        let source_hash = hex::encode(Sha256::digest(&bytes));
        let text = String::from_utf8(bytes).map_err(|_| "LSP source must be UTF-8")?;
        if text.contains('\0') {
            return Err("binary source is unsupported".into());
        }
        let point = query
            .point()
            .map(|(line, col)| {
                let line = line.checked_sub(1).ok_or("line must be at least one")?;
                let col = col.checked_sub(1).ok_or("column must be at least one")?;
                if !valid_position(&text, line, col) {
                    return Err("position outside source or UTF-16 boundary");
                }
                Ok((line, col))
            })
            .transpose()?;
        let temp = tempfile::Builder::new()
            .prefix("codelocal-lsp-")
            .tempdir()
            .map_err(|_| "LSP temporary directory unavailable")?;
        let root =
            std::fs::canonicalize(temp.path()).map_err(|_| "LSP temporary root unavailable")?;
        let source = root.join("lib.rs");
        let project = root.join("rust-project.json");
        std::fs::write(&source, &text).map_err(|_| "LSP temporary source write failed")?;
        let project = if matches!(query, RustLspQuery::Diagnostics) {
            let manifest = root.join("Cargo.toml");
            std::fs::write(&manifest, "[package]\nname = \"codelocal_lsp_snapshot\"\nversion = \"0.0.0\"\nedition = \"2024\"\nautobins = false\nbuild = false\n[lib]\npath = \"lib.rs\"\n[workspace]\n")
                .map_err(|_| "LSP synthetic manifest write failed")?;
            manifest
        } else {
            std::fs::write(&project,json!({"crates":[{"root_module":source,"edition":"2024","deps":[],"cfg":[],"env":{},"is_workspace_member":true}]}).to_string())
                .map_err(|_| "LSP temporary project write failed")?;
            project
        };
        let root_uri = uri(&root)?;
        let document = uri(&source)?;
        let project = project
            .to_str()
            .ok_or("invalid temporary project path")?
            .to_owned();
        let mut child = Command::new("rust-analyzer")
            .current_dir(&root)
            .env("CARGO_NET_OFFLINE", "true")
            .env_remove("RUST_LOG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(
                |_| "Rust Analyzer unavailable; install with rustup component add rust-analyzer",
            )?;
        let input = child.stdin.take().expect("piped stdin");
        let output = BufReader::new(child.stdout.take().expect("piped stdout"));
        let (tx, rx) = mpsc::sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("rust-lsp".into())
            .spawn(move || {
                let _ = tx.send(exchange(
                    input,
                    output,
                    root_uri,
                    document,
                    project,
                    text,
                    (query, point),
                ));
            });
        let result = match worker {
            Ok(_) => rx
                .recv_timeout(Duration::from_secs(25))
                .unwrap_or_else(|_| Err("Rust Analyzer timed out or exited".into())),
            Err(_) => Err("LSP worker unavailable".into()),
        };
        // Always reap the child, including timeouts and protocol errors.
        let _ = child.kill();
        let _ = child.wait();
        let mut result = result?;
        result["path"] = json!(relative);
        result["contentHash"] = json!(source_hash);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires locally installed rust-analyzer; run explicitly"]
    fn real_rust_analyzer_single_document() {
        use crate::workspace::Registry;
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(
            project.join("main.rs"),
            "fn answer() -> i32 { 42 }\nfn caller() -> i32 { answer() }\n",
        )
        .unwrap();
        let registry = Registry::new(temp.path().join("state"));
        let grant = registry.grant(&project).unwrap();
        let reader = LocalReader::from_registry(&registry, &grant.workspace_id).unwrap();
        let symbols = reader.rust_lsp("main.rs", None).unwrap();
        assert!(
            symbols["matches"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["name"] == "answer"),
            "{symbols}"
        );
        let definition = reader.rust_lsp("main.rs", Some((2, 22))).unwrap();
        assert!(
            definition["matches"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["start"]["line"] == 1),
            "{definition}"
        );
        let references = reader
            .rust_lsp_query("main.rs", RustLspQuery::References(2, 22))
            .unwrap();
        let locations = references["matches"].as_array().unwrap();
        assert!(
            locations.iter().any(|v| v["start"]["line"] == 1),
            "{references}"
        );
        assert!(
            locations.iter().any(|v| v["start"]["line"] == 2),
            "{references}"
        );
        let hover = reader
            .rust_lsp_query("main.rs", RustLspQuery::Hover(2, 22))
            .unwrap();
        assert!(
            hover["matches"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("answer") && text.contains("i32"))),
            "{hover}"
        );
        assert!(reader.rust_lsp("../outside.rs", None).is_err());
        assert!(reader.rust_lsp("main.rs", Some((99, 1))).is_err());
    }

    #[test]
    #[ignore = "requires locally installed rust-analyzer; run explicitly"]
    fn real_rust_analyzer_diagnostics() {
        use crate::workspace::Registry;
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(project.join("broken.rs"), "fn broken() { let x = ; }\n").unwrap();
        std::fs::write(project.join("typed.rs"), "pub fn typed() -> i32 { true }\n").unwrap();
        std::fs::write(project.join("clean.rs"), "pub fn clean() -> i32 { 42 }\n").unwrap();
        let registry = Registry::new(temp.path().join("state"));
        let grant = registry.grant(&project).unwrap();
        let reader = LocalReader::from_registry(&registry, &grant.workspace_id).unwrap();
        let result = reader
            .rust_lsp_query("broken.rs", RustLspQuery::Diagnostics)
            .unwrap();
        assert!(
            result["matches"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["severity"] == "error"),
            "{result}"
        );
        let typed = reader
            .rust_lsp_query("typed.rs", RustLspQuery::Diagnostics)
            .unwrap();
        assert!(
            typed["matches"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["severity"] == "error"),
            "{typed}"
        );
        let clean = reader
            .rust_lsp_query("clean.rs", RustLspQuery::Diagnostics)
            .unwrap();
        assert!(
            clean["matches"]
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v["severity"] != "error"),
            "{clean}"
        );
        assert_eq!(clean["complete"], false);
    }

    #[test]
    fn diagnostics_are_bounded_normalized_and_range_checked() {
        let range = json!({"start":{"line":0,"character":0},"end":{"line":0,"character":1}});
        let items = json!([
            {"range":range,"message":"syntax error","severity":1,"code":"syntax-error"},
            {"range":range,"message":format!("x\u{001b}{}", "😀".repeat(1000)),"severity":2,"code":123},
            {"range":range,"message":"info","severity":3},
            {"range":range,"message":"hint","severity":4},
            {"range":range,"message":"unknown"},
            {"range":{"start":{"line":99,"character":0},"end":{"line":99,"character":1}},"message":"invalid"}
        ]);
        let (matches, truncated) = diagnostic_items(&items, "x").unwrap();
        assert_eq!(matches.len(), 5);
        assert_eq!(matches[0]["severity"], "error");
        assert_eq!(matches[0]["code"], "syntax-error");
        assert_eq!(matches[1]["severity"], "warning");
        assert_eq!(matches[1]["code"], 123);
        assert!(matches[1]["message"].as_str().unwrap().len() <= DIAGNOSTIC_MESSAGE_CAP);
        assert!(!matches[1]["message"].as_str().unwrap().contains('\u{001b}'));
        assert_eq!(matches[1]["messageTruncated"], true);
        assert_eq!(matches[2]["severity"], "information");
        assert_eq!(matches[3]["severity"], "hint");
        assert_eq!(matches[4]["severity"], "unknown");
        assert!(truncated);
        let many = Value::Array(vec![items[0].clone(); RESULT_CAP + 1]);
        let (matches, truncated) = diagnostic_items(&many, "x").unwrap();
        assert_eq!(matches.len(), RESULT_CAP);
        assert!(truncated);
        assert!(diagnostic_items(&Value::Null, "x").is_err());
    }

    #[test]
    fn hover_text_is_bounded_and_range_checked() {
        let value = json!({"contents":{"kind":"plaintext","value":format!("x\u{001b}{}", "😀".repeat(3000))}});
        let (matches, truncated) = hover_result(&value, "x");
        assert!(truncated);
        let body = matches[0]["text"].as_str().unwrap();
        assert!(body.len() <= HOVER_CAP);
        assert!(!body.contains('\u{001b}'));
        let invalid = json!({"contents":"example","range":{"start":{"line":1,"character":0},"end":{"line":1,"character":1}}});
        assert!(hover_result(&invalid, "x").0.is_empty());
        assert!(hover_result(&Value::Null, "x").0.is_empty());
    }

    #[test]
    fn framing_limits_and_utf16_validation() {
        let mut bytes = Vec::new();
        let value = json!({"jsonrpc":"2.0","id":1,"result":[]});
        send(&mut bytes, &value).unwrap();
        assert_eq!(
            receive(&mut BufReader::new(bytes.as_slice())).unwrap(),
            value
        );
        for bad in [
            "Content-Length: 99999999\r\n\r\n",
            "Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}",
            "Content-Length: 5\r\n\r\n{}",
        ] {
            assert!(receive(&mut BufReader::new(bad.as_bytes())).is_err());
        }
        assert!(valid_position("a😀b", 0, 3));
        assert!(!valid_position("a😀b", 0, 2));
        assert!(!valid_position("a😀b", 1, 0));
    }
    #[test]
    fn definition_results_are_same_document_and_bounded() {
        let range = json!({"start":{"line":0,"character":0},"end":{"line":0,"character":1}});
        let items = json!([{"uri":"file:///outside","range":range},{"uri":"file:///snapshot","range":range},
            {"uri":"file:///snapshot","range":{"start":{"line":99,"character":0},"end":{"line":99,"character":1}}}]);
        let (matches, truncated) = definitions(&items, "file:///snapshot", "x");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["start"]["line"], 1);
        assert!(!truncated);
    }
}
