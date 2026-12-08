# weaver tools

Full request/response contracts for every MCP tool weaver exposes. All tools return strict JSON — no prose-only answers. See the [README](../README.md) for the overview and quickstart.

## Surfaces

An agent working on a project does not need thirty-seven tools, so a server offers one of two sets.

| Surface | Where | Tools |
| --- | --- | --- |
| `agent` (default) | stdio `--surface agent`; daemon `/mcp` | `query`, `find_decisions_for_code`, `focused_file_brief`, `inspect_change_against_decisions`, `record_observation`, `retract`, `sync_incremental` |
| `full` | stdio `--surface full`; daemon `/admin/mcp` | every tool below: the agent surface plus the groups here |

The agent surface covers asking (`query`, `find_decisions_for_code`), orienting on code (`focused_file_brief`), checking a change (`inspect_change_against_decisions`), remembering and correcting (`record_observation`, `retract`) and keeping the index current (`sync_incremental`). No call has to precede another; `sync_incremental` is advice for after edits, and every response's `warnings` say what is missing or out of date.

### Changes that break existing clients

Weaver is a prototype and these changes were made deliberately, without compatibility shims:

- The daemon's `/mcp` endpoint is now the seven-tool agent surface. A client that used `/mcp` for the other tools must point at `/admin/mcp` (the manager client and `scripts/` already do). Stdio defaults to the agent surface; pass `--surface full` or `WEAVER_SURFACE=full`.
- `record_decision_episode` is now `record_observation`. A call by the old name fails as an unknown tool. `source` and `occurred_at` became optional; `dedup_threshold` is gone and is ignored if sent.
- Nothing is extracted from recorded text and Weaver calls no model: `--llm-*`, `WEAVER_LLM_*` and `llm_*` config keys do nothing (config files that still contain the keys are accepted).
- `inspect_change_against_decisions` no longer returns `build.run`, its default `limit` is 20 (was 50), and it pages with `offset`/`next_offset`.
- `retract` closes the decision and records its note in one transaction.

The rest belong to people, scripts, the manager client and specialised work, and are reached on the full surface:

| Group | Tools |
| --- | --- |
| Data acquisition | `sync_adrs_from_git`, `ingest_symbols` (background; `job_status`, `cancel_job`), `sync_commits_from_git`, `sync_prs_from_git`, `sync_build_graph`, `sync_bazel_capture`, `embed_all` |
| Specialised investigation | `trace_call_path`, `trace_symbol_history`, `impact_of`, `adr_lineage`, `diff_architecture`, `get_architecture`, `find_stale_decisions`, `check_consistency`, `decision_coverage`, `propose_links`, `verify_claims` |
| ADR authoring | `generate_adr_draft`, `validate_adr`, `generate_adr_patch` |
| Administration and diagnostics | `list_repos`, `index_status`, `delete_repo`, `get_graph_schema`, `get_graph_snapshot`, `verify_index_integrity`, `reload_daemon` |

The functions behind every tool remain library primitives; moving a tool off the agent surface removes no capability. Measured discovery size (`tools/list` plus instructions): full 33.6 KB and 37 tools at 006ed24; agent surface 11.1 KB and 7 tools (docs/REFACTOR.md D53).

## Exposed Tools

All tools return strict JSON. No loose prose-only answers.

> **Repositories.** Ingest tools (`sync_*`, `ingest_symbols`, `record_observation`) register the repository at `repo_path`. Read tools require a registered repository and return an `invalid_params` error for a path that was never ingested; `generate_adr_draft` and `validate_adr` also work before the first ingest. Every tool returns JSON; invalid arguments are `invalid_params` errors.

### Common Response Shape

Most tools return a superset of this shape (extra tool-specific keys are added per tool):

```json
{
  "answer": "string",
  "entities": [],
  "decisions": [],
  "constraints": [],
  "evidence": [],
  "warnings": [],
  "conflicts": [],
  "temporal_context": {
    "valid_at": "string | null",
    "ingested_at": "string | null"
  }
}
```

Retrieval tools (`query`, `find_decisions_for_code`, `inspect_change_against_decisions`) accept a `verify` mode (`fresh` (default) / `skip` / `strict`) and, unless `skip`, add a per-view `freshness` manifest:

```json
{
  "freshness": {
    "repo_commit": "string",
    "by_disposition": { "unaffected": 0, "affected": 0, "unprovable": 0 },
    "stale_claims": [],
    "incomplete_claims": [],
    "lanes": [],
    "warnings": []
  },
  "refused": null
}
```

Every claim is graded on two independent axes: `evidence_grade` (`unknown` / `partial` / `proven`, set once at ingest — model output never enters at `proven`) and `freshness` (`fresh` / `stale`, recomputed against the working tree). A claim's `disposition` is `unaffected` (all anchors fresh), `affected` (all stale anchors relocated), or `unprovable` (a stale anchor could not be relocated, or the claim has no anchors — terminal, not "low confidence"). Under `verify: strict`, a stale in-scope claim populates `refused` with a rebuild obligation instead of returning a normal answer.

A `valid_at` parameter on any tool is belief time: what Weaver held then. Only `find_decisions_for_code` also asks by effective time (`effective_at`).

