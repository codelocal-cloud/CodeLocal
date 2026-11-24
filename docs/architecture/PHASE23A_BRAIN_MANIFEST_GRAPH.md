# Phase 23A — Local Project Brain manifest and lexical knowledge graph

Manual Rust beta commands:

- `codelocal brain-refresh <workspace-id>` scans the currently visible bounded source set, computes SHA-256 of source bytes and a deterministic manifest fingerprint, persists a private baseline, and returns current sources plus added/changed/unchanged/missing-from-scan delta.
- `codelocal brain-graph <workspace-id>` builds a fresh lexical file/symbol graph with containment and JS/TS relative import candidate edges. All edge endpoints are included nodes. Output is limited to 1,024 nodes and 1,024 edges, and labelled partial/lexical; it is not a semantic call graph.
- `codelocal brain-clear` removes the fixed local manifest baseline. Stop concurrent refreshes before clearing.

Uses the existing bounded, gitignore-aware source scan and sensitive-path policy (512 sources, 16 MiB source bytes, 256 KiB/file). The baseline contains only relative source paths, language, content hashes and sizes, not raw source or free-text model knowledge. One workspace baseline is retained, bound to workspace ID, canonical root digest and grant timestamp. A different workspace replaces it. Unix-only private state (0600 file, private beta directory, 2 MiB cap, no symlink/hardlink reads, atomic replacement). Invalid prior manifests are ignored; write failure is explicit. The local store is trusted user state, not signed evidence. No previous missing path names are returned, since they might now be ignored or disallowed. Missing counts do not prove deletion; partial scans and concurrent edits can change coverage. Concurrent refreshes are last-writer-wins. Revocation prevents later reads; use brain-clear to erase retained baseline.

This is an initial local-only CORE-11 implementation: no full Go manifest schema parity, project/repository identity sharing, semantic code graph persistence, memory promotion, vector retrieval, cloud graph, health API, or production dashboard integration. Tests cover stable/changed fingerprints, current visibility, private mode, symlink safety, revocation and graph referential integrity. No changes to Next.js or the archived Go implementation.
