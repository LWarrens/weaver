# Internals

Storage schema, temporal model, graph model, and repository layout. See [TOOLS.md](TOOLS.md) for tool contracts and [DESIGN-claims-and-freshness.md](DESIGN-claims-and-freshness.md) for the claims layer.

## Storage

**SQLite** for MVP. The storage layer is abstracted so Postgres can replace it later without changing tool logic.

### Core Tables

| Table | Purpose |
|---|---|
| `repositories` | Tracked repositories |
| `adr_documents` | Parsed ADR markdown files |
| `decisions` | Extracted decision records linked to either ADRs or episodes |
| `constraints` | Obligations imposed by a decision |
| `files` | Observed content versions of source files (one open version per path) |
| `symbols` | Symbols of a file version |
| `symbol_refs` | Raw references extracted from a file version (resolution is derived) |
| `symbol_bindings` | Local `var -> type` bindings of a file version (receiver-type resolution) |
| `routes` | HTTP routes of a file version |
| `symbol_edges` | Derived: typed edges between symbols (CALLS, IMPORTS, contains) |
| `file_imports` | Derived: resolved imports per file |
| `commits` | Git commits |
| `commit_files` | Files touched by each commit (co-change analysis) |
| `pull_requests` | Pull requests derived from merge/squash commits, optionally GitHub-enriched |
| `episodes` | Recorded architectural events |
| `entity_nodes` | Canonical entity identity and resolution for episode-sourced facts |
| `decision_code_links` | Decision ↔ file/symbol links |
| `decision_git_links` | Decision ↔ commit/PR links |
| `temporal_edges` | Stored typed, time-bounded edges with no other home (applies_to, depends_on, conflicts_with, supports, mentions, facts) |
| `graph_edges` (view) | The traversal surface: `temporal_edges` plus `defines`/`imposes` (foreign keys), `refers_to` (`decision_git_links`), `includes` (`pull_requests.merge_sha`) |
| `communities` | Derived: symbol clusters detected by label propagation (identity = member set) |
| `community_members` | Symbol membership in communities |
| `claims` | Verifiable assertions decomposed from decisions and constraints |
| `evidence_anchors` | Content-hashed citation spans backing each claim |
| `evidence_verifications` | Append-only per-anchor freshness checks against the working tree |
| `index_lanes` | Per-lane index freshness (last commit, status, capabilities) |

### What can be rebuilt

The database is one file, but its rows are not equally replaceable. Anything that deletes, resets or migrates rows has to respect this.

| Class | Rows | If lost |
|---|---|---|
| Recorded knowledge | `episodes`; decisions owned by an episode with their constraints, claims, anchors, code links and edges; observations stored by the removed lead synthesis; retractions (closed rows and their correction episodes) | Gone. No source holds them. |
| History | closed versions in every lane (what Weaver believed, and when); `evidence_verifications` | Not reproduced by re-syncing: a fresh index starts believing today. |
| Current index | `files` and everything parsed from them; `adr_documents` and ADR decisions; `commits`, `commit_files`, `commit_symbol_changes`; `pull_requests`; derived commit and PR links; `build_packages`, `build_dependencies`, `build_targets` | Rebuilt by `sync_adrs_from_git`, `ingest_symbols`, `sync_build_graph` (runs `cargo metadata`), `sync_commits_from_git`, `sync_prs_from_git`. PR enrichment and mined facts depend on GitHub and the model. |
| Derived | `symbol_edges`, `file_imports`, `communities`, `index_lanes`, `graph_edges` (view), embeddings | Recomputed (embeddings by `embed_all`). |

Rules:

- Rows belong to one source. ADR rows are replaced when the document changes, so nothing an episode or PR contributed may live only on them.
- A migration may reset index and derived rows. It may move recorded knowledge but not drop it.
- "Delete the database and re-index" loses the first two classes. `delete_repo` asks for `include_episodes` before destroying the first.
- A retraction closes rows. It holds across every later version of an ADR while the retracted statement reads the same; a reworded statement is a new one.
- An episode owns what it states. Sameness between sources is a `supports` edge, never a shared row.
- An episode is recorded in one transaction, as is each ADR version. Writers of a repository, in any process, take its lock (`<database file>.<repository id>.lock`; the empty files stay behind).

---

## Temporal Model

| Column | Meaning |
|---|---|
| `valid_from` / `valid_to` | Belief time: when Weaver held the row, half-open `[from, to)`; `valid_to` null = held now |
| `ingested_at` | When the row was written |
| `source_time` | When the source artifact was authored or committed |
| `effective_from` | When an ADR says its decision takes effect |

A read tool runs on its own connection in one read transaction, so one answer never mixes two states. Symbol ingest is not one transaction: while the lane reads `indexing`, graph answers warn that relationships may be missing.

These are three separate times. Belief: `valid_at` on any tool, `known_at` on `find_decisions_for_code`. Effective: `effective_at`, only on `find_decisions_for_code`; it has a start (ADR date, else episode `occurred_at`, else first recorded) and no end. Observation (`source_time`, episode `occurred_at`): stored per source, dates history events (`clock: source`), and no decision lookup filters by it except through that fallback. The ADR date is read only from a `Date:` line under `## Status`. Versioned rows are never updated in place: a change closes the row and inserts another.

## Meaning of `confidence`

There is no response-level confidence, and the stored values are not one scale. On symbol edges it is how surely names were resolved (see `resolution`). On commit and PR links it is 0.95 for an explicit ADR reference and 0.6 for shared title words. On extracted facts it is the model's own claim. Authority comes from a decision's `status`, currency from freshness, and relevance from a result's rank or `basis`; none of these is confidence.

