# weaver

weaver is an MCP server that gives a coding agent an architectural memory. It ingests your
ADRs, git history, and source symbols into one bitemporal SQLite store, then answers *"what
governs this code, and can we still prove it?"* with a citation trail instead of a guess.

Every answer carries its evidence - the ADR section, the commit, the symbol span - plus a
freshness verdict computed against your working tree. When the evidence behind a decision has
drifted, weaver tells you, or refuses the answer, rather than repeating a claim it can no
longer support.

This is not a chatbot. It's an architectural control plane.

## Why

Most systems carry three disconnected truths:

- **Code** shows what exists.
- **Git** shows what changed.
- **ADRs** show why it was decided.

Nobody reconciles them. Accepted decisions quietly go stale. Constraints get violated during a
change because nothing connected the constraint to the file being edited. Architectural intent
drifts from the implementation until the `docs/adr/` folder is archaeology. An agent told to
"follow the architecture" has no way to tell a live decision from a superseded one.

weaver keeps the three aligned, with SQLite as the bitemporal source of truth and every fact
tagged with when it was true, when weaver learned it, and how confident it is.

![Code (what exists), Git (what changed), and ADRs (why it was decided) feed weaver's bitemporal SQLite store, which tags every fact with when it was true, when it was learned, and how confident it is, and returns an answer plus its evidence and a freshness verdict checked against your working tree](docs/diagrams/three-truths.png)

**An agent about to change your code.** Before it edits `orders/handler.rs`,
`inspect_change_against_decisions` lists the constraints that bear on the change, says why, and - by
default - refuses to answer from evidence that has drifted, handing back the exact stale
anchors and the sync command to refresh them.

**A human doing archaeology.** `trace_symbol_history` reconstructs when a symbol appeared,
which decisions governed it at each point, and which commits and episodes touched them - a
timeline instead of a `git log` spelunk.

**CI drift detection.** `find_stale_decisions` and `verify_index_integrity` run in a pipeline
to flag accepted decisions whose files were deleted, whose symbols vanished, or whose cited
evidence no longer hashes to what the ADR claimed.

## What comes out

A query returns the answer *and* what backs it:

```json
{
  "answer": "The order service uses event sourcing for auditability and replayability, per ADR-0042.",
  "decisions": [
    { "id": "ADR-0042", "title": "Use event sourcing for order lifecycle",
      "status": "accepted", "valid_from": "2023-04-10T00:00:00Z", "valid_to": null }
  ],
  "constraints": [
    { "id": "c-0091", "text": "Order state must never be mutated in place" }
  ],
  "evidence": [
    { "type": "commit", "ref": "a3f1d9b", "summary": "Introduced event store for order domain" }
  ],
  "warnings": [],
  "conflicts": [],
  "temporal_context": { "valid_at": null, "ingested_at": "2026-05-03T00:00:00Z" }
}
```

Nothing weaver stores is a bare string. Every claim is graded on two independent axes:

- **`evidence_grade`** - `unknown` / `partial` / `proven`, set once at ingest. Model-extracted
  text never enters at `proven`.
- **`freshness`** - `fresh` / `stale`, recomputed against your working tree from the content
  hash of the cited span.

From those, a claim's **`disposition`** is `unaffected` (all citations still hash clean),
`affected` (stale citations were relocated), or `unprovable` - a citation moved and could not
be found again, or the claim was never anchored. `unprovable` is terminal, not "low
confidence." Under `verify: strict`, an in-scope stale claim populates `refused` with a
rebuild obligation instead of returning a normal answer.

![A claim carries an evidence_grade set at ingest; re-hashing its cited spans against the working tree resolves its disposition to unaffected (all citations hash clean), affected (stale citations relocated), or the terminal unprovable (a citation moved and was not found again, or was never anchored). unaffected and affected return a normal answer; an in-scope unprovable claim under verify strict is routed to refused with a rebuild obligation](docs/diagrams/claim-lifecycle.png)

## Quickstart

```bash
cargo build --release

# Run the daemon, indexing a repo on the way up
./target/release/weaver \
  --db ./arch.db --daemon --bind 127.0.0.1:8444 \
  --index-repo /path/to/your/repo
```

Point an MCP client at `http://127.0.0.1:8444/mcp`, then:

```jsonc
// once, and again whenever ADRs change
sync_adrs_from_git   { "repo_path": "/path/to/your/repo", "adr_glob": "docs/adr/*.md" }

// what governs this file?
find_decisions_for_code { "repo_path": "/path/to/your/repo",
                          "target": { "file": "src/orders/handler.rs" } }
```

The SQLite file is created on first run. Embeddings are optional (see
[Configuration](#configuration)); without them, `query` runs keyword + graph retrieval and
episodes are stored without extraction.

## Core concepts

- **SQLite is the source of truth.** Not the graph, not the vector index - those are derived
  query surfaces. One writer, WAL, every row bitemporal.
- **ADRs are evidence, not memory.** weaver reads `docs/adr/*.md` as human-facing evidence for
  accepted decisions; the decisions live in the database with a supersession relation, so
  `accepted` and `superseded` never collapse into one flat field.
- **Bitemporal.** `valid_from` / `valid_to` (when weaver believed it) are tracked separately
  from `source_time` (when the source artifact was written). History is closed, never
  overwritten.
- **Claims + anchors.** Decisions and constraints decompose into individually verifiable
  claims, each pinned to a content-hashed span of an ADR section, a commit, or a symbol.
- **Retrieval is three retrievers.** `query` merges keyword (BM25) and semantic (embeddings)
  ranks with Reciprocal Rank Fusion; decisions only graph expansion reached follow, named as
  related rather than matching.
- **Nothing is auto-promoted.** Inferred links carry confidence scores and stay candidates.
  Discussion is never silently upgraded to an accepted decision. A wrong record is `retract`-able
  with an audit trail (retraction and its correction note are one transaction).

## Tools

37 MCP tools, all returning strict JSON, in two sets. Full request/response contracts:
**[docs/TOOLS.md](docs/TOOLS.md)**.

**The agent surface** (the default: stdio `--surface agent`, daemon `/mcp`) is seven tools for ordinary
engineering work, none of which has to be called before another:

| Intention | Tool |
|---|---|
| Ask what is known | `query` (decisions, constraints, and recorded observations by topic) |
| Know what applies to code | `find_decisions_for_code`, `focused_file_brief` |
| Check a change | `inspect_change_against_decisions` |
| Remember, correct | `record_observation` (plain text), `retract` |
| Keep the index current | `sync_incremental` |

**The full surface** (`--surface full`, daemon `/admin/mcp`) adds data acquisition (`sync_adrs_from_git`,
`ingest_symbols`, `sync_commits_from_git`, `sync_prs_from_git`, `sync_build_graph`, `sync_bazel_capture`,
`embed_all`, `job_status`, `cancel_job`), specialised investigation (`trace_call_path`, `impact_of`,
`trace_symbol_history`, `adr_lineage`, `diff_architecture`, `get_architecture`, `find_stale_decisions`,
`check_consistency`, `decision_coverage`, `propose_links`, `verify_claims`), ADR authoring
(`generate_adr_draft`, `validate_adr`, `generate_adr_patch`) and administration (`list_repos`,
`index_status`, `delete_repo`, `get_graph_schema`, `get_graph_snapshot`, `verify_index_integrity`,
`reload_daemon`). People, scripts and the manager client use it.

## The manager client

`manager-client/` is a browser UI (Svelte + Vite) that connects straight to the daemon's
Streamable HTTP endpoint. It renders the knowledge graph as a 3D force-directed view -
decisions, files, symbols, commits, and constraints, colored by kind
and edge type - and exposes every tool as a form with results inline.

<!-- media: replace with a real screenshot / clip once captured -->
<!-- ![weaver manager client - 3D knowledge graph view](docs/media/manager-client.png) -->

_Screenshot to come._

```bash
./start.ps1          # daemon (debug) + Vite dev server on :5173, from an external terminal
```

or `cd manager-client && npm install && npm run dev` against an already-running daemon.

## Building

```bash
cargo build --release
# binary: target/release/weaver
```

Requires a recent stable Rust toolchain.

### Install on Linux

On a systemd-based Linux desktop, install the release binary and a user service with:

```bash
./scripts/install-weaver-linux.sh
```

This installs `weaver` to `~/.local/bin`, creates a minimal configuration at
`~/.config/weaver/config.yaml`, stores the SQLite database under `~/.local/share/weaver`, and
starts the daemon at login. Existing configuration is preserved when reinstalling. Inspect it
with `systemctl --user status weaver` and follow logs with
`journalctl --user -u weaver -f`.

To remove the service and binary while preserving configuration and data:

```bash
./scripts/uninstall-weaver-linux.sh
```

## Running

```bash
# stdio (one-off clients)
cargo run -- --db ./arch.db

# Streamable HTTP daemon (persistent clients - preferred)
cargo run -- --db ./arch.db --daemon --bind 127.0.0.1:8444
#   endpoint: http://127.0.0.1:8444/mcp
```

`--index-repo /path/to/repo` (or `WEAVER_INDEX_REPO`) runs `ingest_symbols` once at startup,
before serving requests. `--config .weaver.yaml` loads settings from YAML; with no config
path, CLI flags, or `WEAVER_*` env vars, weaver looks for `.weaver.yaml` in the working
directory. CLI flags and env vars override YAML.

```yaml
# .weaver.yaml
db: ./arch.db
daemon: true
bind: 127.0.0.1:8444

embedding_provider: lmstudio      # lmstudio | ollama | openai
embedding_url: http://localhost:1234
embedding_model: text-embedding-3-small

projects:
  - path: .
    pattern: src/**/*.rs
```

On Windows, weaver is not a service - the daemon calls a `localhost` embedding provider
that lives in your interactive session. Use the logon-start scheduled task instead:

```powershell
cargo build --release
.\scripts\install-weaver-task.ps1     # -RunNow to also start it now
```

## Configuration

The embedding integration is optional and degrades gracefully when unset. Weaver calls no language model: the agent that uses it does the interpreting.

| Variable | Purpose |
|---|---|
| `WEAVER_EMBEDDING_PROVIDER` | `lmstudio` / `ollama` / `openai` - powers semantic search in `query` |
| `WEAVER_EMBEDDING_URL`, `WEAVER_EMBEDDING_MODEL` | provider endpoint and model |
| `OPENAI_API_KEY` | required for the `openai` embedding provider |
| `WEAVER_GITHUB_TOKEN` | optional - enriches `sync_prs_from_git` with PR bodies and reviews (falls back to `GITHUB_TOKEN`) |
| `WEAVER_GITHUB_API_BASE` | GitHub Enterprise API base (default `https://api.github.com`) |
| `WEAVER_DB`, `WEAVER_BIND`, `WEAVER_INDEX_REPO` | daemon startup without flags |
| `WEAVER_SURFACE` | tools a stdio server offers: `agent` (default) or `full` |

With no embedding provider, `query` falls back to keyword + graph retrieval. Recording an
observation needs no provider of any kind. Old `llm_*` keys in a config file are accepted and ignored.

## Connecting an MCP client

```jsonc
// VS Code (Copilot) - Streamable HTTP server entry
{ "servers": { "weaver": { "type": "http", "url": "http://127.0.0.1:8444/mcp" } } }

// Claude Desktop
{ "mcpServers": { "weaver": { "url": "http://127.0.0.1:8444/mcp" } } }
```

`/mcp` offers the seven-tool agent surface. The manager client and scripts use
`http://127.0.0.1:8444/admin/mcp` (every tool). Stdio remains available for clients that cannot
attach to Streamable HTTP; it is not the preferred long-running workflow.

## Scope & non-goals

**weaver does:**

- parse ADRs, source symbols (Rust, TS/JS, Python, Go, Java, C/C++, C#, Ruby, plus config and
  doc formats), git commits, and decision episodes into one bitemporal store
- resolve which decisions and constraints govern a file, symbol, module, or service
- verify cited evidence against the working tree and grade each claim's freshness
- fuse keyword, semantic, and graph retrieval; expose the full retrieval provenance
- generate ADR drafts and patches - **returned, never written to your repo**

**weaver does not:**

- act as a chatbot or an autonomous architect - it returns structured evidence, not opinions
- treat vector similarity as truth
- silently promote discussion to an accepted decision, or invent links without a confidence score
- collapse ADR status into a flat field without a supersession relation
- modify your repository

**Rough edges / WIP:**

- Storage is SQLite only, single-writer. The layer is abstracted for Postgres later.
- Call-graph and route extraction are heuristic tree-sitter AST pattern matching, not a full
  name resolver - which is why those edges carry confidence. Routes: Express (JS/TS), FastAPI
  and Flask (Python), Actix-web, Axum, and Rocket (Rust), Spring MVC (Java), net/http, Gin, and
  chi (Go), ASP.NET Core (C#), Rails and Sinatra (Ruby), and Laravel (PHP). Framework
  detection is syntactic, so it has known limits: Rocket and Sinatra are told apart from
  Actix-web and plain Ruby by a mention in the file; ASP.NET `MapGroup(..)` prefixes, Axum
  `.nest(..)`, Laravel dotted nested resources (`admin.photos`), and Rails `concern` / `mount`
  / `devise_for` are not composed.
- Pull requests are reconstructed from merge and squash commit messages, so a squash subject
  ending in `(#N)` is taken as a PR even though it could be an issue reference. With a GitHub
  token set, weaver checks: a number GitHub confirms is an issue is not ingested, and one it
  cannot confirm (a 404 also covers repos the token cannot see) is kept, flagged unverified
  (`enrichment: git`). Enrichment also fills in real titles and bodies.
- `find_decisions_for_code` module/service resolution leans on entity-name matching (exact, then
  a normalized-name retry that ignores case, separators and `service`/`module` words) and a
  path-segment fallback; it flags matches that came from a fallback and suggests near-miss names
  when nothing resolves. It does not use embeddings, so unrelated wordings of the same concept
  do not match.

## Prior work

weaver builds on published work. The papers below are credited for what they shaped, not for
anything they did not.

- **EA-Graph** - Hsu, Chi, Everett. [*EA-Graph: Artifact-Anchored Verification Memory for
  Coding Agents under Upstream Drift*](https://arxiv.org/abs/2608.04278) (arXiv 2608.04278).
  weaver adopts content-hashed anchors, evidence grade kept separate from freshness, the
  three-state disposition, and refusal with a rebuild obligation. See
  [what we adopt](docs/DESIGN-claims-and-freshness.md#what-we-adopt-from-prior-art).
- **CodeNib** - Yu, Yu, Yuan, Zhao, Chen, Dokania, Jagtap, Chang, Ma, Jayswal, Ni, Zhang, Chen,
  Deng, Zhao. [*CodeNib: A Multi-View Data System for Serving Repository Context to Coding
  Agents*](https://arxiv.org/abs/2607.25431) (arXiv 2607.25431). weaver adopts per-view
  manifests, lag measured in commits, edit classification, content-addressed reuse, and an
  offline output-equality oracle ([ADR 0009](docs/adr/0009-offline-integrity-oracle.md)).
- **Codebase-Memory** - Vogel, Meyer-Eschenbach, Kohler, Grünewald, Balzer.
  [*Codebase-Memory: Tree-Sitter-Based Knowledge Graphs for LLM Code Exploration via
  MCP*](https://arxiv.org/abs/2603.27277) (arXiv 2603.27277). Informed by, not adapted from:
  it builds a Tree-sitter call graph, while weaver ingests decisions and git history.

## Project status

Phases 1-4 are implemented: ADR / symbol / commit / episode ingestion, three-retriever
`query`, the temporal graph, and claims with content-hashed evidence anchors and per-view
freshness manifests. Changelog: [docs/STATUS.md](docs/STATUS.md). Internals (schema, temporal
and graph models, layout): [docs/INTERNALS.md](docs/INTERNALS.md). Design of the claims layer:
[docs/DESIGN-claims-and-freshness.md](docs/DESIGN-claims-and-freshness.md).

## License

Dual-licensed under **MIT OR Apache-2.0** (SPDX: `MIT OR Apache-2.0`). You may use this
software under the terms of either license. See [`LICENSE-MIT`](LICENSE-MIT) and
[`LICENSE-APACHE`](LICENSE-APACHE).
