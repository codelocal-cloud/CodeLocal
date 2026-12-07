//! Rust CLI migration, initially workspace registry commands only.
//! CLI beta does not touch the legacy Go runtime state or claim device pairing readiness.
use codelocal::{localfs::LocalReader, workspace::Registry};
use serde_json::json;
use std::{env, path::Path, process::ExitCode};

const HELP: &str = r#"CodeLocal Rust beta CLI

Usage:
  codelocal [command] [options]

Available in isolated Rust beta:
  codelocal --version, -v            Print version
  codelocal --help, -h               Show this help
  codelocal .                        Authorize current directory in beta state
  codelocal <project-path>           Authorize a project directory in beta state
  codelocal grant <project-path>     Authorize a project directory in beta state
  codelocal ungrant <path|id>        Revoke beta authorization without deleting project
  codelocal workspaces               List beta-authorized workspaces
  codelocal status                   Show beta migration readiness
  codelocal login|pair               Start beta device pairing via browser approval
  codelocal login --force            Re-pair and replace saved beta credential
  codelocal sync                     Sync signed workspace metadata to beta cloud
  codelocal logout                   Signed beta credential revoke + local sign-out
  codelocal git-revision <id>        Inspect root Git HEAD/branch ref (local, read-only)
  codelocal verify-run <id> --trusted-project <profile...>  Run 1-4 fixed Cargo checks locally
    profiles: cargo-fmt, cargo-check, cargo-test, cargo-clippy (trusted code only)
  codelocal verify-start <id> --trusted-project <profile...>  Start durable verification checkpoint
  codelocal verify-status <id>       Inspect historical checkpoint (no execution)
  codelocal verify-retry <id> --trusted-project --confirm-stopped  Restart all checks
  codelocal verify-clear-checkpoint  Forget the single local checkpoint (does not stop processes)
  codelocal agent-plan <id> <plan-json>      Validate a bounded local verification plan
  codelocal agent-run <id> <plan-json> [--trusted-project]  Execute non-edit plan
  codelocal agent-apply <id> <plan-json> <plan-hash> --trusted-project  Apply explicit one-file edit and checks
  codelocal agent-status <id>        Inspect historical plan receipts
  codelocal agent-overview <id>      Read aggregate historical checkpoint counts
  codelocal agent-report <id>        Read redacted historical step/check receipts
  codelocal agent-status-sync <id>   Explicitly publish historical aggregate status
  codelocal agent-status-withdraw <id>  Withdraw published status
  codelocal agent-retry <id> <plan-json> --confirm-stopped [--trusted-project]  Restart exact plan
  codelocal agent-clear-checkpoint   Forget local agent checkpoint (does not stop processes)
  codelocal project-map <id>         Inspect bounded project structure locally
  codelocal source-index <id> <file>  List lexical symbols and import candidates
  codelocal symbol-search <id> <name> [limit]  Find exact declaration candidates
  codelocal dependency-map <id> [limit]        Map bounded import candidates
  codelocal lsp-symbols <id> <file>           Rust Analyzer document symbols (local)
  codelocal lsp-diagnostics <id> <file>       Rust Analyzer diagnostic snapshot (local)
  codelocal lsp-definition <id> <file> <line> <column>   Same-file Rust definition (UTF-16)
  codelocal lsp-references <id> <file> <line> <column>  Same-file Rust references (UTF-16)
  codelocal lsp-hover <id> <file> <line> <column>       Rust Analyzer hover text (local)
  codelocal lsp-graph <id> <root.rs> <file.rs> <line> <column> <definition|references|callers|callees> [extra.rs...]
  codelocal brain-refresh <id>      Persist a bounded local source manifest and delta
  codelocal brain-summary <id>      Preview numeric-only knowledge export locally
  codelocal brain-sync <id>         Explicitly publish numeric-only beta knowledge metadata
  codelocal brain-withdraw <id>     Withdraw this device's beta knowledge snapshot
  codelocal brain-graph <id>        Inspect a fresh lexical candidate knowledge graph
  codelocal brain-context <id> <query> [limit]  Rank live source candidates with evidence
  codelocal brain-remember <id> <file> <symbol> <line>  Record a verified lexical observation
  codelocal brain-memories <id> [limit]  List revalidated source observations
  codelocal brain-verify <id> <memory-id>  Run actual Rust Analyzer declaration check
  codelocal brain-learn <id> <memory-id>   Save an explicitly verified replayable check
  codelocal brain-replay <id> <memory-id>  Re-run the learned declaration check
  codelocal brain-skills <id> [limit]     List live learned declaration checks
  codelocal brain-import-experience <id> <plan-json>  Import conclusive local agent evidence
  codelocal brain-experiences <id> [limit]  List revalidated historical evidence
  codelocal brain-recheck-experience <id> <experience-id> --trusted-project --confirm-stopped  Recheck Cargo only
  codelocal brain-forget-experience <id> <experience-id>  Forget one record
  codelocal brain-experience-clear-all  Purge local experience history
  codelocal brain-forget <id> <memory-id>  Forget one observation in the granted workspace
  codelocal brain-memory-clear-all  Explicitly purge all beta source observations
  codelocal brain-clear             Delete the local manifest baseline
  codelocal index-cache-clear        Delete the optional local beta index cache
  codelocal local-info <id> <file>   Inspect local file metadata inside a granted workspace
  codelocal local-read <id> <file>   Read bounded local text (no network)
  codelocal local-read <id> <file> <from> <to>   Read a bounded line range
  codelocal local-read-many <id> <file...>      Read up to 20 local files
  codelocal local-search-files <id> <query> [limit]   Find names with .gitignore
  codelocal local-search-text <id> <text> [limit]    Find fixed text in files
  codelocal local-edit <id> <file> <sha256> <old> <new> [--all]   Hash-safe local edit
  codelocal mcp                      Start local MCP stdio server with workspace and Git tools
  codelocal mcp --semantic           Opt in to approved local Rust Analyzer queries
  codelocal approvals                List pending workspace-read and Git-operation approvals
  codelocal approvals approve <id>   Approve exactly one matching MCP request
  codelocal approvals deny <id>      Reject a pending MCP request
  codelocal runtime                  Start beta device presence over signed WebSocket
  codelocal runtime --once           Test one authenticated runtime connection

