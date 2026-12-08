# Technical Behavior

This document records the concrete functionality implemented and the current state of each tool and subsystem.

## Implemented

### Infrastructure

- Runtime `sqlx` queries: `sqlx::query` + `.bind()` throughout — no `DATABASE_URL` required at compile time.
- Migrations: `run_migrations()` uses `sqlx::migrate!("./migrations")`; failures surface as `Error::Migration(String)`. Active migrations: 0001 (initial schema), 0002 (episode decision links), 0003 (symbol end line), 0004 (bitemporal effective time), 0005 (symbol edges), 0006 (embeddings — `embedding BLOB` on decisions/constraints/symbols), 0007 (symbol enrichment + `contains` edge type), 0008 (entity nodes), 0009 (contains edge type), 0010 (communities + community_members), 0011 (routes), 0012 (episode and commit embedding columns), 0013 (commit_files), 0014 (file content hash), 0015 (claims), 0016 (evidence anchors + verifications), 0017 (index lanes), 0018 (freshness manifest cache), 0019 (drop unused `evidence_spans`), 0020 (per-file import tables), 0021 (pull request enrichment columns + `decision_git_links` dedup and unique index), 0022–0026 (refactor; see docs/REFACTOR.md: drop freshness manifests, supersession as a document fact, one representation per relation, commit symbol changes, symbol-lane observations), 0027–0028 (drop unread embedding and symbol-link columns), 0029–0030 (one open ADR version per file, one open git link), 0031 (close decisions that lead synthesis had recorded), 0032 (a commit or PR reference is not evidence), 0033 (view of the symbol edges that settled).
- SQLite: WAL mode, `PRAGMA foreign_keys=ON`, one writable connection per process (single-writer; read tools open their own read-only connection). All timestamps as ISO-8601 `TEXT`.
- Bitemporal schema: `valid_from`, `valid_to`, `ingested_at`, `source_time` on all meaningful entities.
- SQLite is the only runtime source of truth. There is no secondary embedded graph store or best-effort graph write path.
- MCP server: `src/server.rs` with `rmcp` proc-macro dispatch (`#[tool_router]` + `#[tool_handler]`).
- Daemon transport: Streamable HTTP mounted at `/mcp`; clients should preserve the `mcp-session-id` returned by `initialize`.
- Concurrency: each read tool runs on a dedicated read-only connection inside one read transaction; writers use the process's single writable connection and a per-repository file lock. While symbol ingest has committed file versions but not yet the derived graph (or died in between), the symbol lane is `indexing` and graph reads warn.
- Startup indexing: `--index-repo` runs `ingest_symbols` once after migrations and before serving requests; `--index-pattern` maps to the existing ingest pattern argument.
- Error types: `Storage`, `Migration`, `Parse`, `InvalidInput`, `Other`.

### `sync_adrs_from_git`

- Accepts `repo_path` + `adr_glob`.
- Walks matching files, parses each with `pulldown-cmark`-based ADR parser.
- Extracts: id, title, status, date, context, decision, consequences, supersedes, file/module/service mentions, constraints (obligation sentences in Decision and Consequences; every list item under a `Constraints` heading). Source line wrapping is removed before sentences are split.
- Upserts ADR documents, decisions, constraints, and `decision_code_links` for each file mention.
- Supersession is not resolved at ingest: it is derived on read from the current ADRs' `supersedes` / `superseded_by` fields and never closes an ADR. After processing all files, ADRs whose source file no longer exists are closed together with their decisions, constraints, claims, and links (`closed` in the result).
- Idempotent: re-syncing unchanged ADRs (same title, status, decision text) increments `unchanged`, not `synced`.
- A changed ADR closes its previous version: the old document and, through the single `close_decision` routine, its decisions with their constraints, claims, code links, git links, and touching temporal edges (the same cascade `retract` uses). The new decision version re-derives its commit links from already-ingested commits (`sync_commits::link_commit`), so editing an ADR does not drop its commit evidence.
- Per decision and per constraint, inserts a `claims` row (`evidence_grade = proven`) plus a content-hashed `evidence_anchors` row locating the governing ADR section (`Locator::Section`). Constraint claims carry an obligation `polarity` from `detect_polarity`. Records the `adr` index lane as `ok`.

