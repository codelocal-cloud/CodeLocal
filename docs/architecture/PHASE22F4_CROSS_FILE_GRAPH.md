# Phase 22F.4 — Explicit Rust cross-file semantic graph

`codelocal lsp-graph <workspace-id> <root.rs> <file.rs> <line> <column> <definition|references|callers|callees> [extra.rs...]`

Uses the selected crate root, query file and optional explicit additional Rust source files in a temporary snapshot, preserving relative paths. Up to 32 files (30 additional inputs), 256 KiB/file, 2 MiB total, UTF-8 only. Existing grant and sensitive-path validation, no-follow reads on Unix; symlinks and path traversal are rejected. Explicit reads may include ignored files as in the single-document command. Case-colliding destination paths fail rather than overwrite. No original manifest, proc macros, build scripts, or external dependency resolution. All selected documents are opened in the trusted installed Rust Analyzer using a synthetic JSON project. No OS sandbox claim.

Definition and references results only include snapshot URIs, remapped to original relative paths. Callers and callees use LSP prepareCallHierarchy and incomingCalls/outgoingCalls; ambiguous prepared targets fail closed. Returned target and call-site ranges must validate against selected source text (1-based UTF-16). Bounded results and startup retries, 25-second client timeout. Results are `complete: false` because the selected snapshot is not the whole real project; an empty result is not proof of no callers or references. No dynamic dispatch completeness, full crate graph, or remote MCP exposure is claimed.

Tests cover outside URI exclusion, call-site range mapping, invalid paths/oversized sources/symlinks/selection count, and live Rust Analyzer cross-file definition, references, incoming and outgoing calls on a two-module fixture. Existing single-document APIs retain their response contract.
