# Refactor checkpoint

Branch `refactor/architecture`, cut from `dev` @ 4b882ce; not pushed or merged. A prototype:
production readiness is the maintainer's judgement. Decisions and evidence are in
[REFACTOR.md](REFACTOR.md) (D numbers below).

**State:** 285 tests pass; clippy `-D warnings` passes; `--no-default-features` builds with three
dead-code warnings; the manager client type-checks and builds. 37 MCP tools (`dev` has 39);
Rust under `src` is about 2,300 lines smaller.

## Demonstrated guarantees

Each is held by a contract test unless marked otherwise.

| Guarantee | Test |
|---|---|
| History is closed and re-inserted, never overwritten; an unchanged re-sync writes nothing | `lifecycle_contracts`, `index_integrity` |
| Incremental ADR and symbol indexing equals a clean rebuild | `index_integrity` |
| Every episode owns what it states: retraction, ADR edits and re-ingestion affect only their own source (D38, D39) | `ownership_contracts` |
| Naming an ADR in a commit or PR relates the two and adds no evidence (D40) | `ownership_contracts` |
| Effective time and belief time are asked separately or together; retracted constraints are not current (D41) | `time_contracts` |
| A name that did not settle on one symbol is not walked at any confidence, and is reported with its candidates (D42) | `symbol_contracts` |
| A commit is ingested whole (D43); a symbol ingest that has not finished is announced by graph answers (D44) | `symbol_contracts` |
| The build system's declarations qualify symbol relationships and name what a change reaches: a call from a package to one it does not depend on is not walked (D46) | `build_contracts` |
| Over the HTTP daemon, with three readers and an episode writer running during 25 re-syncs, each decision lookup and query showed one whole ADR version (D44) | `daemon_contracts` |
| A `dev` database upgrades in place (D39, D40) | `upgrade_contracts`; also run by hand on two databases built by the `dev` binary, whose ADR and symbol lanes audited clean after the re-sync below (not a test) |

Agent instructions (server instructions, SKILL.md), TOOLS.md parameters and the manager's tool
names were compared with the live `tools/list`. The manager was not driven in a browser.

## Known limitations

- **Symbol resolution is heuristic.** Qualified calls lose their qualifier: `Vec::new()` resolves
  to a local type's `new` at 0.95 if there is exactly one, and is walked. D42 covers ambiguity,
  not this; D46 removes it only across Cargo packages the build keeps apart. `unique-name` matches are walked too.
- **Costs grow with repository size** (table in REFACTOR.md). On synthetic repositories a
  `sync_incremental` that finds nothing takes 0.15 s at 100 files, 1.1 s at 1,000 and 3.6 s at
  4,000; first symbol ingest takes 90 s at 4,000. Verification rows accumulate without pruning.
  `trace_call_path` with `direction: both` is unbounded (170 KB for one symbol here), as is the
  full graph snapshot (1.4 MB).
- **Time.** Effect has a start and no end; episodes have no effective date apart from
  `occurred_at`; only `find_decisions_for_code` asks effective time; observation time is stored
  and shown but not a lookup filter; an ADR date is read only from a `Date:` line under
  `## Status`.
- **Concurrency.** The one-state guarantee is per tool request. Symbol ingest is not one
  transaction. Daemon hot reload under load was not exercised.
- **Ownership.** A statement made by several sources appears once per source. Links whose origin
  could not be established stay `unattributed`, which tool results do not distinguish. A
  retraction does not survive rewording or a rebuilt database.
- **Retrieval ranking is provisional** (D45): no recorded question set; no paraphrase matching
  without embeddings.
- Not exercised: real LLM, embedding and GitHub providers; Linux (CI has not run on this branch).

## Breaking changes against `dev`

- **Tools removed:** `synthesize_adr_leads` and `synthesize_adr_leads_status` (D37),
  `dedup_decisions`, `explain_answer` (now `query` with `explain`), `find_orphaned_code` (now
  `decision_coverage`), `ingest_symbols_status` and `cancel_ingest` (now `job_status`,
  `cancel_job`).
- **Parameters:** `find_decisions_for_code` takes `known_at` / `effective_at` and refuses
  `valid_at` / `temporal_mode`; `sync_incremental` lost `since`; `delete_repo` needs
  `include_episodes` when episodes exist.
- **Results:** compact JSON everywhere; lists are bounded with totals; inspection returns
  `constraints_to_check` with a `basis` instead of `possible_violations` with a confidence;
  responses carry no overall confidence; call-path and file-brief results gained `unresolved`;
  history events gained `clock`; read tools no longer register repositories.
- **Behaviour:** restated decisions are kept per source with a `supports` edge instead of merged;
  the traversal edge from commits and PRs is `refers_to`, and their evidence anchors are deleted.
- **Added after the checkpoint (D46), nothing removed:** tool `sync_build_graph`; `build` in
  `inspect_change_against_decisions`, `packages` in `get_architecture`, `target.package` in
  `find_decisions_for_code`; migration 0034. (The `contradicted-by-build` reason and the exclusion
  it described were withdrawn again in D49.)
- **Added after that (D47–D49):** migrations 0035–0038; observed compiler inputs (`build_units`,
  `build_inputs`); `basis`, `references` and `relationships.qualified` in the `build` section; tool
  `sync_bazel_capture` (experimental, captured query output only). The build marks a relationship
  with no recorded dependency path and never removes one (D49 withdrew the exclusion D46/D47
  introduced). Upgrade: run `sync_build_graph` again (it re-reads manifests).
- **Upgrade:** migrations 0022–0033 run on start. Then run `sync_commits_from_git`,
  `ingest_symbols` and `sync_adrs_from_git` once: the commit and symbol lanes are reset, and ADRs
  with wrapped constraint sentences get a new version. Recorded episodes are kept. Back up the
  database first; there is no downgrade.

## Remaining build-data friction

- Evidence sources are a closed set (`adr`, `episode`, `source_file`, `symbol`) and every
  verifier re-reads the working tree. An executed check cannot be re-verified that way.
- A constraint has no identity across ADR versions; anything bound to one must be restated by the
  document.
- The symbol lane has no configurations: it indexes every file as if always compiled.
- Every lane so far can be rebuilt from the repository except episodes. Build observations
  cannot, so `delete_repo` and `retract` would have to learn them.
- Jobs live in process memory; a run's outcome must be stored to be an observation.
- Per-table reconcile and per-lane change detection are written out each time.

The first integration, reassessed to topology before execution, is in
the build-topology proposal (not included in this tree) (implemented for Cargo); the earlier
[recorded check runs](PROPOSAL-build-checks.md) are deferred.