### `find_decisions_for_code`

- Accepts `repo_path`, `target` (file, symbol, module, service), optional `known_at` (belief time) and `effective_at` (in effect by then: ADR date, else episode `occurred_at`, else first recorded). Unknown fields, including the former `valid_at`, are refused. Constraints are filtered by `known_at`, so retracted ones are not returned.
- **File**: normalizes path lexically (no filesystem touch), validates it doesn't escape the repo root, queries `decision_code_links`. If the file contains entries in the `routes` table, route info is appended to the response (route path, HTTP method, framework, and `handler_id` when the handler symbol is in the same file).
- **Symbol**: resolves every symbol of that exact name (`symbols_named`), then the decisions for each of their files; deduplicates by decision ID and reports when several files match.
- **Module / service**: resolved through `entity_nodes` — case-insensitive name match (typed nodes plus untyped episode-created ones) followed by open `mentions` Decision → Entity edges. Modules additionally fall back to path-segment matching over `decision_code_links` (module "storage" matches decisions linked to files under any `storage/` directory); the answer notes when a match came from the file-path fallback only. When no entity matches the exact name, a normalized-name retry runs (case, `-`/`_`/space/camelCase separators, generic `service`/`module`/`svc` words and a trailing plural `s` are ignored, so `billing-svc` matches `Billing Service`); such matches are labelled `via normalized name match: …` in the answer. An unresolved name yields a warning — with up to three `did you mean:` entity names sharing words with it — and never fabricated results; suggestions are never used as matches. There is no embedding-based matching (entity nodes carry no embeddings).
- Returns `ArchResponse` with decisions, constraints, warnings, and temporal context. The response carries no overall confidence.

### `ingest_symbols`