---

### `sync_adrs_from_git`

Scans ADR markdown files from a repository, parses structured fields, inserts/updates records, creates decision-code links, and detects supersession links.

```json
{
  "repo_path": "string",
  "adr_glob": "string | null"
}
```

Parsed from each ADR: id, title, status, date, context, decision, consequences, supersedes, superseded_by, related files/modules/services, constraints. Missing fields are preserved as uncertain — not invented.

---

### `ingest_symbols`

Walks a repository's source files using tree-sitter, extracts symbols (functions, structs, enums, traits, impls, modules, consts, types), and persists start/end line spans plus enriched metadata to the symbol index. Enriched fields per symbol: `signature`, `return_type`, `visibility`, `is_async`, `complexity` (cyclomatic), and `decorators`. Also emits `symbol_edges` (CALLS, IMPORTS, contains), detects communities, and extracts HTTP routes. Required before symbol-level decision lookup works.

Runs in the background: returns a `job_id` immediately and streams progress as MCP log notifications. Content-hash incremental skipping means unchanged files are not re-parsed; pass `force: true` to re-index everything.

```json
{
  "repo_path": "string",
  "pattern": "string | null",
  "force": "boolean | null"
}
```

---

### `job_status`

State of a background job started by `ingest_symbols`. Job-starting tools return `{ job_id, kind, status: "running" }`; this returns `{ job_id, kind, status, cancel_requested, progress?, result?, error? }` with `status` one of `running` | `done` | `failed` | `cancelled`. `progress` is the latest progress message while running; `result` is the tool's full result once `done` (or `cancelled`, for an ingest stopped early); `error` explains a `failed` job. An unknown `job_id` is an `invalid_params` error. Jobs live in the server process.

```json
{ "job_id": "string" }
```

---

### `cancel_job`

Requests cancellation of a running job and returns its state with `cancel_requested: true`. `ingest_symbols` stops after the current file; `job_status` then reports `cancelled`.

```json
{ "job_id": "string" }
```

---

### `inspect_change_against_decisions`

Lists the constraints of current decisions that may bear on a change, and why. The change itself is not analysed: nothing listed is an established violation. Accepts an optional `verify` mode, **defaulting to `strict`**: when a listed decision's evidence has drifted, the response carries a `refused` rebuild obligation naming the stale anchors and the sync commands to run.

```json
{
  "repo_path": "string",
  "files": ["string"],
  "change_summary": "string | null",
  "symbols": ["string"],
  "valid_at": "string | null",
  "verify": "strict (default) | fresh | skip",
  "limit": "integer (default 20)",
  "offset": "integer (default 0)",
  "include_full_text": "boolean (default false)"
}
```