---

## Graph Model

Architectural knowledge is stored in SQLite tables. Supersession is derived from the ADR rows' `supersedes` / `superseded_by` fields. `temporal_edges` holds only relations with no typed home (`applies_to`, `depends_on`, `conflicts_with`, `supports`, `mentions`); the `graph_edges` view adds `defines`, `imposes`, `refers_to` and `includes` from their foreign keys and link tables, and is what `impact_of` and `query`'s graph expansion traverse (ADR-0007). `symbol_edges` holds symbol-level edges (CALLS, IMPORTS, contains), derived by `ingest_symbols` from the per-file observations (`symbols`, `symbol_refs`, `symbol_bindings`) and reconciled on every run. Files remain the location/indexing layer for paths, hashes, ADR links, commits, and routes; symbol graph views keep file paths as symbol metadata instead of organizing symbols through synthetic file-to-symbol containment.

### Node Types

`ADR`, `Decision`, `Constraint`, `Repository`, `Commit`, `PR`, `File`, `Symbol`, `Module`, `Service`, `Episode`

### Edge Types

| Edge | Meaning |
|---|---|
| `defines` | ADR defines a Decision (`decisions.adr_id`, via `graph_edges`) |
| `imposes` | Decision imposes a Constraint (`constraints.decision_id`, via `graph_edges`) |
| `applies_to` | Constraint/Decision applies to a File/Symbol/Module/Service |
| `refers_to` | Commit/PR refers to a Decision (`decision_git_links`, via `graph_edges`) |
| `modifies` | Commit modifies a File/Symbol |
| `affects` | Change affects a Decision area |
| `supersedes` | ADR supersedes another ADR |
| `mentions` | ADR mentions a File/Module/Service |
| `conflicts_with` | Decision conflicts with another |
| `supports` | Decision supports another |
| `depends_on` | Module/Service depends on another |
Every edge has `valid_from`, `valid_to`, `ingested_at` and `confidence`.

---

## Project Structure

```text
src/
  main.rs
  server.rs             # MCP tool router (stdio + daemon share this)
  daemon.rs             # Streamable HTTP daemon + hot-reload handle
  embeddings.rs         # EmbeddingProvider trait + LM Studio / Ollama / OpenAI impls
  error.rs
  bin/

  tools/
    adr_lineage.rs
    architecture_query.rs
    check_consistency.rs
    delete_repo.rs
    diff_architecture.rs
    embed_all.rs
    find_decisions.rs
    decision_coverage.rs
    find_stale_decisions.rs
    focused_file_brief.rs
    freshness.rs
    generate_adr_draft.rs
    generate_adr_patch.rs
    get_architecture.rs
    get_graph_schema.rs
    get_graph_snapshot.rs
    impact_of.rs
    index_status.rs
    ingest_symbols.rs
    inspect_change.rs
    json_utils.rs
    list_repos.rs
    propose_links.rs
    record_episode.rs
    retract.rs
    sync_adrs.rs
    sync_commits.rs
    sync_incremental.rs
    trace_call_path.rs
    trace_symbol_history.rs
    validate_adr.rs
    verify_claims.rs
    verify_evidence.rs
    verify_index_integrity.rs

  domain/
    entities.rs
    adr_parser.rs
    anchors.rs           # whitespace normalization, content/context hashing, anchor construction
    claims.rs            # claim builders + obligation-polarity detection
    completeness.rs      # read-set coverage check
    reconciliation.rs
    scoring.rs

  storage/
    mod.rs
    sqlite/           # SqliteStore split by query family
      mod.rs          # types, connect/migrations, row converters
      repositories.rs
      adrs.rs
      decisions.rs
      episodes.rs
      symbols.rs
      search.rs
      embeddings.rs
      call_paths.rs
      entities.rs
      git.rs
      graph.rs
      build.rs          # build topology: packages, dependencies, targets, observed inputs, impact
      claims.rs         # claims, evidence anchors, verifications, index lanes, manifest cache
      tool_support.rs

  adapters/
    edges.rs
    registry.rs
    symbols.rs

migrations/           # 0001_initial.sql … 0021_pull_request_enrichment.sql (repo root)
scripts/
  install-weaver-task.ps1    # register the logon-start scheduled task (Windows)
  uninstall-weaver-task.ps1
  run-weaver-daemon.ps1      # daemon launcher with logging; used by the task
start.ps1             # dev: run daemon + manager-client dev server together
```

---

## Key Rules

### Temporal Integrity

* Historical facts are never destructively overwritten
* Supersession closes `valid_to` on the old fact and creates a new one
* `valid_at` queries use the bitemporal model — not "latest wins"

### Reconciliation

When sources disagree:

* Git wins for repository state
* ADR markdown wins for accepted decisions
* `accepted` > `proposed`
* `superseded` / `deprecated` ≠ current guidance
* Inferred relationships must be labeled with confidence
* Conflicts must be surfaced, not suppressed

### Writes Are Controlled

* No freeform memory
* No vague entities
* No duplicate decisions
* No implicit acceptance of decisions
* No invented links without confidence scores

---

## Non-Goals

* Not a chatbot
* Not a replacement for ADR files
* Not a general-purpose knowledge graph
* Not an autonomous architect
* Not a system that silently "figures things out"
* Does not use vector search as source of truth
* Does not collapse ADR status into a flat field without a supersession relation

---

## Design Philosophy

Architecture decays without pressure.
Memory systems drift without constraints.
Agents will take shortcuts unless prevented.

This system enforces:

* explicit structure
* bitemporal evidence
* canonical truth sources
* constrained writes
* visible conflicts

---