- Accepts `repo_path`, optional repo-relative `pattern` (glob, default `**/*`).
- Skips unsupported extensions and ignored build/dependency folders before reading files.
- **Per-file versions** (docs/REFACTOR.md D8): a `files` row is one observed content version of a path. Each eligible file is hashed; if the hash equals the current version's, the file is skipped (`files_unchanged`; `force: true` records a new version regardless). Otherwise one transaction closes the current version together with its symbols and routes and inserts the new version with everything parsed from it: symbols, the raw references the edge extractor saw (`symbol_refs`, in extraction order), local `var -> type` bindings (`symbol_bindings`), and routes. Rows of a version are never updated; history is the sequence of closed versions.
- **Retirement**: after the pass, current files that are no longer eligible (default pattern: deleted, ignored or unsupported) or, under a custom `pattern`, no longer on disk, have their version closed with its symbols and routes. A file that returns gets a new version.
- Extracts symbols through the enabled tree-sitter registry and stores start/end line spans plus enriched metadata: `signature`, `return_type`, `visibility`, `is_async`, `complexity` (cyclomatic, counted from control-flow nodes in the AST), and `decorators` (JSON array). Same-named symbols in one file (two `new` methods in two `impl` blocks) are distinct rows; where a name must stand for one symbol of a file (resolving a reference, a route handler) the first by position is used.
- **Derived graph**: `symbol_edges`, `file_imports` and communities are a pure function of the current versions (`domain::symbol_graph::derive`). Every run recomputes them in full from the stored observations and reconciles them against their open rows by natural key: rows no longer derived are closed, newly derived rows inserted, unchanged rows left alone. So an incremental run yields the same open state as a clean rebuild, a run over unchanged files writes nothing, and an unchanged caller's edge follows its target when the target's file changes. Resolution tiers, best first: receiver-type (0.9, a call on a local variable of a known type whose type contains exactly one member of that name), same-file (0.95), import (0.9), module path (0.8), repo-wide unique name (0.6), unresolved (0.3). Repeated references with the same source, target and resolution are one edge. Edge extractors identify a reference's source by name only. Where two functions of one file share a name, edges from it, or into it without a receiver type, are 0.4 (`ambiguous-caller`, `ambiguous-target`) and attributed to the first.
- The internal run returns an `IngestSymbolsResult` with structured total, processed, unchanged, community, and cancellation fields alongside the existing flattened `ArchResponse`; background job status reads these fields directly rather than parsing the display answer. A cancelled run keeps the file versions recorded so far; the next run derives from them.
- Derived passes:
  - **Containment**: `contains` edges for symbol pairs where one symbol's line range strictly spans another's. Graph snapshots surface these as symbol-to-symbol edges and keep file paths as symbol metadata; they do not synthesize file-to-symbol containment for grouping.
  - Routes are observed per file version (not derived): the extractor detects HTTP route definitions by walking the tree-sitter AST (`src/adapters/routes.rs`), stored in `routes` with the version, linked to the handler symbol when the handler is in the same file (confidence is currently a constant 1.0). Framework coverage: Express.js (JS/TS, `router.get('/path', handler)`), FastAPI (`@app.get('/path')`) and Flask (`@app.route('/path', methods=['GET'])`) for Python, Rust (Actix-web `#[get("/path")]` and `.route("/p", web::get().to(h))`, Axum `.route("/p", get(h).post(c))`, and Rocket, which shares Actix-web's attribute syntax and is told apart by the file mentioning `rocket`), Spring MVC (Java, `@GetMapping` / `@RequestMapping`), net/http, Gin, and chi (Go), ASP.NET Core (C#: `[Route]` + `[HttpGet]` controllers with `[controller]` / `[action]` tokens, absolute method routes, and `app.MapGet(..)` minimal APIs), Rails (Ruby: `root`, verbs with `to:`, `namespace` / `scope`, `resources` / `resource` with `only` / `except`, nested resources, `member` / `collection`; counted only inside a `routes.draw` block) and Sinatra (block-bodied verbs, only in files mentioning sinatra), and Laravel (PHP: `Route::` verbs, `match`, `any`, `view`, `resource` / `apiResource` with `only` / `except`, and `prefix` / `group` / `controller` groups). Not composed, as they need data flow or framework knowledge rather than syntax: ASP.NET `MapGroup(..)` variables, Axum `.nest(..)`, Laravel dotted nested resources, and Rails `concern` / `mount` / `devise_for`. `handler_id` is set to the handler symbol's ID when resolvable.
  - **Community detection**: label propagation over the derived resolved `calls`/`imports` edges clusters symbols into functional modules. Labels are derived from the longest common file path prefix combined with top symbol names; no LLM is required. A community's identity is its member set: an unchanged set keeps its row, a changed one is closed and a new one inserted.

### `inspect_change_against_decisions`

- Accepts `repo_path`, `files` (changed file paths), optional `change_summary`, optional `symbols`, optional `valid_at`.
- Expands the file set with the files of every symbol named in `symbols`.
- The change itself is not analysed, so nothing returned is an established violation. Each constraint of a current decision (not superseded, deprecated or rejected) is listed with the `basis` that connects it to the change, strongest first:
  - `names_changed_file`: the decision names a changed file (ADR text or episode `affected_files`);
  - `names_caller`: it names a file that calls into one, up to 3 hops over calls resolved at 0.5 or better, as believed at `valid_at`;
  - `shared_words`: only whole words of four or more characters (common words excluded) shared with a changed file's path or the summary. A reason to read it, nothing more.
- A decision that names a file has its constraints listed whether or not any word matches.
- Files whose calls into the change did not settle on one symbol are not walked; a warning names them (one hop).
- Within a basis, accepted decisions come first, then more shared terms. `status` carries the decision's authority; there is no confidence value.
- Accepts a `verify` mode (`fresh`/`skip`/`strict`), **defaulting to `strict`**. Unless `skip`, builds a freshness manifest over the flagged decisions' claims scoped to the changed-file set and attaches it as `freshness`; in `strict` mode a stale in-scope claim sets `refused` to a rebuild obligation naming the drifted anchors and the sync commands to run.
- The list is cut at `limit` (default 50), with `total_constraints` complete. `relevant_decisions` are those behind the listed constraints plus those naming a file in scope; text is snipped unless `include_full_text`.
- Returns `{ constraints_to_check, total_constraints, relevant_decisions, warnings, temporal_context, freshness?, refused? }`.

---

### `adr_lineage`

- Accepts `repo_path`, `adr_id`, optional `max_hops`.
- Derives supersession pairs from the current ADRs and walks both directions: ancestors (what this ADR superseded) and descendants (what later superseded this ADR). Either document's statement suffices.
- Returns `{ root, superseded, superseded_by, current_authority, warnings }`.
  - `root`: the queried ADR ID.
  - `superseded`: ordered list of ADR IDs that this ADR (or its ancestors) superseded.
  - `superseded_by`: ordered list of ADR IDs that supersede this ADR (or its descendants).
  - `current_authority`: the live accepted ADR at the end of the descendant chain, or `null` if the ADR is still current.
  - `warnings`: cycle detection warnings if a loop is encountered.

### `trace_call_path`

- Accepts `repo_path`, `symbol_name`, optional `file`, optional `direction` (`"outbound"` default, `"inbound"`, or `"both"`), optional `max_depth` (default 4), optional `min_confidence` (default 0.5), optional `valid_at`.
- Symbol names are matched exactly. Several matches resolve to the first by file and line, with a warning listing the others (`focused_file_brief` does the same); `file` picks one.
- BFS over `symbol_edges` filtered by `min_confidence` at traversal time and bounded by `max_depth`. An edge's confidence is how surely its names were resolved. A relationship is walked only if its name settled on one symbol (view `resolved_symbol_edges`, which every walk, caller list, community and snapshot reads). Where two functions of a file share a name, edges from it, or into it without a receiver type, are `ambiguous-caller` / `ambiguous-target`; a name several symbols define is unresolved. Neither is walked at any `min_confidence`. `unresolved` reports those touching the walked symbols with caller and candidate identities (grouped by name and candidate set: 10 entries, 5 candidates and 5 callers each, with totals), and names no stored symbol has.
- `valid_at` filtering: only edges where `valid_from <= valid_at AND (valid_to IS NULL OR valid_to > valid_at)` are traversed.
- Visited-set cycle detection prevents infinite loops on mutual recursion.
- Returns `{ root, chain, unresolved?, truncated, warnings }`. `truncated: true` when `max_depth` was reached and additional nodes exist. `root` is `null` when the symbol is not found in the index.

---

### `decision_coverage`

- Accepts `repo_path`, optional `path_prefix`, `limit` (default 30).
- Over current indexed files, counts those an open decision link names, grouped by directory.
- Returns `{ files_total, files_named, directories, unnamed_files, truncated, note }`. Directories are ordered by unnamed files; `directories` and `unnamed_files` are cut at `limit`.
- Links are file level and come from ADR text and episode `affected_files`. Absence of a link is not a finding about the code.

---

### `index_status`

- Accepts `repo_path`.
- Runs aggregate queries over existing tables; no new tables required.
- Returns `{ repo_path, index_state, lanes, warnings }`. `index_state` contains:
  - `adrs`: `{ total, last_sync_at }`
  - `files`: `{ total, last_ingested_at }`
  - `decisions`, `commits`: `{ total, embedded, coverage, last_ingested_at }` where `coverage = embedded / total` (1.0 when total is 0).
  - `constraints`, `episodes`, `pull_requests`, `symbols`: `{ total, last_ingested_at }`.
- `lanes` is one entry per recorded index lane (`adr`, `symbol`, `route`, `community`, `commit`, `pr`, `embedding`): `{ lane, last_ingested_commit, lag_commits, status, capabilities }`. `lag_commits` is `git rev-list --count <commit>..HEAD`; `capabilities` lists the query modes the lane currently enables.
- **No git HEAD** (not a git repo, or no commits yet): `lag_commits` is `null`, and `warnings` falls back to a timestamp comparison. For each source-derived lane (`adr`, `symbol`, `route`, `community`) it warns when a file has a modification time newer than the lane's `last_ingested_at`. Which files count follows ingest's own rules (build directories and `.archignore` are skipped; only formats with a registered extractor count, and the `adr` lane looks at documentation formats only). The scan stops at 200,000 files and the warning says so. A repo with a HEAD reports commit lag instead and gets no timestamp warning.

---

### `validate_adr`

- Accepts `repo_path`, `adr_path` (absolute or relative to repo root).
- Reads and parses the ADR file with the existing `adr_parser`.
- Validation checks: missing title, missing or empty decision text, missing status, unknown status value, duplicate ADR ID in `adr_documents` for the same repo, invalid supersession references (supersedes/superseded_by pointing to non-existent ADRs).
- Does not write to the database.
- Returns `{ valid, adr_id, title, status, errors, warnings }`. `valid` is `true` only when `errors` is empty.

---

### `check_consistency`

- Accepts `repo_path`, optional `valid_at`, optional `min_confidence` (default 0.0).
- Read-only; never auto-resolves. Three detectors populate `ArchResponse.conflicts` as explained candidates with per-conflict confidence:
  1. **Explicit edges** — open `conflicts_with` temporal edges between the repo's decisions, with endpoint labels and recording time.
  2. **Contradictory constraints** — pairs of open constraints from different decisions with opposite obligation polarity sharing ≥ 2 content terms covering at least half of the smaller term set. Polarity is read from the constraint's claim (`claims.polarity`, set at ingest) and falls back to a text scan ("must not", "never", "prohibit", ...) when no claim exists. Confidence 0.5, raised to 0.75 when the two decisions also govern overlapping files (via `decision_code_links`). Pairwise scan is skipped with a warning above 400 constraints.
  3. **Supersession inconsistencies** — a superseded ADR still open (`superseded_but_active`, 0.8) and mutual supersession (`supersession_cycle`, 0.9).
- Results are filtered by `min_confidence` and sorted by confidence descending; the answer string reports per-kind counts.

### `verify_claims`

- Accepts `repo_path` and one of `adr_id`, `decision_id`, `file`, `symbol`; optional `verify` mode.
- Resolves the target to a set of claim ids, verifies each claim's anchors against the current working tree, and returns `{ target, repo_ref, repo_commit, claims, manifest, warnings }`.
- Each claim entry carries its `evidence_grade`, per-anchor `freshness` + `edit_class` (`unchanged`/`shifted`/`affected`/`deleted`), the relocated locator when the span moved, the three-state `disposition` (`unaffected` / `affected` / `unprovable`), and the read-set identities its anchors do not cover.
- Immutable sources (episodes, PRs, commits) verify as fresh without filesystem access. Every verification reads the working tree; stored verifications are history, not a cache.

### `verify_index_integrity`

- Accepts `repo_path`, optional `adr_glob` (default `docs/adr/*.md`) and optional `symbol_glob` (the `pattern` the live symbol index was built with; default all supported files).
- Rebuilds the ADR lane in a throwaway in-memory store via a full `sync_adrs_from_git`, then diffs the declared-fact projection against the live index. The projection is a multiset of natural-key strings (no UUIDs or timestamps): per open claim (kind, polarity, normalized text, sorted anchor content-hashes); per ADR, the latest version's status, open/closed state, and title; stated supersessions; `adr_text` code links; and the open decisions and constraints. Links and edges are not filtered by their decision's validity, so an open row left on a closed decision shows up as a stale row.
- Returns `{ repo_path, consistent, lanes, warnings }`. The `adr` lane is `clean` or `divergent`, with `live_facts` / `rebuilt_facts` counts and `only_in_live` / `only_in_rebuild` projection keys. Counts are compared, not just presence: a key held in both with different counts reads `key (xN vs xM)`. The `symbol` lane is audited the same way and is `not_audited` (with a `note`) when the live index has no symbol lane; `commit` is always `not_audited` because it has no incremental path.
- The symbol projection (`symbol_declared_facts`) keys on file path and symbol name, never UUIDs: open symbols with their enrichment fields, open call-graph edges (type, target, resolution tier, confidence), open file imports, and open routes. Communities are excluded (a derived summary, not a declared fact). Edges are not filtered by their source symbol's validity, so an open edge left on a retired symbol shows up as a stale row.
- The rebuild runs inside `embeddings::without_provider`, so it makes no embedding calls even when `WEAVER_EMBEDDING_PROVIDER` is configured (the scratch store never needs vectors, and they would cost provider requests). The scope is task-local, so concurrent tool calls keep their provider.
- Off the query hot path; exercised by `tests/index_integrity.rs`.

### `diff_architecture`

- Accepts `repo_path`, `from` (ISO-8601 or git ref), optional `to` (ISO-8601 or git ref; defaults to now).
- Resolves git refs to commit timestamps using the `git2` crate; ISO-8601 strings are used directly.
- Queries `decisions`, `constraints`, and `adr_documents` for rows whose `valid_from` falls in `[from_ts, to_ts)` (added) or whose `valid_to` falls in `[from_ts, to_ts)` (removed).
- Returns `{ from_timestamp, to_timestamp, decisions_added, decisions_removed, constraints_added, constraints_removed, adrs_added, adrs_removed, summary }`. Summary is a human-readable one-liner.

---

### `sync_incremental`

- Accepts `repo_path` and optional `adr_glob` (default `"docs/adr/*.md"`).
- Runs `sync_adrs_from_git`, then `ingest_symbols`, over the working tree. Both write only content that differs from what is stored, so the result equals a clean rebuild (oracle test `sync_incremental_matches_clean_rebuild`). It does not decide what to run from a git diff: a reverted edit or a checkout differs from the index without appearing in one.
- Returns `{ adrs_synced, adrs_unchanged, adrs_closed, files_processed, files_unchanged, warnings }`.

---

## Test Coverage

Unit tests sit beside the code they cover. Contract tests under `tests/` state what must hold across tools:

| Test binary | Contracts |
|---|---|
| `lifecycle_contracts` | re-sync writes nothing; supersession; ADR edits keep history and evidence; retraction cascade; symbol versions; interrupted and concurrent writers; verification of uncommitted edits |
| `ownership_contracts` | rows survive replacement of other sources' rows; episodes are atomic |
| `upgrade_contracts` | a pre-0022 database with data migrates without losing recorded knowledge |
| `index_integrity` | incremental sync equals a clean rebuild |
| `mcp_contracts` | the built binary over stdio MCP: indexing, query, change inspection, drift refusal, guarded deletion |
| `fixture_repo`, `oracle_offline` | end-to-end pipeline over a real repository; the oracle makes no provider calls |

Run `cargo test`.

---

## Tracked Paper-Alignment Gaps

These are known gaps against the Codebase-Memory (arXiv 2603.27277) and Zep/Graphiti directions. They are tracked explicitly so the current implementation does not imply support it does not have:

- Effective time: decisions have an effective start only. Nothing records when one ceased to apply (`effective_to` is never written), episodes have no effective date apart from `occurred_at`, and only `find_decisions_for_code` asks by it.
- Entity resolution for episode-sourced decisions: `entity_nodes` is populated, and `record_observation` folds repetitions within an episode and links restatements of other sources' decisions with `supports` edges; it never merges across sources.
- General graph traversal: `impact_of` traverses the `graph_edges` view for impact/reachability from a given ADR; `query` fuses keyword, semantic, and graph retrieval via RRF, including commit-bridged neighbor expansion. Traversal reads the `graph_edges` view, derived from the typed tables; commit and PR references appear there as `refers_to`.
- Build topology: `sync_build_graph` records a Cargo workspace's packages, the dependencies between them (only those a manifest names by `path`), their targets, and what the compiler's dep-info shows each compilation unit read (a unit is Cargo's own: configuration plus dep-info stem), as belief-time rows. The build never removes a symbol relationship from a walk: one from a package to another it has no recorded dependency path to is marked (`no-declared-dependency`) and still walked, and for a `valid_at` before the topology was recorded nothing is marked (the earlier topology is unknown, and the result says so). A file belongs to a package by directory (Rust sources, manifests, `Cargo.lock` only) or by observation (a compiler read it), reported separately; what a unit read is what it read then, and is kept after the files change or go. `sync_bazel_capture` (experimental) records captured `bazel query`/`cquery` output as Bazel states it; a capture speaks only for the targets it describes, and labels it does not describe stay of unknown kind. Nothing about test outcomes is recorded.
- Git evidence graph: `commits` and `decision_git_links` are populated by `sync_commits_from_git`. `pull_requests` and `ref_type='pr'` links are populated by `sync_prs_from_git`, which derives PRs from merge/squash commits and optionally enriches them from the GitHub API.
- `evidence_spans`: dropped in migration 0019. Superseded by the Phase 4
  claims / evidence-anchor model (`docs/DESIGN-claims-and-freshness.md`):
  `claims`, `evidence_anchors`, `evidence_verifications`, `index_lanes`, and
  `freshness_manifests` (migrations 0015–0019). ADR sync, episode ingestion, and
  commit linking populate them; `verify_claims`, `verify_index_integrity`, and
  the `freshness` manifests on `query` / `find_decisions_for_code` /
  `inspect_change_against_decisions` read them.

---

## Provider Traits

### `EmbeddingProvider` (`src/embeddings.rs`)

Trait with two methods:
- `async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>>` — embed a single text; override point for each backend.
- `async fn embed_chunked(&self, text: &str, max_chars: usize) -> anyhow::Result<Vec<f32>>` — **default method**: splits text with `text-splitter`, embeds each chunk, returns component-wise average. Providers may override for native batching.

Concrete implementations: `LmStudioEmbeddingProvider`, `OllamaEmbeddingProvider`, `OpenAIEmbeddingProvider`.

Factory: `provider_from_env() -> Option<Box<dyn EmbeddingProvider>>` reads `WEAVER_EMBEDDING_PROVIDER`.

Utilities: `pack_f32` / `unpack_f32` (little-endian f32 blob), `cosine_similarity`.

There is no language-model provider. Episode fact extraction (`LlmProvider`, `src/llm.rs`) was removed: its only product, free-text fact edges, was read by no tool (docs/REFACTOR.md D53). Weaver calls no model; the agent that uses it interprets what it retrieves.

---

## How to Run

Build:

```sh
cargo build
```

Run with PowerShell environment variables (Windows):

```powershell
$env:WEAVER_EMBEDDING_PROVIDER = "lmstudio"
$env:WEAVER_EMBEDDING_URL      = "http://localhost:1234"
$env:WEAVER_EMBEDDING_MODEL    = "text-embedding-harrier-270m"

cargo run -- --db .\arch.db
```

Or pass configuration as CLI flags (cross-platform):

```sh
cargo run -- --db ./arch.db \
  --embedding-provider lmstudio \
  --embedding-url http://localhost:1234 \
  --embedding-model text-embedding-harrier-270m \
  --llm-provider lmstudio \
  --llm-url http://localhost:1234 \
  --llm-model bonsai-1.7b \
  --llm-api-key lm-studio
```

No `DATABASE_URL` environment variable required.

---

## Next Steps

- Code retrieval tools (`get_code_snippet`, `search_code`) with path containment.

