# Phase 22F.1 — Local Rust Analyzer LSP bridge

Manual local CLI only:

- `codelocal lsp-symbols <workspace-id> <file.rs>` returns bounded hierarchical document symbol candidates from the installed Rust Analyzer.
- `codelocal lsp-definition <workspace-id> <file.rs> <line> <column>` returns definitions in the same document only; positions are 1-based UTF-16 code units. A missing match is not proof that a symbol has no definition elsewhere.

The bridge reads a single explicitly selected, granted regular UTF-8 Rust file (256 KiB maximum) through existing sensitive-path and symlink protections, and creates a temporary synthetic Rust project with no Cargo dependencies. Like existing explicit single-file reads, it does not apply gitignore filtering to the selected file. It does not open the original Cargo project or enable Cargo build scripts/proc macros. It uses bounded JSON-RPC framing, a 25-second client deadline, child termination/reaping, a bounded startup retry for cancellation or empty definition, a 200-result limit, and returns relative file paths and validated ranges rather than raw LSP payloads. It does not execute commands or edits requested by the LSP server.

Requires a trusted `rust-analyzer` executable on PATH (`rustup component add rust-analyzer`). This is not an OS sandbox: the installed analyzer is a host process, and it must only be used for trusted local sources and toolchains. No remote MCP route, automatic full-workspace analysis, cross-file definitions, external dependency resolution, references, hover, diagnostics or call graph is enabled. No Windows-specific process or filesystem parity has been verified.

Tests: framing limits, UTF-16 boundaries and filtering out external definition locations; opt-in live integration test with Rust Analyzer (`cargo test -p codelocal real_rust_analyzer_single_document -- --ignored`). The live test exercises actual document symbols and same-file definitions and invalid input. Rust Analyzer 1.96.1 installed and verified on the development Mac. Next.js, production and main remain unchanged.
