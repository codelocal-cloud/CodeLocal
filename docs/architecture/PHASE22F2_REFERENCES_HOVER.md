# Phase 22F.2 — Rust Analyzer references and hover (local)

New manual CLI commands:

- `codelocal lsp-references <workspace-id> <file.rs> <line> <column>` — actual LSP references, including the declaration, restricted to the same document.
- `codelocal lsp-hover <workspace-id> <file.rs> <line> <column>` — bounded hover text and validated range (if supplied).

Positions are 1-based UTF-16. Existing `lsp-symbols`, `lsp-definition` and their response shape remain supported. Queries use the same temporary single-file Rust project, workspace grants, sensitive-path and no-follow checks, deadline and bounded startup retry as Phase 22F.1. Reference results retain only exact same-document URIs and validated ranges, with at most 200 results. Hover requests plaintext, accepts LSP string/markup content, strips control characters except newline/tab, bounds UTF-8 output to 8192 bytes, and returns text, not executable instructions or rendered HTML. Hover may include source documentation; no remote MCP exposure is added.

Tests cover real Rust Analyzer symbols, definition, references at declaration and call site, and inferred hover signature; unit tests cover hover bounds, control characters and invalid ranges. The installed analyzer remains trusted host software, not OS-sandboxed. Cross-file analysis, diagnostics, call graph, other language providers, and MCP semantic access remain pending. Empty results do not establish absence across a real Cargo project.
