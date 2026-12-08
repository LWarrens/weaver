# Implementation status

Changelog of what has landed, by phase. Overview and current capabilities are in the [README](../README.md).

## Implementation Phases

### Phase 1 ✅

- Rust workspace and MCP server skeleton
- SQLite migrations and bitemporal schema
- ADR markdown parser (`pulldown-cmark`)
- `sync_adrs_from_git` — parses ADRs, upserts decisions, constraints, and code links
- `find_decisions_for_code` — file-level, symbol-level, and module/service-level resolution (entity mentions + path-segment fallback)

### Phase 2 ✅

- tree-sitter symbol extraction (Rust)
- `ingest_symbols` — walks repo, applies repo-relative glob filters, extracts supported symbols, and persists symbol spans
- `find_decisions_for_code` extended to resolve by symbol name
- `inspect_change_against_decisions` — constraints that may bear on a change, each with its basis and the decision's status
- `query` — keyword search across decisions and ADR titles
- `generate_adr_draft` — sequential-ID draft generation with related decision linking

### Phase 3 ✅

- `record_observation` (was `record_decision_episode`) — plain-text observations, optional decisions; episode ingestion from discussions, PR comments, meeting notes; ingest-time embedding
- `get_graph_schema` — concrete schema introspection
- `get_architecture` — high-level ingested-memory summary with community detection results
- Entity resolution for episode-sourced decisions: `entity_nodes` table plus restatement detection (normalized-exact or embedding similarity), linked with `supports` edges; every source keeps its own decision
- `temporal_edges` populated for ADR-typed edges (`applies_to`, `depends_on`, `conflicts_with`), with `defines`, `imposes`, `refers_to` and `includes` projected from their typed tables by the `graph_edges` view
- Vector embedding support: LM Studio, Ollama, OpenAI providers; chunked embedding via `text-splitter`; cosine similarity search over decisions and commits
 - `embed_all` — backfill embeddings for existing data without embeddings
 - Semantic search end-to-end in `query` via RRF (keyword + semantic + graph)
- (Removed in D53: the LLM provider trait and episode fact extraction; Weaver calls no model.)
- Embedding provider trait (`src/embeddings.rs`) with `embed_chunked` default method for chunked embedding
- Call graph extraction via tree-sitter AST edges in `symbol_edges`
- Structural `contains` edges in `symbol_edges` (impl→method, class→method)
- Label propagation community detection stored in `communities` / `community_members`
- HTTP route detection via regex, stored in `routes` table, linked to handler symbols
 - `impact_of` — graph traversal from an ADR across `temporal_edges`
 - `sync_commits_from_git` — git commit ingestion and `decision_git_links` population; ingest-time embedding
 - `sync_prs_from_git` — pull request ingestion derived from merge/squash commits, with optional GitHub API enrichment, `ref_type='pr'` decision links, and episode/fact mining from PR text
 - `adr_lineage` — supersession chain traversal, derived from ADR `supersedes` / `superseded_by` statements
 - `retract` — soft-delete decisions, constraints or episodes recorded in error; cascade from decision to constraints; optional correction episode
 - `propose_links` — suggest candidate links (decisions, commits, symbols, routes) for an ADR with explicit confidence scores; never auto-promoted
 - `find_stale_decisions` — detect accepted decisions whose linked files or symbols have diverged from implementation reality; five heuristic staleness signals (including `drifted_evidence` from failed anchor verifications)
 - `trace_symbol_history` — reconstruct the full architectural timeline for a named symbol across decisions, constraints, commits, and episodes
 - `trace_call_path` — directional call-chain traversal (inbound/outbound/both) via `symbol_edges`; cycle-safe BFS with configurable depth and confidence threshold
 - `decision_coverage` — files per directory that current decisions name, and those they do not
 - `index_status` — indexing freshness, entity counts, and embedding coverage per entity type
 - `validate_adr` — structural and consistency validation for an ADR file against the ingested knowledge graph
 - `check_consistency` — cross-ADR conflict explanation: explicit conflict edges, contradictory constraints, supersession inconsistencies
 - `diff_architecture` — temporal diff of decisions, constraints, and ADRs between two timestamps or git refs
 - `sync_incremental` — brings the ADR and symbol lanes up to date with the working tree, writing only what differs
- Symbol enrichment: `signature`, `return_type`, `visibility`, `is_async`, `complexity`, `decorators` extracted from the same tree-sitter pass
- Content-hash incremental skipping in `ingest_symbols`: unchanged files are skipped; changed files retire old symbols before re-inserting
- Stale symbol retirement: symbols from renamed or deleted files have `valid_to` set rather than being left as ghost records
 - `embed_all` — backfills decision and commit vectors with `buffer_unordered(8)`
 - Background jobs: `ingest_symbols` returns a `job_id` and streams progress; polled via `job_status` (JSON: running/done/failed/cancelled, progress, result); `cancel_job` stops a running ingest
 - `focused_file_brief` — one-call compact brief (exports, cross-file callers/callees, governing ADRs, recent commits) for a file or symbol
 - `list_repos` / `delete_repo` — repository inventory and irreversible per-repo purge
 - `get_graph_snapshot` — node/edge snapshot for the manager client's graph view
 - `reload_daemon` — hot-reload the Streamable HTTP daemon with no port gap (`--daemon` mode only)

### Phase 4 ✅

Claims, content-hashed evidence anchors, per-evidence freshness, and per-view freshness manifests. See `docs/DESIGN-claims-and-freshness.md`.

- `claims` — decisions and constraints decomposed into individually verifiable assertions, each with an `evidence_grade` (`unknown` / `partial` / `proven`) set at ingest and an obligation `polarity` for constraints
- `evidence_anchors` — content-hashed citation spans (`sha256(normalize_ws(text))` over the span only), canonical identity `(source_kind, source_uri, subpath)`, idempotent insertion; populated by ADR sync (ADR section anchors), episode ingestion (episode-content + resolved-symbol-span anchors)
- `evidence_verifications` — append-only per-anchor checks against the working tree: `edit_class` (`unchanged` / `shifted` / `affected` / `deleted`), `freshness` (`fresh` / `stale`), relocated locator; made whenever a request needs them
- Three-state claim `disposition`: `unaffected` / `affected` / `unprovable` (terminal)
- `verify_claims` — per-anchor freshness and per-claim disposition for an ADR, decision, file, or symbol
- `freshness` manifests attached to `query`, `find_decisions_for_code`, and `inspect_change_against_decisions` via a `verify` mode; `verify: strict` refuses a stale response with a rebuild obligation (default for `inspect_change_against_decisions`)
- `index_lanes` — per-lane last-indexed commit, commit lag vs HEAD, status, and query capabilities, surfaced by `index_status`
- `verify_index_integrity` — offline ℱ(G) = ℱ(G) oracle: full ADR-lane re-sync vs. live index, run in CI
- `find_stale_decisions` gains a `drifted_evidence` signal; `check_consistency` reads `claims.polarity`; `retract` closes claims on cascade
- migration 0019 drops the never-populated `evidence_spans` table

---
