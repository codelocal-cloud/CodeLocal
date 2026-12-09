//! Local-only MCP JSON-RPC stdio server for Rust beta.
//! No network listener, remote execution, terminal, or cloud access.
//! Workspace reads and Git writes require a grant and exact one-use approval;
//! Git push contacts only a remote already configured in that workspace.
use crate::{
    approvals::{ApprovalStore, Decision, fresh_session},
    localfs::{LocalReader, RustGraphQuery, RustLspQuery},
    workspace::Registry,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Read, Write};

const MAX_INPUT: u64 = 256 * 1024;
const PROTOCOL_VERSION: &str = "2025-06-18";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MapInput {
    workspace_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GitStageInput {
    workspace_id: String,
    paths: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GitCommitInput {
    workspace_id: String,
    message: String,
    expected_paths: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GitPushInput {
    workspace_id: String,
    remote: Option<String>,
    branch: Option<String>,
    approved_destination: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReadInput {
    workspace_id: String,
    path: String,
    start_line: Option<usize>,
    end_line: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReadManyInput {
    workspace_id: String,
    paths: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SearchInput {
    workspace_id: String,
    query: String,
    mode: String,
    max_results: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SymbolInput {
    workspace_id: String,
    query: String,
    max_results: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DependencyInput {
    workspace_id: String,
    max_results: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SemanticInput {
    workspace_id: String,
    path: String,
    action: String,
    line: Option<u64>,
    column: Option<u64>,
}

impl SemanticInput {
    fn query(&self) -> Result<RustLspQuery, String> {
        match (self.action.as_str(), self.line, self.column) {
            ("symbols", None, None) => Ok(RustLspQuery::Symbols),
            ("diagnostics", None, None) => Ok(RustLspQuery::Diagnostics),
            ("definition", Some(l), Some(c)) if l > 0 && c > 0 => {
                Ok(RustLspQuery::Definition(l, c))
            }
            ("references", Some(l), Some(c)) if l > 0 && c > 0 => {
                Ok(RustLspQuery::References(l, c))
            }
            ("hover", Some(l), Some(c)) if l > 0 && c > 0 => Ok(RustLspQuery::Hover(l, c)),
            _ => Err("invalid semantic action or position".into()),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GraphInput {
    workspace_id: String,
    root_path: String,
    path: String,
    action: String,
    line: u64,
    column: u64,
    #[serde(default)]
    additional_paths: Vec<String>,
}

impl GraphInput {
    fn query(&self) -> Result<RustGraphQuery, String> {
        if self.line == 0 || self.column == 0 || self.additional_paths.len() > 30 {
            return Err("invalid graph position or path count".into());
        }
        match self.action.as_str() {
            "definition" => Ok(RustGraphQuery::Definition),
            "references" => Ok(RustGraphQuery::References),
            "callers" => Ok(RustGraphQuery::Callers),
            "callees" => Ok(RustGraphQuery::Callees),
            _ => Err("invalid graph action".into()),
        }
    }
}

fn semantic_tool(name: &str) -> bool {
    matches!(
        name,
        "codelocal_rust_semantic"
            | "codelocal_rust_graph"
            | "codelocal_brain_context"
            | "codelocal_brain_memories"
            | "codelocal_brain_experiences"
    )
}

fn catalog(semantic: bool) -> Value {
    let mut tools = json!([
        {
            "name":"codelocal_workspace_list",
            "description":"List explicitly granted beta workspace IDs and names without local paths",
            "inputSchema":{"type":"object","properties":{},"additionalProperties":false},
            "annotations":{"readOnlyHint":true}
        },
        {
            "name":"codelocal_agent_overview",
            "description":"Read aggregate historical agent and verification checkpoint counts for an explicitly granted workspace after exact local human approval. No execution, plan content or current-tree verification.",
            "inputSchema":{"type":"object","properties":{"workspaceId":{"type":"string"}},"required":["workspaceId"],"additionalProperties":false},
            "annotations":{"readOnlyHint":true}
        },
        {
            "name":"codelocal_verification_status",
            "description":"Read the current grant's historical verification checkpoint after exact local human approval; never launches a process or asserts current source/task verification",
            "inputSchema":{"type":"object","properties":{"workspaceId":{"type":"string"}},"required":["workspaceId"],"additionalProperties":false},
            "annotations":{"readOnlyHint":true}
        },
        {
            "name":"codelocal_git_revision",
            "description":"Read root checkout HEAD/branch reference after exact local human approval; no Git process, object verification, working tree status or mutations",
            "inputSchema":{"type":"object","properties":{"workspaceId":{"type":"string"}},"required":["workspaceId"],"additionalProperties":false},
            "annotations":{"readOnlyHint":true}
        },
        {
            "name":"codelocal_git_status",
            "description":"Read the current branch and staged, unstaged and untracked file counts in a granted root checkout; file paths are not returned",
            "inputSchema":{"type":"object","properties":{"workspaceId":{"type":"string"}},"required":["workspaceId"],"additionalProperties":false},
            "annotations":{"readOnlyHint":true}
        },
        {
            "name":"codelocal_git_stage",
            "description":"Stage only the explicitly listed workspace-relative paths after exact one-use human approval; credential and runtime paths are rejected",
            "inputSchema":{"type":"object","properties":{"workspaceId":{"type":"string"},"paths":{"type":"array","minItems":1,"maxItems":100,"items":{"type":"string","minLength":1,"maxLength":4096}}},"required":["workspaceId","paths"],"additionalProperties":false},
            "annotations":{"readOnlyHint":false,"destructiveHint":true}
        },
        {
            "name":"codelocal_git_commit",
            "description":"Commit already-staged changes after exact one-use human approval. Automatically adds one CodeLocal AI Co-authored-by trailer and preserves the configured human author/committer",
            "inputSchema":{"type":"object","properties":{"workspaceId":{"type":"string"},"message":{"type":"string","minLength":1,"maxLength":5000},"expectedPaths":{"type":"array","minItems":1,"maxItems":100,"items":{"type":"string","minLength":1,"maxLength":4096}}},"required":["workspaceId","message","expectedPaths"],"additionalProperties":false},
            "annotations":{"readOnlyHint":false,"destructiveHint":true}
        },
        {
            "name":"codelocal_git_push",
            "description":"Push the named local branch to one configured HTTPS/SSH destination after exact one-use human approval; the sanitized destination is pinned into the approval request. Force push and custom transports are blocked",
            "inputSchema":{"type":"object","properties":{"workspaceId":{"type":"string"},"remote":{"type":"string","minLength":1,"maxLength":128},"branch":{"type":"string","minLength":1,"maxLength":512},"approvedDestination":{"type":"string","description":"Resolved, sanitized destination pinned into the local approval request"}},"required":["workspaceId"],"additionalProperties":false},
            "annotations":{"readOnlyHint":false,"destructiveHint":true,"openWorldHint":true}
        },
        {
            "name":"codelocal_project_map",
            "description":"Scan a granted workspace for bounded project structure, language counts, manifest and entrypoint paths after human approval; no file contents",
            "inputSchema":{"type":"object","properties":{"workspaceId":{"type":"string"}},
                "required":["workspaceId"],"additionalProperties":false},
            "annotations":{"readOnlyHint":true}
        },
        {
            "name":"codelocal_symbol_search",
            "description":"Find exact ASCII declaration names in a bounded lexical workspace scan after human approval; not semantic LSP results",
            "inputSchema":{"type":"object","properties":{
                "workspaceId":{"type":"string"},"query":{"type":"string","minLength":1,"maxLength":128},
                "maxResults":{"type":"integer","minimum":1,"maximum":200}},
                "required":["workspaceId","query"],"additionalProperties":false},
            "annotations":{"readOnlyHint":true}
        },
        {
            "name":"codelocal_dependency_map",
            "description":"Return bounded lexical import candidates after human approval; only JS/TS relative paths resolve to candidates, not compiler-proven dependencies",
            "inputSchema":{"type":"object","properties":{
                "workspaceId":{"type":"string"},"maxResults":{"type":"integer","minimum":1,"maximum":200}},
                "required":["workspaceId"],"additionalProperties":false},
            "annotations":{"readOnlyHint":true}
        },
        {
            "name":"codelocal_local_info",
            "description":"Inspect file metadata and SHA-256 inside a granted local workspace",
            "inputSchema":{
                "type":"object",
                "properties":{"workspaceId":{"type":"string"},"path":{"type":"string"}},
                "required":["workspaceId","path"],"additionalProperties":false
            },
            "annotations":{"readOnlyHint":true}
        },
        {
            "name":"codelocal_local_read",
            "description":"Read bounded UTF-8 content or 1-based inclusive lines in a granted workspace",
            "inputSchema":{
                "type":"object",
                "properties":{
                    "workspaceId":{"type":"string"},"path":{"type":"string"},
                    "startLine":{"type":"integer","minimum":1},
                    "endLine":{"type":"integer","minimum":1}
                },
                "required":["workspaceId","path"],"additionalProperties":false
            },
            "annotations":{"readOnlyHint":true}
        },
        {
            "name":"codelocal_local_read_many",
            "description":"Read up to 20 granted local files in one bounded operation, after one exact human approval (2 MiB/file and 8 MiB total)",
            "inputSchema":{
                "type":"object",
                "properties":{
                    "workspaceId":{"type":"string"},
                    "paths":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":20}
                },
                "required":["workspaceId","paths"],"additionalProperties":false
            },
            "annotations":{"readOnlyHint":true}
        },
        {
            "name":"codelocal_local_search",
            "description":"Search filenames or fixed UTF-8 text with gitignore and sensitive-path filtering",
            "inputSchema":{
                "type":"object",
                "properties":{
                    "workspaceId":{"type":"string"},
                    "query":{"type":"string"},
                    "mode":{"type":"string","enum":["files","text"]},
                    "maxResults":{"type":"integer","minimum":1,"maximum":200}
                },
                "required":["workspaceId","query","mode"],"additionalProperties":false
            },
            "annotations":{"readOnlyHint":true}
        }
    ]);
    if semantic {
        let extra = json!([
            {"name":"codelocal_brain_experiences",
             "description":"Read hash-revalidated historical local Agent outcomes with exact human approval. No execution or mutation replay.",
             "inputSchema":{"type":"object","properties":{"workspaceId":{"type":"string"},"maxResults":{"type":"integer","minimum":1,"maximum":32}},"required":["workspaceId"],"additionalProperties":false},
             "annotations":{"readOnlyHint":true}},
            {"name":"codelocal_brain_memories",
             "description":"Read manually recorded source observations after fresh hash and lexical evidence validation. Exact human approval required; no memory writes.",
             "inputSchema":{"type":"object","properties":{
                 "workspaceId":{"type":"string"},"maxResults":{"type":"integer","minimum":1,"maximum":32}},
                 "required":["workspaceId"],"additionalProperties":false},
             "annotations":{"readOnlyHint":true}},
            {"name":"codelocal_brain_context",
             "description":"Rank fresh, granted workspace source candidates by lexical evidence. Exact human approval required; no source bodies or semantic relevance claim.",
             "inputSchema":{"type":"object","properties":{
                 "workspaceId":{"type":"string"},"query":{"type":"string","minLength":1,"maxLength":128},
                 "maxResults":{"type":"integer","minimum":1,"maximum":32}},
                 "required":["workspaceId","query"],"additionalProperties":false},
             "annotations":{"readOnlyHint":true}},
            {"name":"codelocal_rust_semantic",
             "description":"Opt-in local Rust Analyzer snapshot: symbols, diagnostics, same-file definition, references and hover. Requires exact human approval; not a complete compiler check.",
             "inputSchema":{"type":"object","properties":{
                 "workspaceId":{"type":"string"},"path":{"type":"string"},
                 "action":{"type":"string","enum":["symbols","diagnostics","definition","references","hover"]},
                 "line":{"type":"integer","minimum":1},"column":{"type":"integer","minimum":1}},
                 "required":["workspaceId","path","action"],"additionalProperties":false},
             "annotations":{"readOnlyHint":true}},
            {"name":"codelocal_rust_graph",
             "description":"Opt-in local Rust Analyzer graph over explicitly selected Rust files. Positions are 1-based UTF-16; exact human approval is required. Partial graph only.",
             "inputSchema":{"type":"object","properties":{
                 "workspaceId":{"type":"string"},"rootPath":{"type":"string"},"path":{"type":"string"},
                 "action":{"type":"string","enum":["definition","references","callers","callees"]},
                 "line":{"type":"integer","minimum":1},"column":{"type":"integer","minimum":1},
                 "additionalPaths":{"type":"array","items":{"type":"string"},"maxItems":30}},
                 "required":["workspaceId","rootPath","path","action","line","column"],"additionalProperties":false},
             "annotations":{"readOnlyHint":true}}
        ]);
        tools.as_array_mut().expect("catalog array").extend(
            extra
                .as_array()
                .expect("semantic catalog array")
                .iter()
                .cloned(),
        );
    }
    tools
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}
fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
fn tool_reply(value: Result<Value, String>) -> Value {
    match value {
        Ok(data) => json!({"content":[{"type":"text","text":data.to_string()}],"isError":false}),
        Err(message) => json!({"content":[{"type":"text","text":message}],"isError":true}),
    }
}
fn call(name: &str, arguments: Value, registry: &Registry) -> Result<Value, String> {
    match name {
        "codelocal_workspace_list" => {
            if arguments.as_object().is_none_or(|v| !v.is_empty()) {
                return Err("workspace list does not take arguments".into());
            }
            let grants = registry
                .list()
                .map_err(|_| "beta workspace registry unavailable")?;
            Ok(json!({"workspaces":grants.iter().map(|w| json!({
                "workspaceId":w.workspace_id,"workspaceName":w.workspace_name
            })).collect::<Vec<_>>()}))
        }
        "codelocal_agent_overview" => {
            #[cfg(unix)]
            {
                let input: MapInput = serde_json::from_value(arguments)
                    .map_err(|_| "invalid agent overview arguments")?;
                let reader = LocalReader::from_registry(registry, &input.workspace_id)
                    .map_err(|e| e.to_string())?;
                reader.agent_overview()
            }
            #[cfg(not(unix))]
            Err("durable agent checkpoints currently require Unix".into())
        }
        "codelocal_verification_status" => {
            #[cfg(unix)]
            {
                let input: MapInput = serde_json::from_value(arguments)
                    .map_err(|_| "invalid verification status arguments")?;
                let reader = LocalReader::from_registry(registry, &input.workspace_id)
                    .map_err(|e| e.to_string())?;
                reader.verification_status()
            }
            #[cfg(not(unix))]
            Err("durable verification checkpoints currently require Unix".into())
        }
        "codelocal_git_revision" => {
            let input: MapInput =
                serde_json::from_value(arguments).map_err(|_| "invalid Git revision arguments")?;
            let reader = LocalReader::from_registry(registry, &input.workspace_id)
                .map_err(|e| e.to_string())?;
            serde_json::to_value(reader.git_revision()?)
                .map_err(|_| "could not serialize Git revision".into())
        }
        "codelocal_git_status" => {
            let input: MapInput =
                serde_json::from_value(arguments).map_err(|_| "invalid Git status arguments")?;
            let reader = LocalReader::from_registry(registry, &input.workspace_id)
                .map_err(|e| e.to_string())?;
            serde_json::to_value(reader.git_status()?)
                .map_err(|_| "could not serialize Git status".into())
        }
        "codelocal_git_stage" => {
            let input: GitStageInput =
                serde_json::from_value(arguments).map_err(|_| "invalid Git stage arguments")?;
            let reader = LocalReader::from_registry(registry, &input.workspace_id)
                .map_err(|e| e.to_string())?;
            serde_json::to_value(reader.git_stage(&input.paths)?)
                .map_err(|_| "could not serialize Git stage result".into())
        }
        "codelocal_git_commit" => {
            let input: GitCommitInput =
                serde_json::from_value(arguments).map_err(|_| "invalid Git commit arguments")?;
            let reader = LocalReader::from_registry(registry, &input.workspace_id)
                .map_err(|e| e.to_string())?;
            serde_json::to_value(reader.git_commit(&input.message, &input.expected_paths)?)
                .map_err(|_| "could not serialize Git commit result".into())
        }
        "codelocal_git_push" => {
            let input: GitPushInput =
                serde_json::from_value(arguments).map_err(|_| "invalid Git push arguments")?;
            let reader = LocalReader::from_registry(registry, &input.workspace_id)
                .map_err(|e| e.to_string())?;
            let (remote, branch, destination) =
                reader.resolve_push_target(input.remote.as_deref(), input.branch.as_deref())?;
            let approved_destination = input
                .approved_destination
                .as_deref()
                .ok_or("Git push approval is missing its resolved destination")?;
            if approved_destination != destination {
                return Err("Git push destination changed after approval".into());
            }
            serde_json::to_value(reader.git_push(&remote, &branch, approved_destination)?)
                .map_err(|_| "could not serialize Git push result".into())
        }
        "codelocal_project_map" => {
            let input: MapInput =
                serde_json::from_value(arguments).map_err(|_| "invalid project map arguments")?;
            let reader = LocalReader::from_registry(registry, &input.workspace_id)
                .map_err(|err| err.to_string())?;
            serde_json::to_value(reader.project_map().map_err(|err| err.to_string())?)
                .map_err(|_| "could not serialize project map".into())
        }
        "codelocal_symbol_search" => {
            let input: SymbolInput =
                serde_json::from_value(arguments).map_err(|_| "invalid symbol search arguments")?;
            let reader = LocalReader::from_registry(registry, &input.workspace_id)
                .map_err(|err| err.to_string())?;
            serde_json::to_value(
                reader
                    .find_symbols(&input.query, input.max_results.unwrap_or(100))
                    .map_err(|err| err.to_string())?,
            )
            .map_err(|_| "could not serialize symbol matches".into())
        }
        "codelocal_dependency_map" => {
            let input: DependencyInput = serde_json::from_value(arguments)
                .map_err(|_| "invalid dependency map arguments")?;
            let reader = LocalReader::from_registry(registry, &input.workspace_id)
                .map_err(|err| err.to_string())?;
            serde_json::to_value(
                reader
                    .dependency_map(input.max_results.unwrap_or(100))
                    .map_err(|err| err.to_string())?,
            )
            .map_err(|_| "could not serialize dependency candidates".into())
        }
        "codelocal_brain_experiences" => {
            #[cfg(unix)]
            {
                let input: DependencyInput = serde_json::from_value(arguments)
                    .map_err(|_| "invalid experience arguments")?;
                let reader = LocalReader::from_registry(registry, &input.workspace_id)
                    .map_err(|e| e.to_string())?;
                reader.brain_experiences(input.max_results.unwrap_or(8))
            }
            #[cfg(not(unix))]
            Err("local agent experience currently requires Unix".into())
        }
        "codelocal_brain_memories" => {
            let input: DependencyInput =
                serde_json::from_value(arguments).map_err(|_| "invalid brain memory arguments")?;
            let reader = LocalReader::from_registry(registry, &input.workspace_id)
                .map_err(|e| e.to_string())?;
            reader.brain_memories(input.max_results.unwrap_or(8))
        }
        "codelocal_brain_context" => {
            let input: SymbolInput =
                serde_json::from_value(arguments).map_err(|_| "invalid brain context arguments")?;
            let reader = LocalReader::from_registry(registry, &input.workspace_id)
                .map_err(|e| e.to_string())?;
            reader.brain_context(&input.query, input.max_results.unwrap_or(8))
        }
        "codelocal_rust_semantic" => {
            let input: SemanticInput =
                serde_json::from_value(arguments).map_err(|_| "invalid semantic arguments")?;
            let query = input.query()?;
            let reader = LocalReader::from_registry(registry, &input.workspace_id)
                .map_err(|e| e.to_string())?;
            reader.rust_lsp_query(&input.path, query)
        }
        "codelocal_rust_graph" => {
            let input: GraphInput =
                serde_json::from_value(arguments).map_err(|_| "invalid graph arguments")?;
            let query = input.query()?;
            let reader = LocalReader::from_registry(registry, &input.workspace_id)
                .map_err(|e| e.to_string())?;
            reader.rust_graph(
                &input.root_path,
                &input.path,
                input.line,
                input.column,
                query,
                &input.additional_paths,
            )
        }
        "codelocal_local_info" | "codelocal_local_read" => {
            let input: ReadInput =
                serde_json::from_value(arguments).map_err(|_| "invalid read arguments")?;
            let reader = LocalReader::from_registry(registry, &input.workspace_id)
                .map_err(|error| error.to_string())?;
            if name == "codelocal_local_info" {
                if input.start_line.is_some() || input.end_line.is_some() {
                    return Err("info accepts no line ranges".into());
                }
                serde_json::to_value(reader.info(&input.path).map_err(|e| e.to_string())?)
                    .map_err(|_| "could not serialize file info".into())
            } else {
                serde_json::to_value(
                    reader
                        .read(&input.path, input.start_line, input.end_line)
                        .map_err(|e| e.to_string())?,
                )
                .map_err(|_| "could not serialize local read".into())
            }
        }
        "codelocal_local_read_many" => {
            let input: ReadManyInput =
                serde_json::from_value(arguments).map_err(|_| "invalid read_many arguments")?;
            if input.paths.is_empty() {
                return Err("read_many requires at least one path".into());
            }
            let reader = LocalReader::from_registry(registry, &input.workspace_id)
                .map_err(|error| error.to_string())?;
            serde_json::to_value(reader.many(&input.paths).map_err(|e| e.to_string())?)
                .map_err(|_| "could not serialize batch read".into())
        }
        "codelocal_local_search" => {
            let input: SearchInput =
                serde_json::from_value(arguments).map_err(|_| "invalid search arguments")?;
            let reader = LocalReader::from_registry(registry, &input.workspace_id)
                .map_err(|error| error.to_string())?;
            let limit = input.max_results.unwrap_or(100);
            match input.mode.as_str() {
                "files" => serde_json::to_value(
                    reader
                        .search_files(&input.query, limit)
                        .map_err(|e| e.to_string())?,
                )
                .map_err(|_| "could not serialize filename matches".into()),
                "text" => serde_json::to_value(
                    reader
                        .search_text(&input.query, limit)
                        .map_err(|e| e.to_string())?,
                )
                .map_err(|_| "could not serialize content matches".into()),
                _ => Err("search mode must be files or text".into()),
            }
        }
        _ => Err("unknown local MCP tool".into()),
    }
}

/// Notifications have no ID and produce no response. Tools never bypass beta
/// workspace grants. Unknown JSON-RPC methods are rejected.
pub fn dispatch_with_approvals(
    request: &Value,
    registry: &Registry,
    approvals: &ApprovalStore,
    session: &str,
) -> Option<Value> {
    dispatch_mode(request, registry, approvals, session, false)
}

fn dispatch_mode(
    request: &Value,
    registry: &Registry,
    approvals: &ApprovalStore,
    session: &str,
    semantic: bool,
) -> Option<Value> {
    let id = request.get("id")?.clone();
    if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(rpc_error(id, -32600, "invalid JSON-RPC version"));
    }
    let Some(method) = request.get("method").and_then(Value::as_str) else {
        return Some(rpc_error(id, -32600, "missing method"));
    };
    Some(match method {
        "initialize" => rpc_result(
            id,
            json!({
                "protocolVersion":PROTOCOL_VERSION,
                "serverInfo":{"name":"codelocal-rust-beta-stdio","version":env!("CARGO_PKG_VERSION")},
                "capabilities":{"tools":{"listChanged":false}},
                "instructions":"Local-only, human-approved one-use workspace reads and Git stage/commit/push. Git push uses only a configured remote; no remote execution or terminal."
            }),
        ),
        "ping" => rpc_result(id, json!({})),
        "tools/list" => rpc_result(id, json!({"tools":catalog(semantic)})),
        "tools/call" => {
            let params = request.get("params").and_then(Value::as_object);
            let Some(name) = params.and_then(|p| p.get("name")).and_then(Value::as_str) else {
                return Some(rpc_error(id, -32602, "missing tools/call name"));
            };
            let args = params
                .and_then(|p| p.get("arguments"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            let approval_id = params
                .and_then(|p| p.get("approvalId"))
                .and_then(Value::as_str);
            rpc_result(
                id,
                tool_reply(gated_call(
                    name,
                    args,
                    registry,
                    approvals,
                    session,
                    approval_id,
                    semantic,
                )),
            )
        }
        _ => rpc_error(id, -32601, "unknown method"),
    })
}

fn gated_call(
    name: &str,
    mut args: Value,
    registry: &Registry,
    approvals: &ApprovalStore,
    session: &str,
    approval_id: Option<&str>,
    semantic: bool,
) -> Result<Value, String> {
    if name == "codelocal_workspace_list" {
        return call(name, args, registry);
    }
    if semantic_tool(name) && !semantic {
        return Err("semantic MCP is disabled; start local MCP with --semantic explicitly".into());
    }
    if matches!(
        name,
        "codelocal_git_revision"
            | "codelocal_git_status"
            | "codelocal_verification_status"
            | "codelocal_agent_overview"
    ) {
        let _: MapInput = serde_json::from_value(args.clone())
            .map_err(|_| "invalid metadata inspection arguments")?;
    } else if name == "codelocal_git_stage" {
        let input: GitStageInput =
            serde_json::from_value(args.clone()).map_err(|_| "invalid Git stage arguments")?;
        LocalReader::validate_git_paths(&input.paths)?;
    } else if name == "codelocal_git_commit" {
        let input: GitCommitInput =
            serde_json::from_value(args.clone()).map_err(|_| "invalid Git commit arguments")?;
        LocalReader::validate_git_commit_message(&input.message)?;
        LocalReader::validate_git_paths(&input.expected_paths)?;
    } else if name == "codelocal_git_push" {
        let input: GitPushInput =
            serde_json::from_value(args.clone()).map_err(|_| "invalid Git push arguments")?;
        let reader =
            LocalReader::from_registry(registry, &input.workspace_id).map_err(|e| e.to_string())?;
        let (remote, branch, destination) =
            reader.resolve_push_target(input.remote.as_deref(), input.branch.as_deref())?;
        let object = args.as_object_mut().ok_or("invalid Git push arguments")?;
        object.insert("remote".into(), json!(remote));
        object.insert("branch".into(), json!(branch));
        object.insert("approvedDestination".into(), json!(destination));
    } else if matches!(
        name,
        "codelocal_brain_memories" | "codelocal_brain_experiences"
    ) {
        let input: DependencyInput =
            serde_json::from_value(args.clone()).map_err(|_| "invalid brain memory arguments")?;
        if !(1..=32).contains(&input.max_results.unwrap_or(8)) {
            return Err("invalid brain memory limit".into());
        }
    } else if name == "codelocal_brain_context" {
        let input: SymbolInput =
            serde_json::from_value(args.clone()).map_err(|_| "invalid brain context arguments")?;
        let terms: std::collections::BTreeSet<String> = input
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        if input.query.is_empty()
            || input.query.len() > 128
            || input.query.chars().any(char::is_control)
            || terms.is_empty()
            || terms.len() > 8
            || !(1..=32).contains(&input.max_results.unwrap_or(8))
        {
            return Err("invalid brain context query or limit".into());
        }
    } else if name == "codelocal_rust_semantic" {
        let input: SemanticInput =
            serde_json::from_value(args.clone()).map_err(|_| "invalid semantic arguments")?;
        input.query()?;
    } else if name == "codelocal_rust_graph" {
        let input: GraphInput =
            serde_json::from_value(args.clone()).map_err(|_| "invalid graph arguments")?;
        input.query()?;
    }
    if !matches!(
        name,
        "codelocal_local_info"
            | "codelocal_local_read"
            | "codelocal_local_read_many"
            | "codelocal_local_search"
            | "codelocal_project_map"
            | "codelocal_git_revision"
            | "codelocal_git_status"
            | "codelocal_git_stage"
            | "codelocal_git_commit"
            | "codelocal_git_push"
            | "codelocal_verification_status"
            | "codelocal_agent_overview"
            | "codelocal_symbol_search"
            | "codelocal_dependency_map"
            | "codelocal_rust_semantic"
            | "codelocal_rust_graph"
            | "codelocal_brain_context"
            | "codelocal_brain_memories"
            | "codelocal_brain_experiences"
    ) {
        return Err("unknown or disabled local MCP tool".into());
    }
    let workspace_id = args
        .get("workspaceId")
        .and_then(Value::as_str)
        .ok_or("a granted workspaceId is required")?;
    // Verify the exact current grant BEFORE creating any approval. A revoked
    // grant cannot be restored by a previously approved ticket.
    let granted = registry
        .list()
        .map_err(|e| e.to_string())?
        .into_iter()
        .any(|workspace| workspace.workspace_id == workspace_id);
    if !granted {
        return Err("workspace not currently granted in Rust beta".into());
    }
    match approvals.check_or_queue(session, name, &args, approval_id, workspace_id)? {
        Decision::Allowed => call(name, args, registry),
        Decision::Pending { id, expires_at } => Ok(json!({
            "status":"approval_required",
            "executionStarted":false,
            "approvalId":id,
            "expiresAt":expires_at,
            "message":"Review the exact request with codelocal approvals; approve or deny its ID. Retry this same tool call with params.approvalId."
        })),
        Decision::Denied => Err("approval was denied, expired or already consumed".into()),
    }
}

#[cfg(test)]
fn dispatch(request: &Value, registry: &Registry) -> Option<Value> {
    let approvals = ApprovalStore::new(registry.state_dir());
    dispatch_with_approvals(request, registry, &approvals, &"a".repeat(32))
}

pub fn serve_stdio() -> Result<(), String> {
    serve_stdio_mode(false)
}

/// Explicit opt-in; the analyzer is trusted local host software.
pub fn serve_stdio_semantic() -> Result<(), String> {
    serve_stdio_mode(true)
}

fn serve_stdio_mode(semantic: bool) -> Result<(), String> {
    let registry = Registry::beta_default().map_err(|e| e.to_string())?;
    let approvals = ApprovalStore::new(registry.state_dir());
    let session = fresh_session()?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut input = BufReader::new(stdin.lock());
    let mut output = stdout.lock();
    loop {
        let mut line = Vec::new();
        let read = (&mut input)
            .take(MAX_INPUT + 1)
            .read_until(b'\n', &mut line)
            .map_err(|e| format!("MCP input read failed: {e}"))?;
        if read == 0 {
            break;
        }
        if read as u64 > MAX_INPUT {
            return Err("MCP input exceeds 256 KiB; closing session".into());
        }
        let request: Value = match serde_json::from_slice(&line) {
            Ok(value) => value,
            Err(_) => {
                output_line(&mut output, &rpc_error(Value::Null, -32700, "invalid JSON"))?;
                continue;
            }
        };
        if let Some(response) = dispatch_mode(&request, &registry, &approvals, &session, semantic) {
            output_line(&mut output, &response)?;
        }
    }
    Ok(())
}

fn output_line(out: &mut impl Write, response: &Value) -> Result<(), String> {
    serde_json::to_writer(&mut *out, response).map_err(|e| format!("MCP JSON encode: {e}"))?;
    out.write_all(b"\n")
        .map_err(|e| format!("MCP stdout: {e}"))?;
    out.flush().map_err(|e| format!("MCP flush: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};
    fn setup() -> (tempfile::TempDir, Registry, String) {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("main.rs"), "hello source\n").unwrap();
        fs::write(project.join("readme.md"), "beta docs\n").unwrap();
        fs::write(project.join(".env"), "TOKEN=hidden\n").unwrap();
        let registry = Registry::new(temp.path().join("beta-state"));
        let grant = registry.grant(project).unwrap();
        (temp, registry, grant.workspace_id)
    }
    #[cfg(unix)]
    #[test]
    fn git_stage_commit_and_push_require_exact_one_use_approval_and_add_coauthor() {
        let (temp, registry, id) = setup();
        let project = temp.path().join("project");
        let init = Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&project)
            .output()
            .unwrap();
        assert!(init.status.success());
        for args in [
            vec!["branch", "-M", "beta"],
            vec!["config", "user.name", "Human Developer"],
            vec!["config", "user.email", "human@example.com"],
        ] {
            let output = Command::new("git")
                .args(args)
                .current_dir(&project)
                .output()
                .unwrap();
            assert!(output.status.success());
        }
        let remote = project.join("remote.git");
        let bare = Command::new("git")
            .args(["init", "--bare", "--quiet"])
            .arg(&remote)
            .output()
            .unwrap();
        assert!(bare.status.success());
        let remote_url = format!("file://{}", remote.display());
        let add_remote = Command::new("git")
            .args(["remote", "add", "origin", &remote_url])
            .current_dir(&project)
            .output()
            .unwrap();
        assert!(add_remote.status.success());

        let approvals = ApprovalStore::new(registry.state_dir());
        let session = "e".repeat(32);
        let mut stage = json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":"codelocal_git_stage",
                "arguments":{"workspaceId":id,"paths":["main.rs"]}
            }
        });
        let pending = dispatch_mode(&stage, &registry, &approvals, &session, false).unwrap();
        let pending_data: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(pending_data["status"], "approval_required");
        assert_eq!(pending_data["executionStarted"], false);
        let stage_ticket = pending_data["approvalId"].as_str().unwrap().to_owned();
        assert!(approvals.decide(&stage_ticket, true).unwrap());
        stage["params"]["approvalId"] = json!(stage_ticket);
        let staged = dispatch_mode(&stage, &registry, &approvals, &session, false).unwrap();
        assert_eq!(staged["result"]["isError"], false);
        let staged_data: Value =
            serde_json::from_str(staged["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(staged_data["stagedFiles"], 1);
        assert_eq!(
            dispatch_mode(&stage, &registry, &approvals, &session, false).unwrap()["result"]["isError"],
            true
        );

        let mut commit = json!({
            "jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                "name":"codelocal_git_commit",
                "arguments":{
                    "workspaceId":id,
                    "message":"feat: add approved CodeLocal Git commit",
                    "expectedPaths":["main.rs"]
                }
            }
        });
        let pending = dispatch_mode(&commit, &registry, &approvals, &session, false).unwrap();
        let pending_data: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let commit_ticket = pending_data["approvalId"].as_str().unwrap().to_owned();
        assert!(approvals.decide(&commit_ticket, true).unwrap());
        let mut changed = commit.clone();
        changed["params"]["approvalId"] = json!(commit_ticket);
        changed["params"]["arguments"]["message"] = json!("tampered message");
        assert_eq!(
            dispatch_mode(&changed, &registry, &approvals, &session, false).unwrap()["result"]["isError"],
            true
        );
        commit["params"]["approvalId"] = json!(commit_ticket);
        let committed = dispatch_mode(&commit, &registry, &approvals, &session, false).unwrap();
        assert_eq!(committed["result"]["isError"], false);
        let commit_data: Value =
            serde_json::from_str(committed["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(commit_data["coAuthorPresent"], true);
        assert_eq!(
            commit_data["coAuthorEmail"],
            "366077135+codelocal-ai[bot]@users.noreply.github.com"
        );
        let author = Command::new("git")
            .args(["show", "-s", "--format=%an <%ae>", "HEAD"])
            .current_dir(&project)
            .output()
            .unwrap();
        assert!(author.status.success());
        assert_eq!(
            String::from_utf8_lossy(&author.stdout).trim(),
            "Human Developer <human@example.com>"
        );

        let mut push = json!({
            "jsonrpc":"2.0","id":3,"method":"tools/call","params":{
                "name":"codelocal_git_push",
                "arguments":{"workspaceId":id,"remote":"origin","branch":"beta"}
            }
        });
        let pending = dispatch_mode(&push, &registry, &approvals, &session, false).unwrap();
        let pending_data: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let push_ticket = pending_data["approvalId"].as_str().unwrap().to_owned();
        assert!(approvals.decide(&push_ticket, true).unwrap());
        push["params"]["approvalId"] = json!(push_ticket);
        let pushed = dispatch_mode(&push, &registry, &approvals, &session, false).unwrap();
        assert_eq!(pushed["result"]["isError"], false);
        let remote_head = Command::new("git")
            .arg("--git-dir")
            .arg(&remote)
            .args(["rev-parse", "refs/heads/beta"])
            .output()
            .unwrap();
        assert!(remote_head.status.success());
        assert_eq!(
            dispatch_mode(&push, &registry, &approvals, &session, false).unwrap()["result"]["isError"],
            true
        );
    }

    #[cfg(unix)]
    #[test]
    fn git_revision_requires_exact_human_approval() {
        let (temp, registry, id) = setup();
        let git = temp.path().join("project/.git");
        fs::create_dir_all(git.join("refs/heads")).unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/beta\n").unwrap();
        fs::write(git.join("refs/heads/beta"), "a".repeat(40)).unwrap();
        let approvals = ApprovalStore::new(registry.state_dir());
        let session = "f".repeat(32);
        let mut req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"codelocal_git_revision","arguments":{"workspaceId":id}}});
        let pending = dispatch_mode(&req, &registry, &approvals, &session, false).unwrap();
        let data: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(data["executionStarted"], false);
        assert!(!pending.to_string().contains(&"a".repeat(40)));
        let ticket = data["approvalId"].as_str().unwrap();
        assert!(approvals.decide(ticket, true).unwrap());
        req["params"]["approvalId"] = json!(ticket);
        let mut bad = req.clone();
        bad["params"]["arguments"]["path"] = json!("../outside");
        assert_eq!(
            dispatch_mode(&bad, &registry, &approvals, &session, false).unwrap()["result"]["isError"],
            true
        );
        let res = dispatch_mode(&req, &registry, &approvals, &session, false).unwrap();
        let data: Value =
            serde_json::from_str(res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(data["branch"], "beta");
        assert_eq!(data["commit"], "a".repeat(40));
        assert_eq!(
            dispatch_mode(&req, &registry, &approvals, &session, false).unwrap()["result"]["isError"],
            true
        );
    }

    #[test]
    fn semantic_mcp_is_opt_in_and_requires_exact_single_use_approval() {
        let (_temp, registry, id) = setup();
        let approvals = ApprovalStore::new(registry.state_dir());
        let session = "b".repeat(32);
        let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"codelocal_rust_semantic","arguments":{"workspaceId":id,"path":".env.rs","action":"symbols"}}});
        let disabled = dispatch_mode(&request, &registry, &approvals, &session, false).unwrap();
        assert_eq!(disabled["result"]["isError"], true);
        assert!(approvals.list().unwrap().is_empty());
        assert_eq!(catalog(false).as_array().unwrap().len(), 15);
        assert_eq!(catalog(true).as_array().unwrap().len(), 20);
        let pending = dispatch_mode(&request, &registry, &approvals, &session, true).unwrap();
        let details: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(details["executionStarted"], false);
        let ticket = details["approvalId"].as_str().unwrap();
        assert!(approvals.decide(ticket, true).unwrap());
        let mut changed = request.clone();
        changed["params"]["approvalId"] = json!(ticket);
        changed["params"]["arguments"]["path"] = json!("main.rs");
        assert_eq!(
            dispatch_mode(&changed, &registry, &approvals, &session, true).unwrap()["result"]["isError"],
            true
        );
        let mut approved = request.clone();
        approved["params"]["approvalId"] = json!(ticket);
        let result = dispatch_mode(&approved, &registry, &approvals, &session, true).unwrap();
        assert_eq!(result["result"]["isError"], true);
        assert!(result.to_string().contains("sensitive path"));
        let replay = dispatch_mode(&approved, &registry, &approvals, &session, true).unwrap();
        assert_eq!(replay["result"]["isError"], true);
        assert!(replay.to_string().contains("consumed"));
        let mut graph = request;
        graph["params"]["name"] = json!("codelocal_rust_graph");
        graph["params"]["arguments"] = json!({"workspaceId":id,"path":"main.rs","rootPath":"main.rs","action":"callers","line":0,"column":1});
        assert_eq!(
            dispatch_mode(&graph, &registry, &approvals, &session, true).unwrap()["result"]["isError"],
            true
        );
    }

    #[cfg(unix)]
    #[test]
    fn brain_experiences_mcp_is_opt_in_read_only_and_single_use() {
        let (_temp, registry, id) = setup();
        let approvals = ApprovalStore::new(registry.state_dir());
        let session = "e".repeat(32);
        let mut req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"codelocal_brain_experiences","arguments":{"workspaceId":id,"maxResults":8}}});
        let call = |req: &Value, enabled| {
            dispatch_mode(req, &registry, &approvals, &session, enabled).unwrap()
        };
        assert_eq!(call(&req, false)["result"]["isError"], true);
        assert!(approvals.list().unwrap().is_empty());
        let pending = call(&req, true);
        let details: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(details["executionStarted"], false);
        let ticket = details["approvalId"].as_str().unwrap();
        assert!(approvals.decide(ticket, true).unwrap());
        req["params"]["approvalId"] = json!(ticket);
        let mut changed = req.clone();
        changed["params"]["arguments"]["action"] = json!("recheck");
        assert_eq!(call(&changed, true)["result"]["isError"], true);
        let res = call(&req, true);
        assert_eq!(res["result"]["isError"], false);
        let data: Value =
            serde_json::from_str(res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(data["items"], json!([]));
        assert_eq!(data["currentTreeVerified"], false);
        assert_eq!(call(&req, true)["result"]["isError"], true);
    }

    #[cfg(unix)]
    #[test]
    fn brain_memories_mcp_requires_approval_and_returns_only_live_observations() {
        let (temp, registry, id) = setup();
        let path = temp.path().join("project/main.rs");
        fs::write(&path, "pub fn actual() {} // private body\n").unwrap();
        let reader = LocalReader::from_registry(&registry, &id).unwrap();
        reader.brain_remember("main.rs", "actual", 1).unwrap();
        let approvals = ApprovalStore::new(registry.state_dir());
        let session = "e".repeat(32);
        let mut req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"codelocal_brain_memories","arguments":{"workspaceId":id,"maxResults":8}}});
        assert_eq!(
            dispatch_mode(&req, &registry, &approvals, &session, false).unwrap()["result"]["isError"],
            true
        );
        assert!(approvals.list().unwrap().is_empty());
        let pending = dispatch_mode(&req, &registry, &approvals, &session, true).unwrap();
        let details: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(details["executionStarted"], false);
        let ticket = details["approvalId"].as_str().unwrap();
        assert!(approvals.decide(ticket, true).unwrap());
        req["params"]["approvalId"] = json!(ticket);
        let mut changed = req.clone();
        changed["params"]["arguments"]["maxResults"] = json!(7);
        assert_eq!(
            dispatch_mode(&changed, &registry, &approvals, &session, true).unwrap()["result"]["isError"],
            true
        );
        let result = dispatch_mode(&req, &registry, &approvals, &session, true).unwrap();
        assert_eq!(result["result"]["isError"], false, "{result}");
        assert!(result.to_string().contains("actual"));
        assert!(!result.to_string().contains("private body"));
        assert_eq!(
            dispatch_mode(&req, &registry, &approvals, &session, true).unwrap()["result"]["isError"],
            true
        );
        req["params"].as_object_mut().unwrap().remove("approvalId");
        let pending = dispatch_mode(&req, &registry, &approvals, &session, true).unwrap();
        let details: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let ticket = details["approvalId"].as_str().unwrap();
        assert!(approvals.decide(ticket, true).unwrap());
        fs::write(&path, "pub fn actual() {} // edited\n").unwrap();
        req["params"]["approvalId"] = json!(ticket);
        let result = dispatch_mode(&req, &registry, &approvals, &session, true).unwrap();
        let data: Value =
            serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(data["records"], json!([]));
        assert_eq!(data["unavailableCount"], 1);
    }

    #[test]
    fn brain_context_mcp_requires_opt_in_and_exact_approval() {
        let (temp, registry, id) = setup();
        fs::write(
            temp.path().join("project/main.rs"),
            "pub fn actual() {} // private body\n",
        )
        .unwrap();
        let approvals = ApprovalStore::new(registry.state_dir());
        let session = "d".repeat(32);
        let mut request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"codelocal_brain_context","arguments":{"workspaceId":id,"query":"actual","maxResults":1}}});
        assert_eq!(
            dispatch_mode(&request, &registry, &approvals, &session, false).unwrap()["result"]["isError"],
            true
        );
        assert!(approvals.list().unwrap().is_empty());
        let pending = dispatch_mode(&request, &registry, &approvals, &session, true).unwrap();
        let details: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(details["executionStarted"], false);
        let ticket = details["approvalId"].as_str().unwrap();
        assert!(approvals.decide(ticket, true).unwrap());
        request["params"]["approvalId"] = json!(ticket);
        let mut changed = request.clone();
        changed["params"]["arguments"]["query"] = json!("different");
        assert_eq!(
            dispatch_mode(&changed, &registry, &approvals, &session, true).unwrap()["result"]["isError"],
            true
        );
        let result = dispatch_mode(&request, &registry, &approvals, &session, true).unwrap();
        assert_eq!(result["result"]["isError"], false, "{result}");
        assert!(result.to_string().contains("actual"));
        assert!(!result.to_string().contains("private body"));
        assert_eq!(
            dispatch_mode(&request, &registry, &approvals, &session, true).unwrap()["result"]["isError"],
            true
        );
    }

    #[test]
    #[ignore = "requires installed rust-analyzer"]
    fn real_rust_analyzer_semantic_mcp() {
        let (temp, registry, id) = setup();
        fs::write(temp.path().join("project/main.rs"), "pub fn actual() {}\n").unwrap();
        let approvals = ApprovalStore::new(registry.state_dir());
        let session = "c".repeat(32);
        let mut request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"codelocal_rust_semantic","arguments":{"workspaceId":id,"path":"main.rs","action":"symbols"}}});
        let pending = dispatch_mode(&request, &registry, &approvals, &session, true).unwrap();
        let details: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let ticket = details["approvalId"].as_str().unwrap();
        assert!(approvals.decide(ticket, true).unwrap());
        request["params"]["approvalId"] = json!(ticket);
        let result = dispatch_mode(&request, &registry, &approvals, &session, true).unwrap();
        assert_eq!(result["result"]["isError"], false, "{result}");
        assert!(result.to_string().contains("actual"));
        assert_eq!(
            dispatch_mode(&request, &registry, &approvals, &session, true).unwrap()["result"]["isError"],
            true
        );
        fs::write(
            temp.path().join("project/main.rs"),
            "mod util;\nfn caller() -> i32 { util::answer() }\n",
        )
        .unwrap();
        fs::write(
            temp.path().join("project/util.rs"),
            "pub fn answer() -> i32 { 42 }\n",
        )
        .unwrap();
        let mut graph = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
            "name":"codelocal_rust_graph","arguments":{"workspaceId":id,"rootPath":"main.rs","path":"util.rs",
            "action":"callers","line":1,"column":9}}});
        let pending = dispatch_mode(&graph, &registry, &approvals, &session, true).unwrap();
        let details: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let ticket = details["approvalId"].as_str().unwrap();
        assert!(approvals.decide(ticket, true).unwrap());
        graph["params"]["approvalId"] = json!(ticket);
        let result = dispatch_mode(&graph, &registry, &approvals, &session, true).unwrap();
        assert_eq!(result["result"]["isError"], false, "{result}");
        assert!(result.to_string().contains("caller"));
        graph["params"]
            .as_object_mut()
            .unwrap()
            .remove("approvalId");
        let pending = dispatch_mode(&graph, &registry, &approvals, &session, true).unwrap();
        let details: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let ticket = details["approvalId"].as_str().unwrap();
        assert!(approvals.decide(ticket, true).unwrap());
        graph["params"]["approvalId"] = json!(ticket);
        assert!(registry.revoke(&id).unwrap());
        assert_eq!(
            dispatch_mode(&graph, &registry, &approvals, &session, true).unwrap()["result"]["isError"],
            true
        );
    }

    #[test]
    fn mcp_initialize_list_and_notifications_work() {
        let (_temp, r, _) = setup();
        let response =
            dispatch(&json!({"jsonrpc":"2.0","id":1,"method":"initialize"}), &r).unwrap();
        assert_eq!(response["result"]["protocolVersion"], PROTOCOL_VERSION);
        let tools = dispatch(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}), &r).unwrap();
        let names = tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names.len(), 15);
        assert!(names.contains(&"codelocal_agent_overview"));
        assert!(names.contains(&"codelocal_symbol_search"));
        assert!(names.contains(&"codelocal_dependency_map"));
        assert!(
            !names
                .iter()
                .any(|name| name.contains("edit") || name.contains("terminal"))
        );
        assert!(
            dispatch(
                &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
                &r
            )
            .is_none()
        );
    }
    #[test]
    fn grant_checks_prevent_reading_secrets_and_unauthorized_roots() {
        let (_temp, r, id) = setup();
        let ws = dispatch(
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"codelocal_workspace_list","arguments":{}}}),
            &r,
        )
        .unwrap();
        assert!(!ws.to_string().contains("localPath"));
        let good = dispatch(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"codelocal_local_read","arguments":{"workspaceId":id,"path":"main.rs"}}}),&r).unwrap();
        assert_eq!(good["result"]["isError"], false);
        assert!(!good.to_string().contains("hello source"));
        let pending: Value =
            serde_json::from_str(good["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(pending["status"], "approval_required");
        assert_eq!(pending["executionStarted"], false);
        let ticket_id = pending["approvalId"].as_str().unwrap();
        let approvals = ApprovalStore::new(r.state_dir());
        assert_eq!(approvals.list().unwrap().len(), 1);
        assert!(approvals.decide(ticket_id, true).unwrap());
        let read = dispatch(
            &json!({"jsonrpc":"2.0","id":22,"method":"tools/call",
            "params":{"name":"codelocal_local_read",
                "approvalId":ticket_id,
                "arguments":{"workspaceId":id,"path":"main.rs"}}}),
            &r,
        )
        .unwrap();
        assert_eq!(read["result"]["isError"], false);
        assert!(read.to_string().contains("hello source"));
        let replay = dispatch(
            &json!({"jsonrpc":"2.0","id":23,"method":"tools/call",
            "params":{"name":"codelocal_local_read",
                "approvalId":ticket_id,
                "arguments":{"workspaceId":id,"path":"main.rs"}}}),
            &r,
        )
        .unwrap();
        assert_eq!(replay["result"]["isError"], true);
        assert!(!replay.to_string().contains("hello source"));
        let secret = dispatch(
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name":"codelocal_local_read","arguments":{"workspaceId":id,"path":".env"}}}),
            &r,
        )
        .unwrap();
        let secret_pending: Value =
            serde_json::from_str(secret["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(secret_pending["status"], "approval_required");
        assert!(!secret.to_string().contains("TOKEN=hidden"));
        let secret_ticket = secret_pending["approvalId"].as_str().unwrap();
        assert!(approvals.decide(secret_ticket, true).unwrap());
        let secret_after_approval = dispatch(
            &json!({"jsonrpc":"2.0","id":31,"method":"tools/call",
            "params":{"name":"codelocal_local_read",
              "approvalId":secret_ticket,
              "arguments":{"workspaceId":id,"path":".env"}}}),
            &r,
        )
        .unwrap();
        assert_eq!(secret_after_approval["result"]["isError"], true);
        assert!(!secret_after_approval.to_string().contains("TOKEN=hidden"));
        let unknown = dispatch(&json!({"jsonrpc":"2.0","id":4,"method":"tools/call",
            "params":{"name":"codelocal_local_read","arguments":{"workspaceId":"ungranted","path":"main.rs"}}}),&r).unwrap();
        assert_eq!(unknown["result"]["isError"], true);
    }
    #[test]
    fn project_map_requires_one_use_human_approval() {
        let (_temp, registry, id) = setup();
        let mut request = json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
            "params":{"name":"codelocal_project_map","arguments":{"workspaceId":id}}});
        let pending = dispatch(&request, &registry).unwrap();
        let details: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(details["status"], "approval_required");
        assert!(!pending.to_string().contains("main.rs"));
        let ticket = details["approvalId"].as_str().unwrap();
        let approvals = ApprovalStore::new(registry.state_dir());
        assert!(approvals.decide(ticket, true).unwrap());
        request["params"]["approvalId"] = json!(ticket);
        let approved = dispatch(&request, &registry).unwrap();
        assert_eq!(approved["result"]["isError"], false);
        let map: Value =
            serde_json::from_str(approved["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(map["languages"]["Rust"], 1);
        assert_eq!(map["entrypoints"], json!(["main.rs"]));
        assert!(!map.to_string().contains("TOKEN=hidden"));
        assert!(!map.to_string().contains(".env"));
        assert_eq!(
            dispatch(&request, &registry).unwrap()["result"]["isError"],
            true
        );
    }

    #[test]
    fn index_tools_require_exact_one_use_approval() {
        let (temp, registry, id) = setup();
        let project = temp.path().join("project");
        fs::write(project.join("main.rs"), "pub fn example() {}\n").unwrap();
        fs::write(project.join("app.ts"), "import { value } from './dep';\n").unwrap();
        fs::write(project.join("dep.ts"), "export const value = 1;\n").unwrap();
        fs::write(project.join(".env"), "TOKEN=hidden\n").unwrap();
        let approvals = ApprovalStore::new(registry.state_dir());
        for (name, args, expected) in [
            (
                "codelocal_symbol_search",
                json!({"workspaceId":id,"query":"example","maxResults":5}),
                "main.rs",
            ),
            (
                "codelocal_dependency_map",
                json!({"workspaceId":id,"maxResults":5}),
                "dep.ts",
            ),
        ] {
            let mut request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":name,"arguments":args}});
            let pending = dispatch(&request, &registry).unwrap();
            let details: Value =
                serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(details["status"], "approval_required");
            assert_eq!(details["executionStarted"], false);
            assert!(!pending.to_string().contains(expected));
            let ticket = details["approvalId"].as_str().unwrap();
            assert!(approvals.decide(ticket, true).unwrap());
            request["params"]["approvalId"] = json!(ticket);
            let mut altered = request.clone();
            altered["params"]["arguments"]["maxResults"] = json!(6);
            assert_eq!(
                dispatch(&altered, &registry).unwrap()["result"]["isError"],
                true
            );
            let approved = dispatch(&request, &registry).unwrap();
            assert_eq!(approved["result"]["isError"], false);
            assert!(approved.to_string().contains(expected));
            assert!(!approved.to_string().contains("TOKEN=hidden"));
            assert!(!approved.to_string().contains(".env"));
            assert_eq!(
                dispatch(&request, &registry).unwrap()["result"]["isError"],
                true
            );
        }
    }

    #[test]
    fn revoked_grant_invalidates_approved_ticket() {
        let (_temp, registry, id) = setup();
        let pending = dispatch(
            &json!({"jsonrpc":"2.0","id":5,"method":"tools/call",
            "params":{"name":"codelocal_local_info",
                "arguments":{"workspaceId":id,"path":"main.rs"}}}),
            &registry,
        )
        .unwrap();
        let details: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let ticket = details["approvalId"].as_str().unwrap();
        let approvals = ApprovalStore::new(registry.state_dir());
        assert!(approvals.decide(ticket, true).unwrap());
        assert!(registry.revoke(&id).unwrap());
        let denied = dispatch(
            &json!({"jsonrpc":"2.0","id":6,"method":"tools/call",
            "params":{"name":"codelocal_local_info", "approvalId":ticket,
                "arguments":{"workspaceId":id,"path":"main.rs"}}}),
            &registry,
        )
        .unwrap();
        assert_eq!(denied["result"]["isError"], true);
        assert!(!denied.to_string().contains("hello source"));
    }

    #[test]
    fn batch_read_requires_one_exact_approval_and_blocks_sensitive_mixed_paths() {
        let (_temp, registry, id) = setup();
        let tools = dispatch(
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
            &registry,
        )
        .unwrap();
        assert!(
            tools["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "codelocal_local_read_many")
        );
        let args = json!({"workspaceId":id,"paths":["main.rs","readme.md"]});
        let req = |approval: Option<&str>| {
            let mut params = json!({"name":"codelocal_local_read_many","arguments":args});
            if let Some(value) = approval {
                params["approvalId"] = Value::String(value.to_owned());
            }
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":params})
        };
        let pending = dispatch(&req(None), &registry).unwrap();
        let details: Value =
            serde_json::from_str(pending["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(details["status"], "approval_required");
        assert!(!pending.to_string().contains("hello source"));
        let ticket = details["approvalId"].as_str().unwrap();
        let approvals = ApprovalStore::new(registry.state_dir());
        assert!(approvals.decide(ticket, true).unwrap());
        let approved = dispatch(&req(Some(ticket)), &registry).unwrap();
        assert_eq!(approved["result"]["isError"], false);
        assert!(approved.to_string().contains("hello source"));
        assert!(approved.to_string().contains("beta docs"));
        let replay = dispatch(&req(Some(ticket)), &registry).unwrap();
        assert_eq!(replay["result"]["isError"], true);

        let sensitive_args = json!({"workspaceId":id,"paths":["main.rs",".env"]});
        let pending_bad = dispatch(
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
            "params":{"name":"codelocal_local_read_many","arguments":sensitive_args}}),
            &registry,
        )
        .unwrap();
        let info: Value = serde_json::from_str(
            pending_bad["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let bad_ticket = info["approvalId"].as_str().unwrap();
        assert!(approvals.decide(bad_ticket, true).unwrap());
        let denied = dispatch(
            &json!({"jsonrpc":"2.0","id":4,"method":"tools/call",
            "params":{"name":"codelocal_local_read_many",
                "approvalId":bad_ticket,
                "arguments":sensitive_args}}),
            &registry,
        )
        .unwrap();
        assert_eq!(denied["result"]["isError"], true);
        assert!(!denied.to_string().contains("TOKEN=hidden"));
    }

    #[test]
    fn invalid_method_cannot_execute_terminal_and_stdout_is_framed() {
        let (_temp, r, _) = setup();
        let wrong = dispatch(
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"terminal","arguments":{"command":"whoami"}}}),
            &r,
        )
        .unwrap();
        assert_eq!(wrong["result"]["isError"], true);
        let unknown = dispatch(&json!({"jsonrpc":"2.0","id":2,"method":"unknown"}), &r).unwrap();
        assert_eq!(unknown["error"]["code"], -32601);
        let mut out = Vec::new();
        output_line(&mut out, &wrong).unwrap();
        let output = String::from_utf8(out).unwrap();
        assert_eq!(output.lines().count(), 1);
    }
}