After `sync_build_graph`, the result carries `build`: `packages` (at most 20; `total_packages` is complete) the change reaches, the owners of changed files first and then every package that depends on one, each with `changed_files` (`{path, basis}`: `directory`, `observed-input`, or both) or `through` (which reached package it declares a dependency on), `references` (changed-file symbols its code was seen to use; absent for a dependent only allowed to), `observed_at` (when the compiler last built it, if it was observed to read a changed file), its integration `tests` by name, and `changed_targets` (targets whose entry file changed); `unattributed`, the changed files no package claims by directory (only Rust sources, manifests and `Cargo.lock`) and no compiler was seen to read; `relationships.qualified`, how many symbol relationships of the changed files the recorded topology gives no dependency path (marked, still walked). These are packages and tests that might be affected, not tests that are: nothing was run, and no command is suggested (choosing and running verification is the caller's); unit tests inside a library target belong to their package and are not listed.

Each of `constraints_to_check`:

```json
{
  "decision_id": "string",
  "adr_id": "string",
  "status": "accepted | proposed | episode | ...",
  "constraint": "string",
  "basis": "names_changed_file | names_caller | shared_words",
  "files": ["string"],
  "matched_terms": ["string"],
  "matched_summary": false
}
```

`constraints_to_check` is ordered by `basis` (strongest first), accepted decisions first within it, and listed in a window of `limit` (default 20) starting at `offset`; `total_constraints` is the full count, `truncated` says whether constraints remain after the window, and `next_offset` is where to continue (absent when none remain). Raise `limit` to take more in one call. The order is total and deterministic for a given index state (basis, then accepted before others, then more matched terms, then ADR id, constraint text and decision id), so pages do not overlap or skip. `offset` is a position in that order, not a cursor: if the index, the decisions or the change set differ between calls (a sync, a retraction, other `files`), later pages are computed against the new state and may shift; repeat with `offset` 0 or a larger `limit` when that matters. `shared_words` means only that: read the constraint before concluding anything. `relevant_decisions` holds the decisions behind the listed constraints plus those naming a file in scope (changed files and their callers), with text cut to 280 characters unless `include_full_text` is set.

---

### `record_observation`

Records what was learned, observed, decided or measured, as plain text. Only `repo_path` and `content` are required. The text is stored as written with its `source` (default `agent`), `occurred_at` (default now) and optional `source_uri`, and is found by `query` as passages (see `query`). Nothing is extracted or interpreted, no model, embedding provider or configuration is needed, and the answer is `Stored episode <id>`. The consuming agent does the interpreting. `source_uri` is provenance (where it came from); it does not make the observation a copy of anything and nothing checks it.

`decisions` is optional and only for statements that should be linked to code and verified: each is stored as a decision with a direct `episode_id` link, never as a synthetic `adr_documents` row, with its constraints, `affected_files` (inferred `mentions` code links) and `entities` (resolved to a symbol's span when exactly one symbol bears the name, so freshness can follow the code). Discussion is never silently promoted to an accepted decision.

An episode owns every decision it states. A decision that restates a current one (normalized-exact text, or cosine similarity at or above 0.9 when embeddings are available; superseded, deprecated and rejected ones are not candidates) is still recorded, with a `supports` Episode→Decision edge carrying the similarity; a document's decision is preferred as the target. So retracting an episode, or editing a document, affects exactly what that source said. Repetitions inside one episode are folded together. Recording the same observation again (same `source`, `source_uri`, `content`, and `occurred_at` when it was given; nothing new in `decisions`) writes nothing and returns the earlier episode's decisions.

```json
{
  "repo_path": "string",
  "content": "string",
  "source": "string (default \"agent\")",
  "occurred_at": "string (default now)",
  "source_uri": "string | null",
  "decisions": [
    {
      "title": "string | null",
      "text": "string",
      "constraints": ["string"],
      "affected_files": ["string"],
      "entities": ["string"]
    }
  ]
}
```

Episodes recorded by earlier versions through `record_decision_episode` keep their content, provenance and any decisions; extraction by a model is gone, and the free-text fact edges it wrote remain in old databases (retraction and `delete_repo` still scope them).

---

### `query`

Decisions whose ADR a document states is superseded come back with `status: "superseded"` and `superseded_by`, here and in every tool that returns decisions.

Searches decisions with three retrievers. Keyword and semantic ranks are merged with Reciprocal Rank Fusion (RRF); decisions only graph expansion reached (at most three) follow the matches and are named in a warning. At most 15 constraints are returned, those mentioning the query's words first.

1. **Keyword** — BM25 over each decision's title, text and constraints. Question words are ignored, word endings match loosely, and results far below the best are dropped. A rank is relevance only, not authority or truth.
2. **Semantic** — cosine similarity over stored embeddings (requires `WEAVER_EMBEDDING_PROVIDER`). Skipped gracefully when no provider is configured.
3. **Graph** — BFS expansion over `temporal_edges` from the top seed decisions up to `graph_depth` hops, including commit-bridged neighbors (decisions evidenced by a shared commit).

```json
{
  "repo_path": "string",
  "query": "string",
  "valid_at": "string | null",
  "top_k": "integer | null",
  "min_confidence": "number | null",
  "graph_depth": "integer (default 1, at most 2)",
  "include_full_text": "boolean (default false)",
  "verify": "fresh (default) | skip | strict",
  "explain": "boolean (default false)"
}
```

**Passages.** `query` also searches the content of recorded episodes, whether or not decisions were extracted from it, and returns up to `min(top_k, 5)` `passages` (declared first in the response, so a client that cuts a long response keeps them): `{episode_id, source, source_uri, occurred_at, ingested_at, heading, start_line, end_line, text, score, retractions}`. A passage is a run of whole lines of the episode content under its nearest Markdown heading (at most 1,200 characters), quoted as recorded and ranked by the same BM25 as decisions; `start_line`..`end_line` locate it in the content. A passage is what was said, not a decision or a constraint, and nothing retrieved this way becomes one. An episode that was retracted is not searched at the current time (it is, for a `valid_at` before the retraction). `retractions` lists decisions of the passage's episode that were closed, each with `correction_episode_id` when `retract` recorded a replacement note; the replacement note names the retracted decision and is itself a passage. Passages are not verified against anything: they carry no freshness.

With `explain: true` the response carries `retrieval`: `{ terms, graph_seeds, candidates, candidates_total }`. Each candidate has `decision_id`, `adr_id`, `title`, the fused `score`, `keyword_rank` / `semantic_rank` / `graph_rank` (1-based, `null` when that retriever did not surface it) and `matched_terms`. Candidates are in returned order, so the first `top_k` are the returned decisions. The freshness manifest here snips claim texts and lists three of the claims with uncovered citations; `verify_claims` returns all.

---

### `find_decisions_for_code`

Answers what architectural decisions and constraints govern a file, symbol, module, service, or Cargo package. Provide exactly one target key.

```json
{
  "repo_path": "string",
  "target": {
    "file": "string | null",
    "symbol": "string | null",
    "module": "string | null",
    "service": "string | null",
    "package": "string | null",
    "with_dependencies": "boolean (default false; with package)"
  },
  "known_at": "string | null",
  "effective_at": "string | null"
}
```

Decision and constraint text is cut to 280 characters unless `include_full_text` is true.

`known_at` asks what Weaver held at that instant (belief time; default now). `effective_at` keeps decisions in effect by then: from the ADR's stated date, else the episode's `occurred_at`, else when Weaver first held the decision. They combine, and take ISO 8601 with any offset. `valid_at` and `temporal_mode` are refused. `temporal_context.valid_at` echoes `known_at`.

* **file** — path is normalized lexically (no filesystem touch) and validated against the repo root, then resolved through `decision_code_links`. Route info is appended when the file has `routes` entries.
* **symbol** — resolves every file that defines the symbol, then unions their decisions.
* **module / service** — resolved through `entity_nodes` name matching plus open `mentions` edges; modules also fall back to path-segment matching, and the response notes when a match was fallback-only.

An unresolved target yields a warning, never fabricated results. Accepts a `verify` mode (see the freshness manifest in the README).

---

### `generate_adr_draft`

Produces an ADR Markdown draft with the next sequential ID auto-assigned from the repository's existing ADRs. Finds related existing decisions from the title via keyword search. Does not write files.

```json
{
  "repo_path": "string",
  "title": "string",
  "context": "string | null",
  "proposed_decision": "string | null",
  "affected_files": ["string"]
}
```

Returns `{ "id": "ADR-NNNN", "markdown": "string", "warnings": [] }`.

---

### `generate_adr_patch`

Produces a git-ready unified diff for a new or updated ADR. It does not write files or apply the patch.

```json
{
  "repo_path": "string",
  "adr_path": "string",
  "draft": "string"
}
```

---

### `get_graph_schema`

Returns every table and view of the live SQLite schema with its role, columns and (optionally) row count, plus `node_tables` and `edge_tables`. `graph_edges` is the view that traversals read.

```json
{
  "include_counts": true
}
```

---

### `get_architecture`

Returns a high-level summary of currently ingested architectural memory for a repository: counts, active decisions, detected symbol communities, the build workspace's packages, warnings, and temporal context.

```json
{
  "repo_path": "string",
  "valid_at": "string | null",
  "limit": "integer (default 50)"
}
```

`active_decisions` is cut at `limit` (default 50) and `total_decisions` is the full count. Communities (at most 30) are returned with label, size and central symbols. If `ingest_symbols` has not been run, or if no community detection pass has completed, the communities list will be empty. After `sync_build_graph`, `packages` (at most 50; `total_packages` is complete) lists each package's directory, the packages it depends on directly, and its number of integration-test targets, as recorded at `valid_at`. Packages are declared by the build; communities are inferred from calls.

---

### `impact_of`

Graph traversal tool. Given an ADR ID, walks the `graph_edges` view (by default `applies_to`, `depends_on`, `conflicts_with`, `defines`, `imposes`) up to `max_depth` hops and returns affected files, symbols, and decisions with depth and confidence at each hop. Cycle detection is included.

```json
{
  "repo_path": "string",
  "adr_id": "string",
  "max_depth": 3,
  "edge_types": ["applies_to", "depends_on", "conflicts_with"],
  "valid_at": "string | null"
}
```

`edge_types` defaults to all three types. `valid_at` filters edges to those active at the given ISO 8601 timestamp.

---

### `sync_build_graph`

Records the repository's Cargo workspace as `cargo metadata --no-deps --offline` reports it: packages (name, directory, manifest and the sha256 of the manifest as read), the dependencies of one package on another member **given by `path`**, and each package's targets (lib, bin, test, example, bench). It also reads the dep-info that past builds left under `target/` and records which repository files each compilation unit read (observed inputs, per target and configuration). Nothing is fetched, built or run beyond `cargo metadata`, which executes in the repository and reads its Cargo configuration and toolchain file: call it for repositories you would build. Rows are written as every lane's are: a changed row is closed and a new one inserted; an unchanged workspace writes nothing. Outcomes are not recorded.

```json
{ "repo_path": "string" }
```

Returns `{ system, packages, dependencies, targets, observed_units, retained_units, rows_opened, rows_closed, warnings }`. Re-run it after a manifest changes or a build finishes; `inspect_change_against_decisions` warns when a file the topology was read from differs on disk from the recorded content hash. A compilation unit is Cargo's own (configuration + dep-info file stem); a unit whose dep-info is gone is kept (`retained_units`), and what it read is what it read then, whether the files have changed or gone since. A symbol relationship from one package to another it has no recorded dependency path to is **marked** (`qualification: no-declared-dependency` in `trace_call_path`) and still walked: the build never removes a relationship. For a `valid_at` before the topology was recorded nothing is marked and the result warns, since the earlier topology is not known.

---

### `sync_bazel_capture`

Experimental. Records the output of Bazel's own query tools, captured by the caller; Weaver never runs Bazel. `query_output` is `bazel query '<scope>' --output=streamed_jsonproto` (declared targets, `srcs`/`hdrs`/`textual_hdrs`/`data` membership and `deps`/`implementation_deps`; blind to configuration, so a `select()` shows every branch). `cquery_output` is optional `bazel cquery '<targets>' --output=jsonproto` (the same under a configuration, with its checksum, mnemonic and platform). Labels are kept as Bazel states them. A label the capture describes as a rule is `to_kind: target`; `@repo//…` is `external`; any other is `unknown` (a source file, a generated file, or a target outside the capture's scope) and is never guessed. A capture speaks only for the targets it describes: a narrower later capture closes nothing else, and a re-described target is closed and reinserted. Returns `{ targets, relations, configured_relations, configurations, rows_opened, rows_closed, warnings }`. `inspect_change_against_decisions` then adds `bazel`: the targets that name a changed file as a member (with `basis` `declared-target` and/or `configured-target`, and the configurations), the targets that depend on them within the capture, the `_test` rules among them, and `unattributed` files. Not an authority on what builds or passes; not covered by `verify_index_integrity` (reported `not_audited`).

```json
{ "repo_path": "string", "query_output": "string", "cquery_output": "string | null" }
```

---

### `sync_commits_from_git`

Ingests git commit history into the `commits` table and creates `decision_git_links`. Uses the `git2` crate to walk commits on a given branch.

Two confidence tiers for linking commits to decisions:
- `0.95` — explicit ADR ID found in the commit message
- `0.6` — keyword overlap between commit message and decision text

```json
{
  "repo_path": "string",
  "branch": "string | null",
  "since": "string | null",
  "limit": "integer | null"
}
```

`since` is an ISO 8601 timestamp. Returns `{ commits_ingested, commits_unchanged, links_created, warnings }`. Idempotent: re-running with the same commits increments `commits_unchanged`.

---

### `sync_prs_from_git`

Derives pull requests from the merge and squash commits git already carries, stores them in `pull_requests`, and links them to decisions via `decision_git_links` with `ref_type = 'pr'`. Recognises GitHub, Bitbucket, and GitLab merge subjects plus the squash form `title (#123)`.

Linking is the same rule as for commits:
- `0.95` — explicit ADR ID in the text: the author says the change concerns the decision
- `0.6` — the text shares title words with a decision; a lead to follow, never evidence

A link is a relationship, not evidence that the decision or its constraints hold: it adds no claim anchor and changes no freshness result.

```json
{
  "repo_path": "string",
  "branch": "string | null",
  "since": "string | null",
  "limit": "integer | null",
  "enrich": "boolean | null",
  "mine_decisions": "boolean | null"
}
```

Returns `{ prs_ingested, prs_unchanged, prs_enriched, prs_not_a_pr, links_created, episodes_recorded, enrichment_mode, warnings }`. Idempotent on `(repo_id, pr_ref)`.

**Enrichment (optional).** When `enrich` is not `false`, the `origin` remote is GitHub, and `WEAVER_GITHUB_TOKEN` (or `GITHUB_TOKEN`) is set, each git-derived stub is upgraded in place with the PR body, author, state, URL, and review bodies, and `enrichment_mode` is `github`. Otherwise the run continues in `git_only` mode and explains why in `warnings` — no token, network, or GitHub remote is ever required. Set `WEAVER_GITHUB_API_BASE` for GitHub Enterprise.

**Verifying `(#N)` refs.** A squash subject ending in `(#N)` could be an issue reference. With enrichment active, weaver checks: if GitHub confirms `N` is an issue (not a PR), a new ref is skipped and counted in `prs_not_a_pr`; one already ingested is reported in `warnings` and left in place. If GitHub cannot confirm either way (a 404 also covers repos the token cannot see) the PR is kept as `enrichment: git`, i.e. unverified. Merge-commit PRs are never dropped.

**Recording PR text (optional).** With `mine_decisions` (default true), PR text is recorded as an observation (an episode) so `query` finds it, once, when a PR is first seen or first enriched. Nothing is extracted from it and a PR is never promoted to a decision.

Run after `sync_commits_from_git` so PRs can be associated with their merge commit; otherwise the PR is still ingested and a warning names the missing commit.

---

### `embed_all`

Backfills vector embeddings for all decisions and commits that do not yet have one. Run this after enabling an embedding provider on a repository that was already partially ingested.

```json
{
  "repo_path": "string",
  "chunk_size": "integer | null"
}
```

Embeds decisions and commits, the two entity types semantic retrieval reads, with up to 8 concurrent requests. Returns `{ decisions_embedded, commits_embedded, warnings, warnings_total }`. Requires `WEAVER_EMBEDDING_PROVIDER` to be configured; returns an explanatory warning and does nothing if no provider is set.

---

### `check_consistency`

Cross-ADR consistency check and conflict explanation. Reports explained conflict candidates — explicit `conflicts_with` edges, contradictory constraints (opposite obligation polarity over shared terms, boosted when the decisions govern overlapping files), and supersession inconsistencies (superseded-but-active ADRs, supersession cycles) — each with its own confidence. Read-only; nothing is auto-resolved.

```json
{
  "repo_path": "string",
  "valid_at": "string | null",
  "min_confidence": 0.0
}
```

---

### `verify_claims`

Verifies the evidence anchors behind an ADR, decision, file, or symbol against the current working tree. Returns, per claim, its `evidence_grade`, each anchor's `freshness` and `edit_class` (`unchanged` / `shifted` / `affected` / `deleted`), any relocated locator, the three-state `disposition`, and the read-set identities its anchors do not cover. Debugging counterpart to the inline `freshness` manifest on retrieval responses.

```json
{
  "repo_path": "string",
  "adr_id": "string | null",
  "decision_id": "string | null",
  "file": "string | null",
  "symbol": "string | null",
  "verify": "fresh (default) | skip | null"
}
```

---

### `verify_index_integrity`

Offline integrity oracle. Rebuilds the ADR and symbol index lanes from scratch in a throwaway store and diffs their declared-fact projections against the live index, reporting `clean` / `divergent` / `not_audited` per lane plus the diverging projection keys (ADR: claims, status, supersession, code links, temporal edges; symbol: symbols, call-graph edges, file imports, routes). The `symbol` lane is `not_audited` when the live index has never been symbol-indexed; the `commit` lane has no incremental path and is always `not_audited`. For CI or manual auditing — never on the query path.

```json
{
  "repo_path": "string",
  "adr_glob": "string | null",
  "symbol_glob": "string | null"
}
```

`symbol_glob` should match the `pattern` the live symbol index was built with (default: all supported files); a live index built with a narrower pattern reads as divergent.

---

### `adr_lineage`

Traverses the ADR supersession graph, derived from what current ADRs state (`Supersedes ADR-N` in the newer one or `Superseded by ADR-N` in the older one). Given an ADR ID, returns the full ancestor chain (what it superseded) and the descendant chain (what superseded it). Cycle detection is included.

```json
{
  "repo_path": "string",
  "adr_id": "string",
  "max_hops": "integer | null"
}
```

Returns:

```json
{
  "root": "string",
  "superseded": ["string"],
  "superseded_by": ["string"],
  "warnings": ["string"]
}
```

### `propose_links`

Suggest candidate links between a target ADR or decision and related commits, symbols, decisions, and routes. All candidates are non-authoritative with explicit confidence scores — none are promoted automatically.

```json
{
  "repo_path": "string",
  "target": "ADR-0042",
  "limit": 5
}
```

`target` accepts an ADR ID (e.g. `"ADR-0042"`) or a decision UUID. `limit` caps candidates per entity type (default 5). Candidate sources:

* **Decisions** — keyword overlap + embedding cosine similarity (if embeddings exist)
* **Commits** — commit message keyword overlap + embedding cosine similarity
* **Symbols** — symbols in files explicitly mentioned in the ADR
* **Routes** — routes in explicitly mentioned files, boosted when the route path appears in the ADR text

Returns:

```json
{
  "target_id": "uuid",
  "target_adr_id": "ADR-0042",
  "target_title": "string",
  "candidates": [
    {
      "entity_type": "commit",
      "entity_id": "uuid",
      "title": "commit message summary (sha8)",
      "confidence": 0.74,
      "reason": "commit message keyword overlap + embedding similarity"
    }
  ],
  "warnings": []
}
```

Requires embeddings for semantic matching — run `embed_all` first for best results; falls back to keyword matching when embeddings are absent.

### `find_stale_decisions`

Detect accepted architectural decisions that may no longer align with implementation reality. Runs five heuristic signals and returns decisions sorted by confidence descending.

```json
{
  "repo_path": "string",
  "since": "ISO-8601 | null",
  "min_confidence": 0.4
}
```

`since` defaults to 180 days ago. A signal's `confidence` is a fixed weight of the rule that raised it, useful for ordering, not a probability. `min_confidence` filters on it (default 0).

Five staleness signals:

| Signal | Confidence | Trigger |
|---|---|---|
| `deleted_file` | 0.85 | A file linked to the decision existed but is no longer in the live file index |
| `missing_symbols` | 0.70 | A linked file exists but has no live symbols after re-ingest |
| `no_recent_activity` | 0.45 | The decision has commit links but none since `since` |
| `aged_adr` | 0.35 | Accepted ADR older than `since`, not superseded |
| `drifted_evidence` | 0.60 / 0.80 | Evidence of the decision's claim no longer matches the working tree (verified now): relocated / not found |

Returns:

```json
{
  "checked_at": "ISO-8601",
  "since": "ISO-8601",
  "stale_decisions": [
    {
      "decision_id": "uuid",
      "adr_id": "ADR-0042",
      "title": "string",
      "valid_from": "ISO-8601",
      "confidence": 0.85,
      "signals": [
        { "kind": "deleted_file", "detail": "src/old/path.rs", "confidence": 0.85 }
      ]
    }
  ],
  "warnings": []
}
```

---

### `trace_symbol_history`

Reconstruct the full architectural timeline for a named symbol: when it first appeared, which decisions and constraints governed it at each point, and which commits and episodes touched those decisions.

```json
{
  "repo_path": "string",
  "symbol": "string",
  "valid_from": "ISO-8601 | null",
  "valid_to": "ISO-8601 | null"
}
```

`valid_from` / `valid_to` bound the query window (default: all time). `symbol` is an exact symbol name. `current_file` is a working-tree file that contains it now; symbol events come from commit history (`sync_commits_from_git`) and are timed by commit time.

Returns a timeline of events sorted oldest→newest. Each carries `clock`: `source` (symbol, commit and episode events, dated by when the source says it happened) or `recorded` (decision and constraint events, dated by when Weaver came to hold or stopped holding the row). Sorting interleaves the two; a decision recorded today about last year's code appears today.

| `event_type` | Meaning |
|---|---|
| `symbol_added` / `symbol_removed` | A commit added or removed the symbol (at the commit's time) |
| `decision_activated` | A governing decision became active |
| `decision_superseded` | A governing decision was closed |
| `constraint_activated` | A constraint became active on a governing decision |
| `constraint_superseded` | A constraint was closed |
| `commit` | A commit linked to a governing decision |
| `episode` | An episode linked to a governing decision |

```json
{
  "symbol": "OrderService",
  "current_file": "src/orders/service.rs",
  "first_seen": "ISO-8601",
  "timeline": [
    {
      "occurred_at": "ISO-8601",
      "clock": "recorded",
      "event_type": "decision_activated",
      "entity_id": "uuid",
      "entity_type": "decision",
      "summary": "Use event sourcing for order lifecycle",
      "confidence": 0.95
    }
  ],
  "warnings": []
}
```

---

### `retract`

Soft-delete a decision, constraint or episode recorded in error or since corrected. Sets `valid_to = now` on the target entity (and cascades to its constraints). Idempotent: retracting an already-retracted entity adds a warning but does not error. The entity must belong to `repo_path`; otherwise the call is rejected as `invalid_params`.

```json
{
  "repo_path": "string",
  "entity_type": "decision | constraint | episode",
  "entity_id": "uuid",
  "reason": "string",
  "replacement": "string | null"
}
```

* `entity_type = "decision"` — closes the decision and all of its active constraints.
* `entity_type = "constraint"` — closes only the named constraint.
* `entity_type = "episode"` — closes the episode (its content is no longer offered by `query` at the current time) and all decisions and their constraints that were derived from it.
* `replacement` — if provided, a retraction-correction episode is stored as an audit note (nothing is extracted from it); the episode ID is returned as `replacement_episode_id`. The note names the retracted decision, so it is found by its subject. The retraction and its note are one transaction: if the note cannot be written, nothing is retracted and the call can be repeated unchanged.

Returns:

```json
{
  "retracted": true,
  "entity_type": "string",
  "entity_id": "uuid",
  "retracted_at": "string",
  "reason": "string",
  "decisions_closed": 1,
  "constraints_closed": 2,
  "replacement_episode_id": "uuid | null",
  "warnings": []
}
```

---

### `trace_call_path`

Traverses the call graph via `symbol_edges` to answer "who calls this?" (inbound) or "what does this call?" (outbound) up to a configurable depth. Replaces O(depth) grep-and-read loops with a single graph query.

```json
{
  "repo_path": "string",
  "symbol_name": "string",
  "file": "string | null",
  "direction": "outbound | inbound | both",
  "max_depth": 4,
  "min_confidence": 0.5,
  "valid_at": "string | null"
}
```

`symbol_name` is matched exactly. When several symbols carry it, the first by file and line is used and a warning lists the others; `file` picks one. `direction` defaults to `"outbound"`. `max_depth` defaults to 4. `min_confidence` prunes resolved edges below the threshold (default 0.5). A relationship whose name did not settle on one symbol is never walked, at any threshold; `unresolved` (omitted when empty) lists those touching the root and chain. An empty `chain` with a non-empty `unresolved` is not "no callers". Returns:

```json
{
  "root": { "name": "string", "kind": "string", "file": "string", "line": null },
  "chain": [
    { "name": "string", "kind": "string", "file": "string", "line": null, "via_edge": "calls", "depth": 1, "confidence": 0.95 }
  ],
  "unresolved": {
    "names": [
      { "to_name": "string", "edge_type": "calls", "reason": "ambiguous-caller | ambiguous-target | several-definitions | not-indexed",
        "candidates": ["file:line name"], "candidates_total": 2, "callers": ["file:line name"], "callers_total": 1 }
    ],
    "total": 1,
    "unindexed": ["names no stored symbol has"],
    "unindexed_total": 0
  },
  "truncated": false,
  "warnings": []
}
```

`truncated: true` when `max_depth` was reached and further nodes exist. Cycle detection prevents infinite loops on mutual recursion.

---

### `decision_coverage`

Which indexed files current decisions name, by directory. An unnamed file is not a defect and needs no ADR.

```json
{
  "repo_path": "string",
  "path_prefix": "string | null",
  "limit": "integer (default 30)"
}
```

Returns:

```json
{
  "files_total": 0,
  "files_named": 0,
  "directories": [{ "path": "string", "files": 0, "named": 0 }],
  "unnamed_files": ["string"],
  "truncated": false,
  "note": "string"
}
```

`directories` lists those with most unnamed files first; both lists are cut at `limit`, the counts are not.

---

### `index_status`

Returns indexing freshness and embedding coverage for a repository. Distinguishes between information that truly does not exist and information that has not yet been indexed.

```json
{
  "repo_path": "string"
}
```

Returns per-entity status for ADRs (total, last sync), files (total, last ingested), and constraints, episodes, pull requests and symbols (total, last ingested), and embeddable entities (decisions, commits): total count, embedded count, coverage ratio (0.0–1.0), and last ingestion timestamp. `lanes` gives per-lane freshness; `lag_commits` is `null` when the repo has no git HEAD, and `warnings` then reports any source-derived lane (`adr`, `symbol`, `route`, `community`) whose files changed after it was last indexed, by modification time.

---

### `validate_adr`

Validates an ADR file's structure and consistency against the repository's ingested knowledge graph.

```json
{
  "repo_path": "string",
  "adr_path": "string"
}
```

`adr_path` may be absolute or relative to `repo_path`. Returns:

```json
{
  "valid": false,
  "adr_id": "ADR-0042",
  "title": "string",
  "status": "proposed",
  "errors": ["string"],
  "warnings": ["string"]
}
```

Checks: missing required sections, duplicate ADR IDs, invalid supersession chains, referenced files/symbols not found in the index.

---

### `diff_architecture`

Temporal diff of architectural state between two timestamps or git refs. Shows which decisions, constraints, and ADRs were added or removed in a window.

```json
{
  "repo_path": "string",
  "from": "string",
  "to": "string | null"
}
```

`from` and `to` accept ISO-8601 timestamps or git refs (commit SHA, tag, branch name). `to` defaults to now. Returns:

```json
{
  "from_timestamp": "ISO-8601",
  "to_timestamp": "ISO-8601",
  "decisions_added": [{ "id": "uuid", "title": "string", "adr_id": "string", "timestamp": "ISO-8601" }],
  "decisions_removed": [],
  "constraints_added": [],
  "constraints_removed": [],
  "adrs_added": [],
  "adrs_removed": [],
  "summary": "string"
}
```

---

### `sync_incremental`

Brings the ADR and symbol lanes up to date with the working tree. Both lanes compare content with what is stored and write only differences, so the result equals a clean rebuild after edits, reverts or checkouts.

```json
{
  "repo_path": "string",
  "adr_glob": "string | null"
}
```

`adr_glob` defaults to `"docs/adr/*.md"`. Returns `adrs_synced`, `adrs_unchanged`, `adrs_closed`, `files_processed`, `files_unchanged` and `warnings`.

---

### `focused_file_brief`

Returns a compact brief for a single file or symbol in one call: exported symbols with line anchors, cross-file callers and callees grouped by file, governing architectural decisions, and recent commits. Cheaper than chaining `get_architecture` → `trace_call_path` → `find_decisions_for_code` separately.

```json
{
  "repo_path": "string",
  "file": "string | null",
  "symbol": "string | null",
  "valid_at": "string | null"
}
```

`valid_at` is belief time; decisions are also limited to those in effect by then.

Provide exactly one of `file` (repo-relative path) or `symbol` (name).

`callers` and `callees` hold only resolved references; `unresolved` (shape as in `trace_call_path`) holds the cross-file ones that did not settle.

The result also carries `recent_commits` and `changed_with`: up to five files committed together with this one at least twice.

---

### `list_repos`

Lists every repository stored in the architectural memory database, with per-repo entity counts.

```json
{}
```

---

### `delete_repo`

Permanently deletes a repository and all associated data — ADRs, decisions (both ADR- and episode-sourced) and their constraints and links, files, symbols and symbol edges, communities, routes, commits, pull requests, episodes, entity nodes, temporal edges, claims, evidence anchors and verifications, index lanes, and file imports. Runs in a single transaction. Irreversible. Indexes come back with a re-sync; recorded episodes do not, so a repository that has any is only deleted with `include_episodes: true`. Episodes `sync_prs_from_git` mined are not counted: a later sync produces them again.

```json
{ "repo_path": "string", "include_episodes": false }
```

---

### `get_graph_snapshot`

Returns a node/edge snapshot of the knowledge graph for interactive relationship visualization (used by the manager client). Not a reasoning tool. Pull requests appear as `pull_request` nodes when they are linked to a decision (`references_pr` edge) or to their merge commit (`includes` edge); run `sync_prs_from_git` first.

```json
{
  "repo_path": "string",
  "valid_at": "string | null",
  "focus_symbol": "string | null",
  "focus_depth": "integer (default 2, with focus_symbol)",
  "max_nodes_per_kind": "integer | null (whole snapshot; unlimited if omitted)",
  "max_edges": "integer | null (whole snapshot; unlimited if omitted)"
}
```

---

### `reload_daemon`

Hot-reloads the running daemon: drains in-flight MCP sessions, rebuilds the server, and re-binds without dropping the listening socket, so clients see no `ECONNREFUSED` gap. Only available when weaver is running in `--daemon` mode; a no-op otherwise.

```json
{}
```

---

## Example

### Query

```json
{
  "query": "Why is the order service event-driven?",
  "scope": {
    "service": "order-service"
  }
}
```

### Response

```json
{
  "answer": "The order service uses event sourcing to ensure auditability and replayability per ADR-0042.",
  "decisions": [
    {
      "id": "ADR-0042",
      "title": "Use event sourcing for order lifecycle",
      "status": "accepted",
      "valid_from": "2023-04-10T00:00:00Z",
      "valid_to": null
    }
  ],
  "constraints": [
    {
      "id": "c-0091",
      "text": "Order state must never be mutated in place"
    }
  ],
  "evidence": [
    {
      "type": "commit",
      "ref": "a3f1d9b",
      "summary": "Introduced event store for order domain"
    }
  ],
  "warnings": [],
  "conflicts": [],
  "temporal_context": {
    "valid_at": null,
    "ingested_at": "2026-05-03T00:00:00Z"
  }
}
```