Not yet migrated from Go (will fail explicitly):
  codelocal switch-account
  codelocal setup|doctor|agent
  codelocal stop|reset|uninstall

Environment:
  CODELOCAL_BETA_API_URL             Beta API (HTTPS, or localhost HTTP)
  CODELOCAL_BETA_INDEX_CACHE=1       Opt in to bounded lexical cache on Unix
  CODELOCAL_BETA_STATE_DIR           Beta-only local state directory
                                     Default: ~/.codelocal-beta

IMPORTANT: This is NOT the production CodeLocal client.
Signed workspace metadata sync and WebSocket presence are available. Remote MCP/terminal execution is NOT available yet.
"#;

fn run(args: &[String]) -> Result<(), String> {
    let command = args.first().map(String::as_str).unwrap_or("");
    match command {
        "--version" | "-v" | "version" if args.len() == 1 => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "--help" | "-h" | "help" if args.len() == 1 => {
            print!("{HELP}");
            Ok(())
        }
        "grant" | "add" | "."
            if command == "." && args.len() == 1 || (command != "." && args.len() <= 2) =>
        {
            let path = if command == "." {
                "."
            } else {
                args.get(1).map(String::as_str).unwrap_or(".")
            };
            let registry = Registry::beta_default().map_err(|error| error.to_string())?;
            let ws = registry.grant(path).map_err(|error| error.to_string())?;
            println!(
                "✓ Workspace added: {}\n  ID: {}\n  Path: {}",
                ws.workspace_name,
                ws.workspace_id,
                ws.local_path.display()
            );
            println!(
                "Beta grant saved locally. Run `codelocal sync` to sync metadata; remote runtime is not yet implemented."
            );
            Ok(())
        }
        "ungrant" | "remove" if args.len() == 2 => {
            let registry = Registry::beta_default().map_err(|error| error.to_string())?;
            if registry
                .revoke(&args[1])
                .map_err(|error| error.to_string())?
            {
                println!("✓ Workspace authorization removed from Rust beta state.");
                Ok(())
            } else {
                Err("workspace not found".into())
            }
        }
        "workspaces" if args.len() == 1 => {
            let registry = Registry::beta_default().map_err(|error| error.to_string())?;
            let items = registry.list().map_err(|error| error.to_string())?;
            if items.is_empty() {
                println!("No local CodeLocal beta workspaces authorized.");
            } else {
                for ws in items {
                    println!(
                        "{}\t{}\t{}",
                        ws.workspace_id,
                        ws.workspace_name,
                        ws.local_path.display()
                    );
                }
            }
            Ok(())
        }
        "status" if args.len() == 1 => {
            let registry = Registry::beta_default().map_err(|error| error.to_string())?;
            let items = registry.list().map_err(|error| error.to_string())?;
            let output = json!({
                "version": env!("CARGO_PKG_VERSION"),
                "channel": "rust-beta",
                "stateDir": registry.state_dir(),
                "workspaceCount": items.len(),
                "runtime": "signed_websocket_presence_only",
                "pairing": if codelocal::pair::local_status()? { "paired_locally" } else { "not_paired" },
                "mcp": "local_stdio_human_approved_read_search",
                "localRead": "granted_only_manual",
                "workspaceSync": "manual_signed_metadata",
                "legacyStateModified": false
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&output).map_err(|error| error.to_string())?
            );
            Ok(())
        }
        "lsp-symbols" | "lsp-diagnostics" | "lsp-definition" | "lsp-references" | "lsp-hover"
            if (matches!(command, "lsp-symbols" | "lsp-diagnostics") && args.len() == 3)
                || (!matches!(command, "lsp-symbols" | "lsp-diagnostics") && args.len() == 5) =>
        {
            use codelocal::localfs::RustLspQuery;
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|err| err.to_string())?;
            let query = if command == "lsp-symbols" {
                RustLspQuery::Symbols
            } else if command == "lsp-diagnostics" {
                RustLspQuery::Diagnostics
            } else {
                let line = args[3].parse::<u64>().map_err(|_| "invalid line")?;
                let column = args[4].parse::<u64>().map_err(|_| "invalid column")?;
                match command {
                    "lsp-definition" => RustLspQuery::Definition(line, column),
                    "lsp-references" => RustLspQuery::References(line, column),
                    "lsp-hover" => RustLspQuery::Hover(line, column),
                    _ => unreachable!(),
                }
            };
            let result = reader.rust_lsp_query(&args[2], query)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|err| err.to_string())?
            );
            Ok(())
        }
        "lsp-graph" if args.len() >= 7 => {
            use codelocal::localfs::RustGraphQuery;
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|err| err.to_string())?;
            let line = args[4].parse::<u64>().map_err(|_| "invalid line")?;
            let column = args[5].parse::<u64>().map_err(|_| "invalid column")?;
            let query = match args[6].as_str() {
                "definition" => RustGraphQuery::Definition,
                "references" => RustGraphQuery::References,
                "callers" => RustGraphQuery::Callers,
                "callees" => RustGraphQuery::Callees,
                _ => return Err("invalid graph query".into()),
            };
            let result = reader.rust_graph(&args[2], &args[3], line, column, query, &args[7..])?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|err| err.to_string())?
            );
            Ok(())
        }
        "agent-status-sync" | "agent-status-withdraw" if args.len() == 2 => {
            #[cfg(unix)]
            {
                let result =
                    codelocal::pair::sync_agent_status(&args[1], command == "agent-status-sync")?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
                );
                Ok(())
            }
            #[cfg(not(unix))]
            Err("agent status publication requires Unix".into())
        }
        "brain-sync" | "brain-withdraw" if args.len() == 2 => {
            let result = codelocal::pair::sync_knowledge(&args[1], command == "brain-sync")?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "brain-refresh" | "brain-graph" | "brain-summary" if args.len() == 2 => {
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|err| err.to_string())?;
            let result = match command {
                "brain-refresh" => reader.brain_refresh()?,
                "brain-summary" => reader.brain_summary()?,
                _ => reader.brain_graph()?,
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|err| err.to_string())?
            );
            Ok(())
        }
        "brain-context" if args.len() == 3 || args.len() == 4 => {
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|err| err.to_string())?;
            let limit = args.get(3).map_or(Ok(8), |raw| {
                raw.parse::<usize>().map_err(|_| "invalid context limit")
            })?;
            let result = reader.brain_context(&args[2], limit)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|err| err.to_string())?
            );
            Ok(())
        }
        "brain-remember" if args.len() == 5 => {
            let registry = Registry::beta_default().map_err(|e| e.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|e| e.to_string())?;
            let line = args[4]
                .parse::<usize>()
                .map_err(|_| "invalid source line")?;
            let result = reader.brain_remember(&args[2], &args[3], line)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "brain-import-experience"
        | "brain-experiences"
        | "brain-recheck-experience"
        | "brain-forget-experience" => {
            #[cfg(unix)]
            {
                let valid = match command {
                    "brain-import-experience" | "brain-forget-experience" => args.len() == 3,
                    "brain-experiences" => args.len() == 2 || args.len() == 3,
                    "brain-recheck-experience" => {
                        args.len() == 5
                            && args[3] == "--trusted-project"
                            && args[4] == "--confirm-stopped"
                    }
                    _ => false,
                };
                if !valid {
                    return Err("invalid experience arguments; see --help".into());
                }
                let registry = Registry::beta_default().map_err(|e| e.to_string())?;
                let reader =
                    LocalReader::from_registry(&registry, &args[1]).map_err(|e| e.to_string())?;
                let result = match command {
                    "brain-import-experience" => reader.brain_import_experience(&args[2])?,
                    "brain-experiences" => {
                        reader.brain_experiences(args.get(2).map_or(Ok(8), |v| {
                            v.parse::<usize>().map_err(|_| "invalid experience limit")
                        })?)?
                    }
                    "brain-forget-experience" => {
                        json!({"removed":reader.brain_forget_experience(&args[2])?})
                    }
                    _ => reader.brain_recheck_experience(&args[2], true, true)?,
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
                );
                Ok(())
            }
            #[cfg(not(unix))]
            Err("local agent experience currently requires Unix".into())
        }
        "brain-experience-clear-all" if args.len() == 1 => {
            #[cfg(unix)]
            {
                let registry = Registry::beta_default().map_err(|e| e.to_string())?;
                println!(
                    "{}",
                    json!({"removed":codelocal::localfs::clear_experiences(&registry)?})
                );
                Ok(())
            }
            #[cfg(not(unix))]
            Err("local agent experience currently requires Unix".into())
        }
        "brain-memories" | "brain-skills" if args.len() == 2 || args.len() == 3 => {
            let registry = Registry::beta_default().map_err(|e| e.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|e| e.to_string())?;
            let limit = args.get(2).map_or(Ok(8), |v| {
                v.parse::<usize>().map_err(|_| "invalid memory limit")
            })?;
            let result = if command == "brain-skills" {
                reader.brain_skills(limit)?
            } else {
                reader.brain_memories(limit)?
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "brain-verify" | "brain-learn" | "brain-replay" if args.len() == 3 => {
            let registry = Registry::beta_default().map_err(|e| e.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|e| e.to_string())?;
            let result = match command {
                "brain-verify" => reader.brain_verify(&args[2])?,
                "brain-learn" => reader.brain_learn(&args[2])?,
                _ => reader.brain_replay(&args[2])?,
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "brain-forget" if args.len() == 3 => {
            let registry = Registry::beta_default().map_err(|e| e.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|e| e.to_string())?;
            println!("{}", json!({"removed":reader.brain_forget(&args[2])?}));
            Ok(())
        }
        "brain-memory-clear-all" if args.len() == 1 => {
            let registry = Registry::beta_default().map_err(|e| e.to_string())?;
            println!(
                "{}",
                json!({"removed":codelocal::localfs::clear_brain_memories(registry.state_dir())?})
            );
            Ok(())
        }
        "brain-clear" if args.len() == 1 => {
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let removed = codelocal::localfs::clear_brain_manifest(registry.state_dir())
                .map_err(|err| err.to_string())?;
            println!("{}", json!({"removed":removed}));
            Ok(())
        }
        "index-cache-clear" if args.len() == 1 => {
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let removed =
                codelocal::localfs::clear_index_cache(&registry).map_err(|err| err.to_string())?;
            println!("{}", json!({"removed": removed}));
            Ok(())
        }
        "symbol-search" if args.len() == 3 || args.len() == 4 => {
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|err| err.to_string())?;
            let limit = args.get(3).map_or(Ok(100), |raw| {
                raw.parse::<usize>().map_err(|_| "invalid result limit")
            })?;
            let result = reader
                .find_symbols(&args[2], limit)
                .map_err(|err| err.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|err| err.to_string())?
            );
            Ok(())
        }
        "dependency-map" if args.len() == 2 || args.len() == 3 => {
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|err| err.to_string())?;
            let limit = args.get(2).map_or(Ok(100), |raw| {
                raw.parse::<usize>().map_err(|_| "invalid result limit")
            })?;
            let result = reader
                .dependency_map(limit)
                .map_err(|err| err.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|err| err.to_string())?
            );
            Ok(())
        }
        "source-index" if args.len() == 3 => {
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|err| err.to_string())?;
            let result = reader
                .source_index(&args[2])
                .map_err(|err| err.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|err| err.to_string())?
            );
            Ok(())
        }
        "agent-plan" | "agent-run" | "agent-apply" | "agent-status" | "agent-overview"
        | "agent-report" | "agent-retry" => {
            #[cfg(unix)]
            {
                let valid = match command {
                    "agent-plan" => args.len() == 3,
                    "agent-run" => {
                        args.len() == 3 || (args.len() == 4 && args[3] == "--trusted-project")
                    }
                    "agent-apply" => args.len() == 5 && args[4] == "--trusted-project",
                    "agent-status" | "agent-overview" | "agent-report" => args.len() == 2,
                    "agent-retry" => {
                        (args.len() == 4 || args.len() == 5)
                            && args[3] == "--confirm-stopped"
                            && (args.len() == 4 || args[4] == "--trusted-project")
                    }
                    _ => false,
                };
                if !valid {
                    return Err("invalid agent plan arguments; see --help".into());
                }
                let registry = Registry::beta_default().map_err(|e| e.to_string())?;
                let reader =
                    LocalReader::from_registry(&registry, &args[1]).map_err(|e| e.to_string())?;
                let result = match command {
                    "agent-plan" => reader.agent_plan(&args[2])?,
                    "agent-run" => reader.agent_run(&args[2], args.len() == 4)?,
                    "agent-apply" => reader.agent_apply(&args[2], &args[3], true)?,
                    "agent-status" => reader.agent_status()?,
                    "agent-overview" => reader.agent_overview()?,
                    "agent-report" => reader.agent_verification_report()?,
                    _ => reader.agent_retry(&args[2], args.len() == 5, true)?,
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
                );
                if matches!(command, "agent-run" | "agent-apply" | "agent-retry")
                    && result["allStepsPassed"] != true
                {
                    return Err("agent plan did not pass".into());
                }
                Ok(())
            }
            #[cfg(not(unix))]
            Err("bounded agent plans currently require Unix".into())
        }
        "agent-clear-checkpoint" if args.len() == 1 => {
            #[cfg(unix)]
            {
                let registry = Registry::beta_default().map_err(|e| e.to_string())?;
                println!(
                    "{}",
                    json!({"removed":codelocal::localfs::clear_agent_checkpoint(&registry)?})
                );
                Ok(())
            }
            #[cfg(not(unix))]
            Err("bounded agent plans currently require Unix".into())
        }
        "verify-start" | "verify-status" | "verify-retry" => {
            #[cfg(unix)]
            {
                let valid = match command {
                    "verify-start" => args.len() >= 4 && args[2] == "--trusted-project",
                    "verify-status" => args.len() == 2,
                    "verify-retry" => {
                        args.len() == 4
                            && args[2] == "--trusted-project"
                            && args[3] == "--confirm-stopped"
                    }
                    _ => false,
                };
                if !valid {
                    return Err("invalid checkpoint arguments; see --help".into());
                }
                let registry = Registry::beta_default().map_err(|e| e.to_string())?;
                let reader =
                    LocalReader::from_registry(&registry, &args[1]).map_err(|e| e.to_string())?;
                let result = match command {
                    "verify-start" => reader.verification_start(&args[3..], true)?,
                    "verify-status" => reader.verification_status()?,
                    _ => reader.verification_retry(true, true)?,
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
                );
                if command != "verify-status" && result["allChecksPassed"] != true {
                    return Err("one or more checkpoint checks did not pass".into());
                }
                Ok(())
            }
            #[cfg(not(unix))]
            Err("durable verification checkpoints currently require Unix".into())
        }
        "verify-clear-checkpoint" if args.len() == 1 => {
            #[cfg(unix)]
            {
                let registry = Registry::beta_default().map_err(|e| e.to_string())?;
                println!(
                    "{}",
                    json!({"removed":codelocal::localfs::clear_checkpoint(&registry)?})
                );
                Ok(())
            }
            #[cfg(not(unix))]
            Err("durable verification checkpoints currently require Unix".into())
        }
        "verify-run" if args.len() >= 4 && args[2] == "--trusted-project" => {
            #[cfg(unix)]
            {
                let registry = Registry::beta_default().map_err(|e| e.to_string())?;
                let reader =
                    LocalReader::from_registry(&registry, &args[1]).map_err(|e| e.to_string())?;
                let result = reader.run_verification(&args[3..], true)?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
                );
                if result["allChecksPassed"] != true {
                    return Err("one or more verification checks did not pass".into());
                }
                Ok(())
            }
            #[cfg(not(unix))]
            Err("trusted verification profiles currently require Unix process controls".into())
        }
        "verify-run" => Err(
            "use verify-run <id> --trusted-project <profile...>; trusted host execution only"
                .into(),
        ),
        "git-revision" if args.len() == 2 => {
            let registry = Registry::beta_default().map_err(|e| e.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|e| e.to_string())?;
            let result = reader.git_revision()?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?
            );
            Ok(())
        }
        "project-map" if args.len() == 2 => {
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|err| err.to_string())?;
            let map = reader.project_map().map_err(|err| err.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&map).map_err(|err| err.to_string())?
            );
            Ok(())
        }
        "local-info" if args.len() == 3 => {
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|err| err.to_string())?;
            let info = reader.info(&args[2]).map_err(|err| err.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&info).map_err(|err| err.to_string())?
            );
            Ok(())
        }
        "local-read" if args.len() == 3 || args.len() == 5 => {
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|err| err.to_string())?;
            let (from, to) = if args.len() == 5 {
                let from = args[3]
                    .parse::<usize>()
                    .map_err(|_| "invalid start line number")?;
                let to = args[4]
                    .parse::<usize>()
                    .map_err(|_| "invalid end line number")?;
                (Some(from), Some(to))
            } else {
                (None, None)
            };
            let file = reader
                .read(&args[2], from, to)
                .map_err(|err| err.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&file).map_err(|err| err.to_string())?
            );
            Ok(())
        }
        "local-read-many" if args.len() >= 3 && args.len() <= 22 => {
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|err| err.to_string())?;
            let result = reader.many(&args[2..]).map_err(|err| err.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|err| err.to_string())?
            );
            Ok(())
        }
        "local-search-files" | "local-search-text" if args.len() == 3 || args.len() == 4 => {
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|err| err.to_string())?;
            let limit = if let Some(raw) = args.get(3) {
                raw.parse::<usize>().map_err(|_| "invalid result limit")?
            } else {
                100
            };
            let value = if command == "local-search-files" {
                serde_json::to_value(
                    reader
                        .search_files(&args[2], limit)
                        .map_err(|err| err.to_string())?,
                )
                .map_err(|err| err.to_string())?
            } else {
                serde_json::to_value(
                    reader
                        .search_text(&args[2], limit)
                        .map_err(|err| err.to_string())?,
                )
                .map_err(|err| err.to_string())?
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&value).map_err(|err| err.to_string())?
            );
            Ok(())
        }
        "local-edit" if args.len() == 6 || args.len() == 7 && args[6] == "--all" => {
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let reader =
                LocalReader::from_registry(&registry, &args[1]).map_err(|err| err.to_string())?;
            let result = reader
                .edit_exact(&args[2], &args[3], &args[4], &args[5], args.len() == 7)
                .map_err(|err| err.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|err| err.to_string())?
            );
            Ok(())
        }
        "mcp" if args.len() == 1 => codelocal::mcp::serve_stdio(),
        "mcp" if args.len() == 2 && args[1] == "--semantic" => {
            codelocal::mcp::serve_stdio_semantic()
        }
        "approvals" if args.len() == 1 => {
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let inbox = codelocal::approvals::ApprovalStore::new(registry.state_dir());
            let items = inbox.list()?;
            println!(
                "{}",
                serde_json::to_string_pretty(&items).map_err(|err| err.to_string())?
            );
            Ok(())
        }
        "approvals" if args.len() == 3 && matches!(args[1].as_str(), "approve" | "deny") => {
            let registry = Registry::beta_default().map_err(|err| err.to_string())?;
            let inbox = codelocal::approvals::ApprovalStore::new(registry.state_dir());
            if inbox.decide(&args[2], args[1] == "approve")? {
                println!(
                    "MCP request {}: {}",
                    args[2],
                    if args[1] == "approve" {
                        "approved once"
                    } else {
                        "denied"
                    }
                );
                Ok(())
            } else {
                Err("approval not found, expired or already decided".into())
            }
        }
        "runtime" if args.len() == 1 => codelocal::runtime::start(false),
        "runtime" if args.len() == 2 && args[1] == "--once" => codelocal::runtime::start(true),
        "sync" if args.len() == 1 => codelocal::pair::sync(),
        "logout" if args.len() == 1 => codelocal::pair::logout(),
        "login" | "pair" if args.len() == 1 => codelocal::pair::login(false),
        "login" | "pair" if args.len() == 2 && args[1] == "--force" => codelocal::pair::login(true),
        "" => codelocal::runtime::start(false),
        "signout" | "switch-account" | "switch" | "setup" | "doctor" | "agent" | "stop"
        | "reset" | "uninstall" => Err(format!(
            "{command}: not implemented in Rust beta; the production Go CLI remains authoritative"
        )),
        other if args.len() == 1 && !other.starts_with('-') && Path::new(other).is_dir() => {
            let registry = Registry::beta_default().map_err(|error| error.to_string())?;
            let ws = registry.grant(other).map_err(|error| error.to_string())?;
            println!(
                "✓ Workspace added: {}\n  ID: {}\n  Path: {}",
                ws.workspace_name,
                ws.workspace_id,
                ws.local_path.display()
            );
            println!(
                "Beta grant saved locally. Run `codelocal sync` to sync metadata; remote runtime is not yet implemented."
            );
            Ok(())
        }
        other => Err(format!(
            "invalid or unavailable CodeLocal Rust beta command: {other} (run --help)"
        )),
    }
}

fn main() -> ExitCode {
    match run(&env::args().skip(1).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("Error: {message}");
            ExitCode::FAILURE
        }
    }
}
