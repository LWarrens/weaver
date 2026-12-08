# Architectural refactor — living document

Branch: `refactor/architecture` (worktree `../weaver-refactor`, cut from `dev` @ 4b882ce).
Purpose: a smaller, more coherent Weaver in which each fact has one authoritative
representation and each time column has one meaning. Update this file in the same
commit as the change it records. The summary for review is [CHECKPOINT.md](CHECKPOINT.md); the
proposed next step is [PROPOSAL-build-checks.md](PROPOSAL-build-checks.md).

**Storage compatibility:** prototype. Schema changes are forward migrations; when a
change makes existing rows meaningless, it is listed under *Rebuild required* and the
fix is stated there. Deleting the database is never that fix once it holds recorded episodes
(docs/INTERNALS.md, "What can be rebuilt"). No compatibility shims.

## Current architectural model

Lanes observe sources and write typed rows into SQLite; tools read them.

| Lane | Source | Writes |
|---|---|---|
| adr | ADR markdown (`sync_adrs_from_git`) | adr_documents, decisions, constraints, claims, anchors, code links, entity nodes, edges |
| symbol | working tree (`ingest_symbols`) | files, symbols, symbol_refs, symbol_bindings, routes; derived symbol_edges, file_imports, communities |
| commit | git history (`sync_commits_from_git`) | commits, commit_files, commit_symbol_changes, decision_git_links |
| pr | merge/squash commits + GitHub (`sync_prs_from_git`) | pull_requests, decision_git_links, mined episodes |
| episode | caller text (`record_decision_episode`) | episodes, decisions, constraints, claims, anchors, edges |

Derived on demand: embeddings (`embed_all`), anchor verification against the working tree (every
request, D28), lane status (`index_lanes`). Which rows can be rebuilt: docs/INTERNALS.md.

What a result's fields mean: authority is a decision's `status`; currency is freshness; relevance
is a rank or a `basis`; `confidence`, where it remains, is local to its table (D29).

## Established invariants (✅ = enforced by a test)

- I1 ✅ `valid_from/valid_to` is belief (system) time, half-open `[from, to)`. Event time lives in
  `source_time` / `effective_from`.
- I2 Versioned rows are never updated in place; a change closes the old row and opens a new one.
- I3 Each relationship has exactly one stored representation.
- I4 ✅ Re-ingesting unchanged sources writes nothing.
- I5 ✅ Incremental ingest yields the same open state as a clean rebuild (ADR + symbol lanes).
- I6 ✅ Closing a decision closes everything that depends on it, through one routine.
- I7 ✅ Rows belong to one source: replacing a source's rows loses nothing another supplied (D22).
- I8 ✅ A unit that cannot be re-derived or half-applied is one transaction: an ADR version, an
  episode (D20, D31).
- I9 ✅ One writer per repository across processes (D17, D21).
- I10 Nothing a model produced, and no word match, is presented as a decision or a violation
  (D24, D26).

## Evidence-backed problems (from initial investigation)

P1 Temporal guarantee broken: symbols/edges/files UPDATEd in place; `sync_commits` writes
   commit-era symbol diffs into the working-tree `symbols` table and backdates `valid_from`;
   `valid_from` is ingest time in some tables, event time in others; 7 distinct "current" predicates.
P2 Supersession stored 4 ways (JSON cols, status, `supersession_edges`, `adr_documents.valid_to`);
   superseded ADRs are re-inserted and re-closed every sync, leaking open duplicate decisions.
P3 Decision→commit stored 3 ways (git link, `evidences` edge, anchor) with different times; git
   links lost on ADR edit. ADR→decision and decision→constraint stored as FK *and* edges. PR→commit 3 ways.
P4 Three decision-closing routines (re-sync, retract, merge) with different cascades.
P5 Identity: symbols keyed `(file,name,kind)` without unique constraint (overloads collapse);
   symbol resolved 5 ways, ADR id 3 ways, file paths normalized in 3 copies.
P6 `sync_incremental` ≠ full ingest: committed changes only, hardcoded extensions, re-syncs all
   ADRs on any `.md`, runs a full ingest per changed file; not covered by the oracle.
P7 Dead state: `freshness_manifests` never read; symbol/PR/entity-node embeddings never read;
   unused crates; `propose_links` queries a nonexistent column.
P8 MCP surface: repo-resolution boilerplate ×35; reads upsert repos; every error is
   `internal_error`; three response styles (JSON, pretty JSON, prose with job ids the UI scrapes
   by regex); `query`/`explain_answer` duplicate retrieval and can disagree; unbounded responses;
   `synthesize_adr_leads` assigns every lead the same ADR id; docs name nonexistent parameters.
P9 Heuristics presented as certain: route confidence hardcoded 1.0; Express/Go extractors accept
   any `x.get('…')`; tier-0 grammars only check parseability.
P10 No transactions in any ingest lane; no per-repo ingest lock.

## Baseline (dev @ 4b882ce)

- Source lines: adapters 5,850 · domain 1,626 · storage 7,954 (incl. 662 test) · tools 17,539 · top-level 2,463 · integration tests 779.
- Cargo.toml: 72 dependency lines (incl. 28 optional grammars). 23 tables, 21 migrations, 39 MCP tools.
- Tests: 210 (192 lib, 2 bin, 1 fixture, 15 integrity), all green. `cargo test` 72 s wall; debug build 1 m 47 s.
- Agent tasks against this repo at 4b882ce (release build, no embedding/LLM provider; script
  `mcpc.py`, kept outside the repo): `tools/list` 39 tools.

  | Call | Response | Time |
  |---|---|---|
  | sync_adrs_from_git | 71 B | 3.0 s |
  | sync_commits_from_git (500) | 142 B | 38.1 s |
  | ingest_symbols (job) | prose + job id | 134.1 s |
  | get_architecture | 5.1 KB | 7 ms |
  | index_status | 2.4 KB | 108 ms |
  | query "sqlite source of truth" | 24.6 KB | 129 ms |
  | find_decisions_for_code (file) | 0.4 KB | 3 ms |
  | inspect_change_against_decisions (1 file) | 40.2 KB | 152 ms |
  | focused_file_brief | 7.0 KB | 4 ms |
  | adr_lineage / impact_of | 0.3 / 0.8 KB | ≤1 ms |
  | trace_call_path | 8.6 KB | 4 ms |
  | verify_claims (ADR) | 10.2 KB | 140 ms |
  | find_stale_decisions / check_consistency | 3.3 / 0.3 KB | ≤2 ms |
  | find_orphaned_code | 341 KB | 6 ms |

## Decisions

- D1 (freshness_manifests) Drop the table and the `tool`/`view_hash` plumbing. It was an
  append-only cache with no reader; manifests are cheap to recompute and a cache keyed by
  commit cannot see working-tree edits anyway.

- D2 (supersession) Supersession is a relation *stated by documents* (`supersedes` in the newer,
  `superseded_by` in the older; either suffices), derived on read by
  `domain::entities::supersession_pairs` over current ADR rows. Dropped `supersession_edges`
  (keyed by version UUIDs → stale after every re-sync) and the rule that supersession closes the
  superseded ADR (it made every sync re-insert and re-close it). Superseded is a status, not a
  retraction. ADR files that no longer exist are now closed with their dependents. ADR-0006 amended.
- D3 (ADR id resolution) One resolver, `find_current_adr_by_id`, canonicalising any spelling via
  `adr_parser::canonical_adr_id` (the same rule the parser uses to store ids). Replaced three
  lookups that disagreed on "ADR-3" and on whether closed versions count.

- D4 (primary vs derived data) Episodes (and the decisions, retractions and facts recorded from
  them) are the only data Weaver cannot re-derive from sources. Every other lane is a function of
  files and git. So a migration that changes a derived lane's meaning *resets that lane* (deletes
  its rows; the next sync rebuilds them) instead of requiring the database to be deleted, which
  would lose episodes. 0024 resets the ADR lane this way.
- D5 (one stored representation per relation) `defines`/`imposes` are the decision/constraint
  foreign keys, `evidences` is `decision_git_links`, `includes` is `pull_requests.merge_sha`; the
  edge copies are no longer written. Traversal goes through the `graph_edges` view, which projects
  every typed relation into one vocabulary with validity and confidence (keeps ADR-0007's uniform
  traversal; ADR-0007 amended). Git links now record belief time in `valid_from` (I1).
  Commit↔decision links are *derived* by one rule (`sync_commits::link_commit`), run by the commit
  lane for new commits and by the ADR lane for new decision versions, so ADR edits keep their
  commit evidence.
- D6 (one decision-closing routine) `close_decision` / `close_constraint` cascade to constraints,
  claims, code links, git links and touching edges in one transaction. Used by ADR re-versioning,
  ADR deletion, `retract` (decision, constraint, episode). Removed `dedup_decisions` and
  `merge_decision_into`: a backfill for data written before ingest-time dedup, and the main source
  of in-place re-pointing of versioned rows (I2). REQ-074 withdrawn.

- D7 (commit history ≠ working tree) A commit's symbol diff is stored as immutable observations
  of that commit (`commit_symbol_changes`, time = commit time), not replayed into the
  working-tree `symbols` table. Removes backdating, file reopening by history replay, and the
  dependence on replay order. `trace_symbol_history` reports `symbol_added` / `symbol_removed` at
  commit time instead of `symbol_seen` at ingest time. Migration 0025 resets the commit lane.
  Build-data check: this is the shape a build observation would take (an immutable observation
  attached to the invocation that made it, with event time), see the friction log.

- D8 (symbol lane = per-file observations + derived graph) A `files` row is one observed content
  version of a path; its symbols, raw references (`symbol_refs`), local type bindings
  (`symbol_bindings`) and routes belong to it and are closed with it, in one transaction. The call
  graph, imports and communities depend on *all* current files, so they are derived: recomputed in
  full by a pure function (`domain::symbol_graph::derive`) from the stored observations on every
  run and reconciled against open rows by natural key (vanished → closed, new → inserted,
  unchanged → untouched; communities keyed by member set). Replaces the incremental maintenance
  machinery (name census, re-parsing unchanged files whose targets changed count, retired-target
  un-resolution, per-file `contains` closers, the pass-3 in-place resolver, in-place symbol line
  updates, file reopening) — four corrective commits (74d55ca, be2ae59, 7e14f56, #92) had targeted
  I5 in that design. Strategy reassessment: the shared assumption was "resolved edges are versioned
  rows maintained incrementally"; falsified by measurement (resolution is an in-memory lookup over
  ~8k distinct references; the 134 s ingest was per-row autocommit, not resolution). Same-named
  symbols in a file are now distinct rows (identity = row of a version; the old
  `(file, name, kind)` lookup collapsed overloads). Symbol embeddings (written, never read) dropped.
  Migration 0026 resets the lane (D4). Known limitation: edge extractors name a reference's source
  by function name only, so references from two same-named functions in one file are attributed to
  the first; fixing it needs extractor changes (the source's line), not storage changes.

- D9 (`sync_incremental` = scoping, not a second ingest path) It decides *which lanes* to run
  from the changed paths (committed since `since` + working-tree status) and runs each lane's
  normal entry point once: ADR sync if a path matches `adr_glob` (was: any `.md`), one hash-gated
  `ingest_symbols` if a path has an extractor (was: a hardcoded extension list and one ingest *per
  changed file* with that file as the pattern, which never retired deleted files and re-derived
  per file). Uncommitted edits were invisible before. The revwalk is now time-sorted so the
  timestamp bound cannot stop early on merge history.

- D10 (time predicate) Survey: the point predicate `valid_from <= t AND (valid_to IS NULL OR
  valid_to > t)` is already the only one used for "valid at t" (28 sites); graph.rs's
  `>= a AND < b` forms are "changed within window" event queries, not validity. The two deviants
  were interval-overlap reads in `trace_symbol_history` that treated `valid_to` as inclusive; now
  half-open. See R2 for why no helper.

- D11 (embed only what is read) Semantic retrieval compares decision vectors (`query`,
  `explain_answer`, `propose_links`) and commit vectors (`propose_links`). Constraint, episode,
  pull-request and entity-node vectors were written (one provider call each, at ingest) and never
  compared; their writes, `embed_all` passes, `index_status` coverage fields and columns
  (migration 0027) are removed. Also fixed: `propose_links` on a decision UUID queried a column
  that does not exist (`decision_code_links.repo_id`) and always failed.

- D12 (one response and error path; one job model) Every tool returns its result as compact JSON
  text through one helper (`json_result`); serialization failure is an error, not `{}`.
  `Error::InvalidInput` maps to MCP `invalid_params`, everything else to `internal_error` (was:
  all `internal_error`). The two prose job registries (`ingest_symbols_status`/`cancel_ingest`,
  `synthesize_adr_leads_status`) are one `Job` model with `job_status` / `cancel_job`: JSON
  `{job_id, kind, status: running|done|failed|cancelled, cancel_requested, progress, result,
  error}`. A failed job now reports its error (was: logged only; the manager client polled
  forever on failure). Job-starting tools return `{job_id, kind, status}`; the manager client
  parses that instead of regex-matching prose. Server instructions rewritten with the real
  parameter names; SKILL.md parameter names corrected (impact_of, trace_call_path,
  focused_file_brief, get_graph_snapshot, embed_all).

- D13 (reads do not register repositories) Twenty read-only tools called `upsert_repository`, so
  querying any existing directory silently created an empty repository (then listed by
  `list_repos`, and answered with empty results instead of "not indexed"). They now use
  `find_repository`, which returns `invalid_params` naming the ingest tools to run. The authoring
  tools that must work before a first ingest (`generate_adr_draft`, `validate_adr`) use
  `lookup_repository` and treat an unknown repository as one with no ADRs. Ingest tools still
  register. Tests that exercised "empty repository" behaviour now register the repository first,
  as any ingest does; contract added.

- D14 (one retrieval pipeline) `explain_answer` re-implemented `query` and had diverged:
  confidence filter fixed at 0, graph depth at 1, result count at 10, and a second RRF without a
  tie-break (order could differ between runs and from the answer it claimed to explain). It is
  removed; `query(explain: true)` returns `retrieval` (terms, graph seeds, per-candidate ranks)
  from the run that produced the answer. An embedding-provider failure in `query` is now reported
  as a failure (was: silently dropped and reported as "no provider configured").
  `docs/diagrams/retrieval-fusion.png` needs re-rendering from the updated `.mmd`.
- D15 (bounded responses; honest fields) `find_orphaned_code` and `get_architecture` take a
  `limit` and report complete counts; `inspect_change_against_decisions` takes `limit`, orders
  violations deterministically (was: hash-map order), and `relevant_decisions` now means the
  decisions behind listed violations or linked to a file in scope, snipped by default (was: every
  active decision with full text). `decision_code_links.symbol` was never written, so every symbol
  was reported orphaned (and the check was not repo scoped); the column is dropped (0028) and a
  symbol is orphaned when its file is.
- D16 (the schema tool reads the schema) `get_graph_schema` described a hand-kept table list (it
  missed nine relations and called `decision_git_links` unused), backed by a second hand-kept
  allow-list. Relations now come from `sqlite_master`; a test fails on any without a role. The
  `temporal_edges` count in `get_architecture`, which was not repository scoped, is removed.
- D17 (one writer per repository) Every lane reads stored state, decides, then writes, across many
  awaits; nothing prevented two runs of one repository from interleaving (a contract test with two
  concurrent ingests failed). `SqliteStore::lock_repository` is held by all writers;
  `upsert_repository` is insert-then-read so concurrent first ingests agree. `sync_prs` mines
  episodes through `record_locked` while holding it. `retract` now requires the entity to belong
  to the named repository (was: any id in the database), and its correction note is stored with
  that repository (was: `repo_id` NULL, which `delete_repo` could never remove). `delete_repo`
  canonicalizes the path when it still exists. The oracle's offline test moved to its own test
  binary: it mutates process environment and failed once when another lane saw it.
- D18 (one symbol name resolver) Five lookups by name differed in filtering, and the one behind
  `trace_call_path` and `focused_file_brief` took `LIMIT 1` without an order, so among same-named
  symbols it answered about an arbitrary one without saying so. Its `::name` suffix fallback could
  not match: no extractor stores a qualified name (0 of 1,345 here). `symbols_named` (exact,
  ordered, all matches) replaces them; single-symbol tools report the alternatives and
  `trace_call_path` takes `file`. Anchors still re-resolve only a unique name. The focused graph
  snapshot keeps its substring fallback: it is a discovery view. Not done: container-qualified
  identity (`impl`/class scope), which is what would separate same-named methods in one file.
- D19 (effective status) Supersession was derived only for `adr_lineage` and `check_consistency`;
  retrieval and `inspect_change` read the stated status line, so a superseded ADR still saying
  "Accepted" was returned as current and enforced at `high` confidence, against ADR-0006.
  `SqliteStore::supersessions` is applied by every decision reader (status `superseded`,
  `superseded_by`), inspection skips non-current guidance, and the aged-staleness query uses the
  same derivation (was: only the older document's own statement). The six hand-written
  `DecisionSummary` row mappers are one.

- D20 (one transaction per ADR version) Closing the old version and writing the new one spanned
  many statements; an interrupted sync left a document without its decision, and the next sync
  compared only the document row and called it unchanged. `write_adr_version` is one transaction.
  Commit evidence is derived for all ADR decisions on every sync, which repairs a stopped run.
- D21 (writers across processes) A daemon and a stdio server on one database share no mutex: a
  two-store test left 10 open ADR documents for 8 files. SQLite's write lock covers the whole
  database for one transaction only, so it cannot span a run that parses between reading and
  writing. The writer lock is now an OS file lock beside the database (released if the process
  dies); write transactions take SQLite's lock first, so the busy timeout applies; and a unique
  index allows one open ADR version per file (0029), as one already did for source files. No
  lease table, no coordinator. Needs Rust 1.89.

- D22 (rows belong to one source) An independent review reproduced four losses with one cause:
  rows rebuilt from an ADR also held what only episodes or pull requests could supply. An ADR
  edit closed an episode's constraint and lost PR links; the 0024 upgrade deleted them and
  resurrected retracted decisions; an episode could merge into a superseded decision and never
  be enforced. Now an episode merges into an ADR decision only when it adds nothing; otherwise
  it owns its decision. `supports` follows an ADR edit while the matched text is unchanged. One
  linking rule serves commits and PRs and the ADR lane applies it to stored ones. A keyword
  match is a link, not evidence. 0024 no longer resets the ADR lane: it closes only the leaked
  duplicates and moves legacy episode rows to episode-owned decisions (upgrade contract, and
  replayed on a database made by the 4b882ce binary: the first re-sync writes nothing). PR
  review bodies are not stored, so a reference that appears only in a review is not re-derived
  after an ADR edit.
- D23 (sync_incremental runs both lanes) Choosing lanes from a git diff missed reverts and
  checkouts, contradicting I5. Content comparison already makes both lanes write only changes,
  so the diff machinery and `since` are gone (REQ-031 amended).
- Also from the review: a non-ASCII ADR reference panicked the request; an unreadable file kept
  its old symbols; a cancelled ingest left the graph unreconciled (now reconciled, lane
  `partial`); a successor not yet in effect already superseded; one Windows prefix was wrong.

- D24 (a lead is not a decision) `synthesize_adr_leads` stored model output through
  `record_decision_episode` by default: an accepted-looking decision at confidence 1.0, retrieved
  and enforced like an authored one, plus a second model pass extracting facts from it, against
  ADR-0008; and the claim ADR-0003 asks for was never written. It now stores nothing unless
  `persist`, and then an episode plus an `observation` claim, atomically. 0031 closes decisions
  earlier runs recorded under `synthetic:llm` (a custom `episode_source` cannot be identified).
  Recommendation, maintainer's call (needs ADR-0008/0012 and REQ-071): remove the tool. The
  calling agent is a model with the whole repository; Weaver's part is the evidence
  (`decision_coverage`, co-change, nearby decisions), and a stored lead is read by nothing but
  claim inspection.
- D25 (silence is not orphanhood) `find_orphaned_code` called every file no ADR text names
  orphaned (62 of the files under `src/` here) and listed every symbol in them, which repeats the
  file list since links are file level. `decision_coverage` reports counts per directory and a
  short list, and says an unnamed file needs nothing. Retracting an episode now also closes its
  facts, corroborations and lead claim.

- D26 (a word match is not a violation) `inspect_change` reported `possible_violations` rated
  `high` whenever a constraint of an accepted ADR shared any word over three letters ("must")
  as a substring of any path, including paths reached through unresolved callers, while a
  decision that named the changed file but shared no word was not listed. The change is never
  read, so no result is a violation. It now returns `constraints_to_check` with a `basis`
  (names a changed file, names a caller, shared words) and the decision's `status`, matches
  whole significant words against changed files only, follows only resolved calls, and honours
  `valid_at` in the caller walk. No score replaces the old one.
- D27 (listed constraints are constraints) Bullets under an ADR's `## Constraints` heading were
  ignored: only obligation sentences in Decision and Consequences were extracted. Every item
  there is now a constraint.

- D28 (no freshness cache) Verifications were reused per (anchor, HEAD), and `cached` was the
  default: editing a file without committing left its claims `unaffected`. Verifying reads a few
  local files, so every non-`skip` request verifies; stored verifications remain as history. The
  cache warm-up after ingest and the `cached` mode are gone (ADR-0004 amended). An unreadable
  stored freshness now reads as stale (was: fresh).

- D29 (confidence is not one thing) What the field named `confidence` meant, by place: a
  response's was the minimum of decision confidences hard-coded to 1.0 (so any non-empty answer,
  and a consistency check that skipped its pairwise pass, claimed certainty); constraints carry
  an extraction heuristic's weight (0.65 / 0.9); symbol edges carry name-resolution certainty;
  git links encode a basis (0.95 explicit reference, 0.6 title words); fact edges and leads
  carry a model's self-estimate; `supports` a text similarity; stale and propose-links signals
  fixed rule weights. The response field is removed. The others stay, each documented as what it
  is; where it drove behaviour as if it were authority (inspect_change, PR evidence, lead
  storage, freshness) it was replaced by explicit basis, status or freshness (D22, D24, D26,
  D28). Not changed: `query min_confidence` filters decisions on a value that is 1.0 for all of
  them; route confidence is a stored constant (`resolution` holds the signal);
  `propose_links` scores are comparable only within one candidate type.

- D30 (shared names are not resolved) 91 function names are defined twice within a file here.
  A call to one resolved to the first definition at 0.95 (about 5% of resolved calls), before
  the receiver's type was consulted, and calls *made by* the second were attributed to the
  first. Receiver type now comes first; otherwise such edges are 0.4 (`ambiguous-target`,
  `ambiguous-caller`), below the default threshold of `trace_call_path` and the caller walk.
  The real fix is for extractors to record the caller's position (every language walker, plus a
  `symbol_refs` column); not done. Traversals stay separate: `query` expansion walks
  `graph_edges` both ways to find decisions, `impact_of` walks it forward from an ADR,
  `trace_call_path` walks `symbol_edges` by direction and resolution, and the inspect caller walk
  yields files. They differ in direction, node type and result.

- D31 (an episode is recorded whole) `record_decision_episode` wrote the episode, then called the
  model, then wrote facts, decisions, constraints, claims and anchors one statement at a time.
  A failure or cancelled request left a half-recorded episode, the one kind of row nothing can
  rebuild, and a retry added a second. Models and the working tree are now consulted first and
  everything is written through one `EpisodeWriter` transaction (contract: an injected failure
  leaves no row).
- D32 (deletion respects what cannot be rebuilt) `delete_repo` removed recorded episodes under the
  same single flagless call as indexes. It now refuses unless `include_episodes` is set. The
  classes of rows and the rules for them are in docs/INTERNALS.md, "What can be rebuilt".
- D33 (no database lock replaces the writer lock) SQLite's write lock covers the whole database
  and lasts one transaction; a sync reads files and git, decides, then writes many units, and
  must not block other repositories or readers for that long. Hence the per-repository file lock,
  with SQLite transactions per unit and unique indexes underneath (D21).

- D34 (a constraint is a sentence) Extraction took each *source line* containing "must",
  "never" and the like, so hard-wrapped ADRs yielded fragments such as "never silently dropped."
  and lost the rest of the obligation; a quarter of this repository's listed constraints began
  mid-sentence. Blocks are now unwrapped and split into sentences. The first sync after
  upgrading re-versions ADRs whose constraints were wrapped.

- D35 (relevance is not relatedness) Measured on three questions about this repository, `query`
  returned 10 of 12 ADRs, 42-45 of 53 constraints and ~25 KB whatever was asked: keyword search
  matched question words as substrings ("how", "can", "the") and ranked by raw counts, and
  graph neighbours that matched nothing were fused at equal weight above direct matches. Now
  BM25 over title, text and constraints with stopwords and a relative cutoff; graph results add
  no weight and follow the matches; 15 constraints; a condensed manifest. Same questions: 11-12
  KB, expected ADR first for two, and within the top three matches for the third. Keyword
  retrieval still cannot match paraphrases; that is what embeddings are for.

- D36 (second independent review) A reviewer of the cumulative diff found, and contracts then
  reproduced: `## Constraints` claims unprovable immediately after sync, so strict inspection
  refused (D27); drift reaching `find_stale_decisions` only if something else had verified
  (D28); keyword matching missing plain word forms (D35); a re-versioned ADR undoing
  retractions, which every wrapped ADR would have hit on upgrade (D34); repeated episodes
  multiplying decisions (D22); fenced code read as prose (D34); concurrent process startup
  failing on journal mode and migrations (D21 claimed multi-process safety); retraction of a
  stored lead reporting nothing; mined episodes blocking deletion (D32). All fixed. A retraction
  now holds across versions of a document while the retracted statement reads the same.

- D37 (synthesis belongs to the caller; maintainer's decision) Removed `synthesize_adr_leads`,
  its job wiring, prompt parsing, storage helpers and the manager button. The calling agent has a
  model and the same evidence: `decision_coverage` names the files no decision mentions, and
  `focused_file_brief` gained `changed_with` (files committed together), the one retrieval the
  tool had that nothing else exposed. Stored observations stay in the database, count as recorded
  knowledge for `delete_repo`, and `retract` on their episode closes them. No tool lists them.

- D38 (an episode owns what it states) Merging an episode into a matching decision filed its
  constraints, files and entities on a row another source owned. Reproduced: retracting the
  second of two episodes left its constraint in force; retracting the first removed the
  second's; an episode that merged into an ADR decision vanished when the ADR was reworded.
  D22 and D36 had each patched one case of this, so the shared assumption (a statement can live
  on someone else's row) was dropped: every episode records its own decision and `supports`
  expresses sameness. Only repetitions within one episode fold. Recording an identical
  observation again writes nothing. Cost: a statement made by several sources appears once per
  source in results, and no read collapses them. Retracting a decision does not retract other
  sources' copies; `retract` names them.
- D39 (retraction and provenance) A retraction now holds across every version of an ADR while
  the statement reads the same, including after being reworded and restored. The 0024 upgrade
  had given each legacy inferred file link to the lowest random id among the contributing
  episodes. It now moves a link only to the episode whose ingest instant it carries, and marks
  the rest `link_source = 'unattributed'`, left in place and carried across ADR versions.
  Unattributed links are indistinguishable from other links in tool results. Adopted episode
  decisions have no claim, and an episode that only corroborated before the upgrade has no
  decision of its own (its wording was never stored).

- D40 (a reference is not evidence) An explicit "ADR-0001" in a commit or PR also anchored that
  message on the decision's claim. Reproduced: a commit saying it complies with an ADR added
  evidence to the claim; and since a commit anchor is verified by reachability, a rebase would
  read as the decision's own evidence drifting. Only the link is stored now (I3, I10); 0032
  deletes the anchors; the traversal edge is `refers_to`. `unaffected` means cited sources are
  unchanged, never that code complies. REQ-032 and ADR-0007/0011 amended.

- D41 (times stay separate) Checking the three times showed two defects. The effective-time mode
  bounded the end of effect with belief time, returning old and new versions together and
  retracted rows; and constraints were read with no validity filter, so retracted constraints
  came back from `query`, `find_decisions_for_code`, inspection and `check_consistency`.
  `valid_at` + `temporal_mode` became `known_at` and `effective_at`, independent filters; the old
  names are refused. History events carry `clock` (`source` | `recorded`), and a closed
  decision's start is no longer labelled superseded (`tests/time_contracts.rs`). Limits: effect
  has no end; episodes have no effective date apart from `occurred_at`; observation time is stored
  and shown but no decision lookup filters by it; an ADR date is read only from a `Date:` line
  under `## Status`; other tools ask belief time only.

- D42 (ambiguity is not a low score; maintainer's decision) Ambiguous edges were kept at 0.4,
  walkable by lowering `min_confidence`, drawn as fact by `focused_file_brief` and both graph
  snapshots, and counted in communities; unresolved ones were invisible, so a symbol with only
  unsettled callers looked uncalled. One view, `resolved_symbol_edges` (0033), now defines what
  is followed. `trace_call_path` and `focused_file_brief` report `unresolved` with candidate
  identities; inspection warns with the files that may call in; snapshots state how many they
  leave out (`tests/symbol_contracts.rs`). Not attempted: better resolution. Candidates are
  every same-named symbol (narrowed to the file when known), so common names are noisy, and
  `unique-name` (0.6) matches are still followed although an external method of that name
  would match too.

- D43 (a commit is ingested whole) Measuring costs showed commit sync writing each file and
  symbol change in its own transaction. A run interrupted between them left a commit that
  counted as ingested with its changes missing, never to be retried (reproduced with an
  aborting trigger). `record_commit` writes the three together; 200 synthetic commits went from
  14.7 s to 0.8 s. Links are written after and are re-derived by `sync_adrs_from_git`.

- D44 (a request reads one state) Driving the HTTP daemon with reads during re-sync returned a
  decision without its constraint: an answer takes several queries and a commit landed between
  them. Atomic writes were not enough; the same held across processes. Every read tool now runs
  on its own read-only connection inside one SQLite read transaction (`read_view`), which writers
  do not wait for; freshness observations are appended through the writable store. The same test
  showed file versions visible before the graph derived from them. One transaction for a whole
  symbol ingest would hold the write lock for its duration (90 s at 4,000 files, past other
  processes' 30 s busy timeout), so the symbol lane is marked `indexing` for that window and
  graph reads say relationships may be missing; a run that died leaves the mark
  (`tests/daemon_contracts.rs`, `tests/symbol_contracts.rs`). The guarantee is per tool request
  through the server, not across requests.

- D45 (ranking; maintainer's decision) The revised ranking (D35) is accepted provisionally: there
  is still no recorded question set to hold it to. Graph traversal (`impact_of`, `adr_lineage`,
  `trace_call_path`) stays an operation of its own, independent of how `query` ranks.

- D46 (build topology before build execution; maintainer's direction) The first proposal
  (recorded check runs) exercised Weaver's evidence and temporal machinery before establishing
  that build data is useful at all. Reassessed in the build-topology proposal (not included in this tree):
  topology (what the build declares) comes first, because it is rebuildable from the repository
  and the tool like every other lane, needs no new ownership rule, and execution observations
  would need it to say what they cover. `sync_build_graph` records a Cargo workspace's packages,
  dependencies and targets from `cargo metadata --no-deps --offline` (migration 0034), as
  closed-and-reinserted belief-time rows. Three things read it: `resolved_symbol_edges` stops
  walking a relationship from one package to another the first does not depend on (reported as
  `contradicted-by-build`); `inspect_change_against_decisions` names the packages and integration
  tests a change reaches; `find_decisions_for_code` takes `target.package`. `get_architecture` lists
  the declared packages. On two real workspaces the build contradicted 3 of 164 and 52 of 495
  walked cross-package relationships; the contradicted ones are `Vec::push`, `len`, `iter`,
  `open`, `parse` matched to a same-named symbol of an unrelated crate (the limitation in item 3
  below, in its cross-package form). Walks judge against the topology as recorded now, whatever
  `valid_at` they ask about; dev-dependencies count as declared, so nothing is contradicted that
  a test could legitimately use. Not recorded: configurations, outcomes, features, per-file
  membership of targets (`tests/build_contracts.rs`).

- D47 (build evidence is judged when a relationship was observed; kinds of membership; maintainer's
  direction) D46 judged history by the present topology and used one word, "owns", for directory
  containment, declared dependency, target entry files and compiler inputs. Migration 0035.
  (1) A cross-package relationship is contradicted only when the recorded topology is evidence
  for *that time and now*: `build_packages.manifest_hash` must equal the manifest `files` holds now
  (else stale or never indexed), and the topology of each package the caller reaches must predate
  the relationship or the manifest held when it was observed must be that content. Otherwise it is
  *insufficient*, stays walkable, and is counted with a reason (`build_insufficient`,
  `inspect_change.build.relationships`). Contradicted and insufficient are different results.
  (2) Dependencies are recorded only when a manifest names a member by `path`: a registry
  dependency sharing a member's name is not that member. (3) The compiler's dep-info left by past
  builds is recorded as observed inputs per compilation unit (`build_units`, `build_inputs`, keyed by
  `target` and `configuration`, not Cargo's names), and `inspect_change` reports each changed file's
  basis: `directory`, `observed-input`, or both. SQL migrations belong to the library that read them
  only once a build has been seen to; absence of an observed input is not evidence of non-membership.
  A file another package was observed compiling is not one package's to rule on. (4) Dependents
  carry `references`: the changed-file symbols they were seen to use; declared reach is an upper
  bound, references what the index saw. Rejected: judging by one workspace-wide manifest epoch
  (a manifest edit anywhere un-judged every older relationship; narrowed to the caller's reach);
  a generic build provider table (Bazel's files belong to several targets and configurations, its
  observed inputs are not exposed, and no second system is implemented). Measurements and the
  Bazel/abseil-cpp comparison: the build-topology proposal (not included in this tree), Part II.

- D48 (experimental Bazel ingestion; maintainer's direction) `sync_bazel_capture` records the
  output of `bazel query --output=streamed_jsonproto` and, optionally, `bazel cquery
  --output=jsonproto` that the *caller* captured; Weaver never runs Bazel. Targets are labels,
  membership and dependencies are relations between labels, a configuration is the identity cquery
  printed; none of it is shaped like a Cargo package (migration 0037, `bazel_*` tables).
  `inspect_change` adds `bazel`: targets naming a changed file, dependents and `_test` rules within
  the capture. Tested on a trimmed real abseil-cpp capture (`tests/fixtures/bazel-abseil`). Not
  audited by `verify_index_integrity` (`not_audited`: the capture is not reproducible by Weaver).
  Feature surface deliberately not widened: no select() resolution, no observed inputs, no
  invocation.

- D49 (the build qualifies and never excludes; one lifecycle; maintainer's direction) A recurring
  defect in D46–D48: *absence from an observation was read as absence from the environment*. Each
  instance had been patched with one more condition and one more view: directory ownership read as
  exclusive compilation (so a macro or `include!` crossing packages was "contradicted"); two
  observed endpoints read as every unit observed; the topology as recorded now read as the topology
  then (manifest-hash and epoch conditions); an input filtered out because its file had changed
  since (the observation read as a statement about the file now); a Bazel capture closing
  everything it did not mention (a narrower query read as the rest having gone); a label not in
  the capture read as a source file; a unit identity assembled from fingerprint fields that could
  be missing. Nine views and three policy tiers existed to decide when exclusion was safe. The
  shared assumption was that build evidence can *establish absence*; none of it can (a build
  declares what is allowed and what was seen to build, not what the source may reference). So:
  (1) no relationship is excluded: `resolved_symbol_edges` is again only "settled on one symbol";
  `build_qualified` marks cross-package relationships the recorded topology gives no dependency
  path (`qualification: no-declared-dependency`, `relationships.qualified`), and the contradicted,
  established, unestablished, insufficient, observed-membership, edge-packages and cross-package
  views, `contradicted-by-build` and the manifest-evidence conditions are removed.
  (2) A unit is Cargo's own: configuration + dep-info stem; the fingerprint role/features parsing is
  removed, so a missing fingerprint cannot merge two units. (3) Observations are kept as made: an
  input is not dropped because the file changed or went (`basis` says a compiler read it; whether
  the file is still the same is the reader's question), and the mtime filter is removed.
  (4) The topology is recorded as of a time and Weaver keeps no earlier topology: a question about a
  time before the record is not qualified, and `trace_call_path` says so; belief-time history of
  the rows exists, a reconstruction of the build at an earlier time does not. (5) One lifecycle,
  `reconcile`, serves both lanes: make the open rows an observation *speaks for* equal what it saw,
  leave the rest. Cargo speaks for the whole workspace (and for a unit only when its dep-info was
  seen again, or its package left); a Bazel capture speaks for the targets it describes (configured
  rows only for targets cquery described) and never closes captures or configurations. What stays
  unshared is topology: packages, dependencies, targets, units and inputs on one side; labels,
  typed relations, configurations on the other. (6) A label the capture does not describe is
  `to_kind: unknown`, not a file. Migration 0038 drops and recreates the derived tables and views;
  run `sync_build_graph` and `sync_bazel_capture` again. Size: src +2,102 lines over the pre-build
  checkpoint (was +2,394); `build.rs` 892 → 649 lines; live schema 12 → 5 views; 21 → 14 build
  objects. Tests: the exclusion tests were replaced by contracts for the new semantics; the
  `missing_manifests` and manifest-epoch tests were removed with the machinery they tested.
  Cost on a package-less 4,000-file repository: unchanged within noise (PROPOSAL Part III §20). Rejected: keeping exclusion for the one case it was safe in (a unit observed on both sides: a
  macro, `include!` or generated file still defeats it); a generic evidence framework.

- D50 (episode content is retrievable; maintainer's direction after the follow-up evaluation) The
  evaluation (the follow-up evaluation, not included in this tree) found that `query` ranked only decisions: knowledge
  recorded as episode text, or as a retraction's replacement note, could not be found unless it
  had been turned into a decision. `query` now also ranks *passages* of episode content (whole
  lines under the nearest Markdown heading, at most 1,200 characters, same BM25 as decisions) and
  returns at most five with `source`, `source_uri`, `occurred_at`, the line range and any
  retractions of decisions of that episode. Nothing is extracted, nothing becomes a decision,
  nothing is stored beside the content (no index table, no embeddings, no LLM). Corrections:
  `retract` on an episode now closes the episode itself in belief time (migration 0039,
  `episodes.valid_to`; before, its content stayed indistinguishable from current), and a
  replacement note names the retracted decision so it is found by its subject. A history query
  (`valid_at`) before the retraction still returns it. Rejected: an FTS5 virtual table (a second
  copy of the content to keep in step, for passages that a scan of one repository's episodes
  ranks in milliseconds); returning whole episodes (the evaluation's context-dump problem);
  turning matched passages into decisions.
- D51 (REVERTED in the round after 006ed24) A passage recorded from a repository file carried
  `source_check` (`unchanged`/`changed`/`missing`). It answered a real failure (the recorded copy of a
  handoff kept saying a corrected caveat; the document-first evaluation (not included in this tree), section 7) with a mechanism
  that rests on two guesses: a relative `source_uri` means the episode is a *copy* of that file, and
  text containment means the file still says it. `eval/document-first/d51-boundary-probe.md` shows
  both fail on cases a maintainer meets: a note *about* a file read `changed` although the file never
  contained it; a faithful historical quote read `changed` although it is correct as history; a sentence
  still present whose meaning the file had since reversed read `unchanged`. The right fix for the
  original failure is not to record a copy of an authoritative document (reference it; read it where it
  lives), which needs no synchronisation. No independent requirement kept the check, so the code,
  its test and its TOOLS.md paragraph were removed; the report and its negative results stay. What
  Weaver distinguishes instead: an observation worth preserving historically (an episode: what was
  said when), a reference to knowledge kept elsewhere (a path the reader opens), evidence supporting an
  observation (an anchor over exact text, verified), and an association with the environment (a code
  link). Nothing here implements repository indexing or a reference provider.
- D52 (a retraction is one change) `retract` closed rows in up to four separate transactions and wrote
  its correction note in a fifth. `tests/episode_retrieval.rs`
  (`a_retraction_whose_note_fails_changes_nothing`) refused the note with a trigger: the decision, its
  constraint and the episode were already closed, so a caller who repeated the call got "already
  retracted" and the correction was never recorded. `SqliteStore::retract` now closes what is retracted
  and writes the note in one transaction (`close_decision_on`, the one closing routine, inside it);
  a failure changes nothing. Not changed: what retraction means (closing in belief time, history kept).
- D53 (a small agent surface; recording is text; Weaver calls no model; maintainer's direction after the
  relational-layer review) The evaluations measured short-horizon, local acquisition; they do not show
  that orientation, strategy, delegation and avoided repetition do not compound over long projects, so no
  capability was removed for lack of a longitudinal measurement. What was reduced is what an agent must
  carry in its head. *Inventory by intention* (37 tools): ordinary work (ask: `query`,
  `find_decisions_for_code`; orient: `focused_file_brief`; check a change:
  `inspect_change_against_decisions`; remember and correct: `record_decision_episode`, `retract`; keep
  current: `sync_incremental`); specialised investigation (`trace_call_path`, `trace_symbol_history`,
  `impact_of`, `adr_lineage`, `diff_architecture`, `get_architecture`, `find_stale_decisions`,
  `check_consistency`, `decision_coverage`, `propose_links`); verification (`verify_claims`); knowledge
  authoring (`generate_adr_draft`, `validate_adr`, `generate_adr_patch`); data acquisition
  (`sync_adrs_from_git`, `ingest_symbols` with `job_status`/`cancel_job`, `sync_commits_from_git`,
  `sync_prs_from_git`, `sync_build_graph`, `sync_bazel_capture`, `embed_all`); administration and
  diagnostics (`list_repos`, `index_status`, `delete_repo`, `get_graph_schema`, `get_graph_snapshot`,
  `verify_index_integrity`, `reload_daemon`). *Decision*: a server offers a surface. `agent` (default) is
  the seven tools of ordinary work; `full` is all of them. The daemon serves the first at `/mcp` and the
  second at `/admin/mcp` (the manager client, scripts); stdio takes `--surface`. Nothing was merged to
  lower a count: no dispatcher, no union schema, no operation selector; each tool keeps one
  responsibility, and every function behind a tool remains a library primitive. A tool off the agent
  surface is a tool a person, script or specialised routine reaches by naming the full surface.
  *Cognitive cost, per dimension.* Names and descriptions: seven names, discovery 33.6 KB to 11.1 KB
  and instructions 1.5 KB to 0.8 KB (`eval/surface/`). Parameters: `repo_path` plus one or two required
  fields per tool; the expert parameters (the three times, `verify`, `include_full_text`, `explain`,
  `graph_depth`, `min_confidence`) are optional with defaults and were left: `graph_depth` 2 has a test
  and none costs a decision to ignore. Choosing: three tools take a file (`find_decisions_for_code`,
  `focused_file_brief`, `inspect_change_against_decisions`); they answer three questions (what applies,
  what is here, what did my change touch) and the instructions say so in one clause each; whether agents
  confuse them was not measured, and a merge would give one tool two unrelated responsibilities.
  Sequences: none; `sync_incremental` is advice, and `warnings` say when it is due. Internal concepts:
  `episode` remains, because `retract` addresses what `query` returned by its id; `lane`, `anchor` and
  `claim` are not needed to call anything. What a call establishes: the skill states, in four lines,
  that `status` is authority, freshness is currency, `basis` is why something was listed and `warnings`
  are part of the answer. The skill (590 lines, a manual) is now 50 lines; the reference lives in
  `docs/TOOLS.md`. *Recording.* `record_decision_episode` became `record_observation`: `repo_path` and
  `content` are required, `source` defaults to `agent`, `occurred_at` to now, `decisions` is optional and
  only for statements that should be linked to code and verified; an omitted time is not part of the
  identity of a repeat, so recording the same words twice is one record. Nothing is extracted, so no
  provider, model or embedding is needed. *No model.* The one consumer of `src/llm.rs` was episode fact
  extraction, whose product (free-text `fact_subject`/`fact_object` temporal edges) was read by no tool:
  only retraction and deletion touched them. `llm.rs`, the providers, `WEAVER_LLM_*`, `--llm-*`,
  `facts_extracted`, `facts_mined`, `extract_json_array` and the mock-provider tests are removed; old
  `llm_*` keys in a config file are accepted and ignored so an existing file starts; edges written by
  earlier versions are kept, retracted with their episode and removed with their repository (a delete
  test now plants one). *Build output.* `inspect_change` no longer returns `build.run` (`cargo test -p …`):
  it named a verification routine for the caller; the packages, tests and relationships it was made from
  are still returned, and choosing and running a check is the caller's. *Audit of what remains.*
  Embeddings have consumers (`query` semantic retrieval, restatement matching, `propose_links` over
  commits); the unused embedding columns of earlier migrations (symbols, constraints, ADR documents,
  episodes, entity nodes, pull requests) are left, since dropping them is a migration for no behaviour.
  `generate_adr_*` are templates, not synthesis. `propose_links` and `get_graph_snapshot` have consumers
  (suggestions; the manager). No synthesis path remains. Rejected: a tool taking an `operation` argument
  (an opaque selector); merging the three file-centred tools; removing `query`'s expert parameters for
  300 bytes; renaming `inspect_change_against_decisions` (a long name; the tests and the evaluation records name it).
- D54 (integration readiness: a bounded `inspect_change`; the breaks are written down; maintainer
  authorization of the pass). `inspect_change_against_decisions` listed up to 50 constraints and told the
  caller to raise `limit`, with no way to continue. It now lists 20 by default and pages: `offset`
  in, `truncated` and `next_offset` out, and the warning names the next call; a larger `limit` still
  takes everything at once. The three file-centred tools were reviewed for contract overlap and left
  alone (`find_decisions_for_code` answers "what applies to this target", `focused_file_brief` "what is
  here", `inspect_change` "what does this change touch"); merging them was not done to reduce a count.
  Compatibility was checked rather than assumed: the manager client and `scripts/` use `/admin/mcp` and
  none names `record_decision_episode`; the breaks that remain for an outside client (the `/mcp` surface,
  the rename, ignored LLM options, `build.run`, default `limit`) are listed in `docs/TOOLS.md` under
  "Changes that break existing clients". Unused embedding columns and Markdown indexing: untouched.
  History audit (read-only): see "Integration readiness" below.
  Reviewer follow-up on paging: the ordering already ends in a total tie-break (ADR id, constraint text,
  decision id; entries are unique per decision and text), so no code change was needed; the documentation
  now says offsets are positions, not cursors, and can shift if the index changes between calls.

## Rejected approaches

- R2 A shared Rust helper emitting the "valid at t" SQL fragment: every use is a static literal
  of one fixed shape, so a helper turns 28 `sqlx::query(r#"…"#)` literals into `format!` strings
  without removing a rule; the rule lives in I1 and the survey above.
- R1 Replacing `walkdir` with `ignore::WalkBuilder` as a dependency cleanup: changes which files
  are eligible (hidden files, nested .gitignore), so it belongs with the ingest rework, not here.

## Completed changes

1. Drop `freshness_manifests`, unused `minigraf` and `regex` crates (D1).
2. Supersession derived from documents; single ADR-id resolver; deleted ADR files closed (D2, D3).
   Contract tests: `tests/lifecycle_contracts.rs` (re-sync writes nothing; superseded ADR stays
   believed and lineage is derived; deleting an ADR file closes all it declared).
3. One stored representation per relation + `graph_edges` view; derived commit links; one
   decision-closing routine; `dedup_decisions` removed (D4–D6). Contracts added: editing an ADR
   keeps its commit evidence; retracting a decision closes everything it carries.
4. Commit symbol history as per-commit observations (D7). Contract: commit history is independent
   of ingest order and never touches the working-tree table.
5. Symbol lane as per-file versions + derived, reconciled graph (D8); symbol embeddings removed.
   Contracts: re-ingesting unchanged files writes nothing (all symbol-lane tables, open and closed);
   same-named symbols in one file stay distinct; editing a file versions it, closes the old
   version's symbols, re-points an unchanged caller's edge and leaves no open edge on a closed
   symbol; a linked file losing all its symbols is a `missing_symbols` staleness signal (that
   signal compared closed and open symbols of one file row, which per-version files would have
   silently disabled; it now compares across versions of the path). The 15 `index_integrity`
   oracle tests pass unchanged.
6. `sync_incremental` rewritten as lane scoping over committed + working-tree changes (D9).
   Oracle test: committed rename + deletion, uncommitted edit + new file + ADR edit, then
   `sync_incremental` → ADR and symbol lanes equal a clean rebuild.
7. Half-open validity in trace overlap queries (D10). Unread embeddings removed; `propose_links`
   by decision UUID fixed, with a test (D11).
8. MCP response/error/job uniformity (D12). Verified end to end over stdio MCP (release build,
   fresh DB, this repo at 4b882ce): ingest job → `job_status` `done` with result; response sizes
   for former pretty-JSON tools −20–30% (`focused_file_brief` 6,974 → 4,845 B, `verify_claims`
   10,180 → 7,659 B, `find_orphaned_code` 365 → 285 KB). Manager client: `svelte-check` 0 errors.
9. Reads no longer register repositories (D13); contract
   `reading_an_unindexed_repository_is_an_error_and_writes_nothing`.
10. `synthesize_adr_leads`: every lead of a run got the same ADR id (drafts are never persisted,
    so `next_adr_number` never advanced); leads are now numbered consecutively, with a test.
    `inspect_change` caller expansion re-queried every earlier file on each hop; now queries only
    the files the previous hop added.
11. `explain_answer` folded into `query(explain: true)` (D14).
12. Bounded `find_orphaned_code`, `inspect_change`, `get_architecture`; dead symbol-link column
    removed (D15).
13. `get_graph_schema` derived from the live schema (D16).
14. Per-repository writer lock; retraction scoped to its repository (D17). Closes P10.
15. One ordered symbol resolver; ambiguity reported (D18).
16. Superseded decisions marked everywhere and not enforced (D19).
17. Remaining `git` shell-outs replaced by git2 (no git binary needed); lint-clean tree; CI runs
    clippy `-D warnings` and a `--no-default-features` build, without the duplicate oracle step.
18. Writers coordinated across processes; ADR versions atomic (D20, D21).
19. Source ownership of rows, including on upgrade (D22, D23).
20. Evidence semantics: leads are not decisions, coverage instead of orphans, change inspection by
    basis, verification against the working tree, no response confidence (D24-D29).
21. Shared symbol names not resolved with certainty (D30).
22. Persistence boundaries: atomic episodes, guarded deletion (D31-D33).
23. Usefulness, measured: sentence constraints, relevance ranking, smaller answers (D34, D35).
24. A contract test over a real stdio MCP session (`tests/mcp_contracts.rs`).
25. Defects from a second independent review (D36).

## Remaining opportunities (expected value order)

1. Symbol identity: extractors should record the caller's position and the containing type, so
   same-named methods resolve instead of being marked ambiguous (D30, D18).
2. Retrieval quality beyond words: no paraphrase matching without embeddings; no recorded set of
   questions with expected answers to hold ranking to.
3. Qualified calls lose their qualifier: in the synthetic repositories every `Vec::new()`
   resolved, as `same-file` 0.95, to the local type's `new`. Ambiguity handling (D42) does not
   catch it, since only one local symbol has the name. D46 removes the cross-package form
   (52 of 495 walked cross-package relationships in one workspace); within one package it stands.
4. Heuristics: route confidence is a stored constant; Express/Go route patterns match unrelated
   calls; tier-0 grammars only prove parseability.
5. Dead or silent state: the mock LLM provider is reachable outside tests; embeddings record no
   model or dimension; `query min_confidence` filters a constant; the job map never evicts; tool
   parameters accept unknown fields.
6. Not stored, so not re-derivable: PR review bodies (an ADR cited only in review, D22). A
   retraction does not survive rewording of the statement, or a rebuilt database.
7. `docs/diagrams/retrieval-fusion.png` shows the old fusion and is no longer referenced;
   re-render it from the `.mmd`.
8. Not exercised: real LLM, embedding and GitHub providers; daemon hot reload under load.

## Measured costs of sync and freshness

Accepted with the policies (maintainer's decision), recorded so they are not mistaken for free.
Synthetic Rust repositories, release build, no providers, stdio MCP, one Windows development
machine; single runs, and repeated runs differed by up to 3x on the short write operations. Read
as orders of magnitude. Milliseconds.

| | baseline, small | small | medium | large |
|---|---|---|---|---|
| source files / ADRs / commits ingested | 100 / 20 / 200 | 100 / 20 / 200 | 1,000 / 100 / 500 | 4,000 / 300 / 500 |
| symbols / symbol edges | 1.4k | 1.4k / 3.9k | 12.6k / 37.5k | 48.8k / 148.5k |
| first symbol ingest | 11,500–38,600 | 800–2,200 | 18,800–20,000 | 90,200 |
| first commit sync | 4,900–6,600 | 800–2,200 | 2,000–3,900 | 4,200 |
| `sync_incremental`, nothing changed | 4 | 150 | 1,100 | 3,600 |
| `sync_incremental`, one committed source file | 3,100 | 320 | 1,700 | 5,500 |
| `sync_incremental`, one committed ADR | 2,800 | 250 | 1,200 | 3,400 |
| `sync_adrs_from_git`, nothing changed (relinks) | 13 | 50 | 110 | 270 |
| `query`, default verification | 175 | 40 | 50 | 50 |
| `find_decisions_for_code` | 170 | 27 | 6 | 3 |
| `inspect_change_against_decisions` | 9 | 65 | 330 | 590 |
| `find_stale_decisions` | 2 | 53 | 170 | 310 |
| `focused_file_brief` | 4 | 15 | 40 | 100 |
| `trace_call_path`, a name 100–4,000 symbols share | 29 | 35 | 60 | 125 |

The large column predates read snapshots (D44), which add 3–8 ms to a read.

- **An unchanged `sync_incremental` is proportional to repository size**: it reads and hashes
  every file, re-derives the whole call graph and communities, and relinks every stored commit and
  PR against every ADR decision. The baseline's 4 ms looked only at commits made since its last
  run, so it saw no uncommitted edit; when there was a commit it cost 3 s at 100 files.
- **Verification is paid on reads**: inspection and staleness grow with the claims they check. A
  verification row is appended per anchor each time its observed state or `HEAD` differs (1,100
  rows from one inspection of the large repository), and nothing prunes them.
- **First symbol ingest** is 90 s at 4,000 files, and graph answers are marked incomplete while
  it or any re-derivation runs (D44).
- Not measured: memory, more than 500 commits, embedding, LLM and GitHub providers.

## Rebuild required

- 0039 (D50): adds `episodes.valid_to`. No rebuild; existing episodes stay current.
- D51 reverted, D52 and D53 add no migration. Databases written by earlier versions open unchanged; fact edges from earlier episode extraction stay in `temporal_edges`.

- 0023 (D2) + 0024 (D4, D5, D22): 0024 deletes the duplicate edge rows, closes decisions
  leaked by the old supersession churn and gives legacy episode contributions their own
  decisions. No rebuild; nothing but the duplicate edges is deleted.
- 0025 (D7): resets the commit lane. Run `sync_commits_from_git` once to rebuild commits, their
  symbol changes and their links.
- 0026 (D8): resets the symbol lane (files, symbols, routes, edges, imports, communities; drops
  symbol embeddings). Run `ingest_symbols` once; this also removes the symbol rows the pre-0025
  commit replay had written.
- 0027 (D11): drops unread embedding columns; no rebuild needed.
- 0028 (D15): drops the never-written symbol column of code links; no rebuild needed.
- 0029 (D21): closes duplicate open ADR versions of a file, then forbids them.
- 0030 (D22): unique open git link per decision and ref.
- 0031 (D24): closes decisions that were stored from model-generated leads.
- D34: no migration; the next `sync_adrs_from_git` re-versions ADRs whose constraints were
  extracted from wrapped lines.
- 0024 was rewritten on this branch (D22). A database migrated by an earlier build *of this
  branch* fails the checksum; none exists outside test scratch directories.

## Verification results

- After change 1: 210/210 tests green.
- After change 2: 213/213 green (3 new lifecycle contracts).
- After change 3: 210/210 green (−5 `dedup_decisions` tests, +2 lifecycle contracts).
  Migration check: the baseline DB (built by the 4b882ce binary from this repo) migrated through
  0022–0024, then one `sync_adrs_from_git`, reproduces the ADR lane exactly: 12 ADRs, 12
  decisions, 65 claims, 70 anchors, all 102 commit links re-derived from stored commits; the
  `graph_edges` view yields the same 167 relations the stored edge copies held. Agent-task
  responses are byte-identical except `impact_of` (+4 B, ids). Commit-bridge query over the view:
  0.1–1 ms.

- After change 12 (database from change 5, this repo at 4b882ce): `find_orphaned_code` 285 KB →
  45 KB, `inspect_change` 40 KB → 34 KB.

- After change 4: 210/210 green (+1 contract).
- After change 5: 216/216 green (+3 contracts; storage/trace tests ported to the observation API).
  Fresh DB, this repo at 4b882ce (release build, same machine as baseline):
  `ingest_symbols` 134.1 s → 3.0 s; `sync_commits_from_git` 38.1 s → 24.8 s (D7);
  `sync_adrs_from_git` 2.95 s → 1.5 s. Open rows: 78 files (=), 1,345 symbols (1,252 before: overloads
  no longer collapse), 8,218 `calls` edges (baseline held 14,270 rows of which exactly 8,218 were
  distinct — repeated references were stored once per occurrence), 566 `contains` (=), 494 imports (=).
  Resolution mix shifts toward unresolved because 137 names are now ambiguous (84 before).
  Agent tasks: response sizes within ±3% except `find_stale_decisions` 3,324 → 1,152 B and
  `find_orphaned_code` 341 → 365 KB (more symbols). Timings unchanged (all < 140 ms). The
  `find_stale_decisions` drop is a fixed false positive: the baseline flagged three existing docs
  files as `deleted_file` because the old commit replay created `files` rows for non-source paths
  that ingest then retired.

- After change 17 (head of the branch): lib 191, binary 2, fixture 1, integrity 16, lifecycle 16,
  offline-oracle 1, all green; clippy `-D warnings` and `--no-default-features` build pass.
  End to end over stdio MCP, fresh database, this repo at 4b882ce: 36 tools, every call
  succeeds. Response bytes against the baseline: `find_orphaned_code` 341 KB → 45 KB,
  `inspect_change` 40.2 → 34.5 KB, `find_stale_decisions` 3.3 → 0.9 KB, `focused_file_brief`
  7.0 → 4.8 KB, `verify_claims` 10.2 → 7.7 KB, `index_status` 2.4 → 1.6 KB, `query` unchanged
  (24.6 KB). Symbol ingest job 134 s → 29 s even on a heavily loaded machine; the wall-clock
  timings of this run are otherwise not comparable (unrelated reads were 5–10× slower and the
  release build took 7 min instead of 1.5). Quiet-machine figures are under change 5.

- Checkpoint after change 25: 254 tests green; clippy `-D warnings` clean; `svelte-check` 0
  errors; `--no-default-features` builds with three dead-code warnings. Rust sources under `src`
  35,432 → 33,747 lines (inline tests included); 36 tools (baseline 39).
  MCP over stdio, release build, this repo at 4b882ce, no embedding or LLM provider:

  | Call | Baseline | Now |
  |---|---|---|
  | query (three questions) | 24.6 KB | 9.6-11.9 KB |
  | inspect_change_against_decisions | 40.2 KB | 12.9 KB |
  | find_stale_decisions | 3.3 KB, ≤2 ms | 0.9 KB, 0.2 s (verifies now) |
  | verify_claims | 10.2 KB | 7.0 KB |
  | focused_file_brief | 7.0 KB | 4.8 KB |
  | find_orphaned_code → decision_coverage | 341 KB | 1.3 KB |

  Each question took one call. Expected ADR ranked first for "sqlite source of truth" and "can
  the agent write ADR files"; for "how are stale claims detected" the two expected ADRs came
  second and third behind one that mentions every word. Three questions are an observation, not
  a benchmark.
- Upgrade replay: database built and a constraint retracted with the 4b882ce binary, then synced
  with this one: 12 ADRs re-versioned, the retraction held on the re-extracted sentence, episode
  rows intact, second sync wrote nothing, no foreign-key violations.

- Simplified build integration (D49): 285 tests green; clippy `-D warnings` clean; `--no-default-features` three dead-code warnings. Build evidence in time (D47): 276 tests green; clippy clean. Build topology (D46): 270 tests green; clippy clean; manager builds; `--no-default-features`
  still three dead-code warnings; measurements in the build-topology proposal (not included in this tree), §5.
- Checkpoint after change D45: 261 tests green; clippy `-D warnings` clean;
  `--no-default-features` builds with three dead-code warnings; manager client type-checks and
  builds; 35 tools. Two databases built by the `dev` binary (this repository; 100 synthetic files)
  migrated through 0033, were re-synced as listed under *Rebuild required*, and audited `clean`
  in the ADR and symbol lanes.

## Build-data friction log

Checked after changes 1–4 against the prospective observations:

- *An observation remains historically valid but no longer applies to the working tree* —
  now expressible: commit observations (`commit_symbol_changes`) are immutable and timed by the
  commit, the working tree is a separate lane with belief time. A build invocation's outputs would
  be the same shape: rows keyed by the invocation, never closed, while "current" is answered by
  the latest invocation for a configuration. Friction: there is no general "observation" row;
  each lane has its own table. That is acceptable until a second observation kind (build) exists.
- *A verification routine establishes or contradicts a claim* — `evidence_verifications` already
  is an append-only per-anchor verification log; a test run could append to it with
  `edit_class`/`freshness` semantics only if anchors can point at a test result. Friction:
  `AnchorSource` is a closed enum (adr, source file, commit, PR, episode); a build/test source
  would be a new variant plus a verifier — no parallel subsystem needed.
- *A build target depends on another target* — would be a typed relation; the `graph_edges` view
  is where it joins traversal (a `build_target_deps` table projected as `depends_on`). Friction:
  node identity in the view is opaque text, so target ids must not collide with UUIDs of other
  kinds; `source_type`/`target_type` disambiguate.
- (after change 5) *A build observation replaces the previous one for the same input* — the
  symbol lane now has exactly this shape: an observation version per input (file content hash),
  closed when superseded, with everything derived from the set of current observations recomputed
  and reconciled by natural key. A build lane could reuse it directly: observation = (target,
  configuration, input hashes) → outputs/diagnostics; derived = dependency closure, affected
  targets. Friction: the reconcile routine is written per table (edges, imports, communities);
  a third derived table would justify extracting the key-diff into one helper, not before.
- (after change 6) *Changed inputs trigger a lane* — `sync_incremental` now maps changed paths
  to lanes by each lane's own eligibility rule (`adr_glob`, extractor registry). A build lane
  would add one rule (build files, or any path its last invocation declared as an input). Friction:
  the mapping is inline in `sync_incremental`; with a third lane it should become each lane's
  "is this path mine" predicate, not a growing if-chain.
- *A source file participates in multiple configurations* — files are identified by
  `(repo_id, path)` with one open row; a configuration dimension would be a separate relation
  (file × configuration), not a column. No friction found yet.
- (after changes 8–17) *An agent asks what a long-running verification found* — one `Job` model
  with `job_status`/`cancel_job` would carry a build or test run unchanged. Result lists now
  share a convention (`limit` plus complete counts), which diagnostics would need. Friction: jobs
  live in process memory, so a run's outcome is not itself an observation; a build lane must
  persist it. The per-repository writer lock covers a new lane for free.
- (after changes 8–17) *A symbol or target name is ambiguous* — `symbols_named` returns every
  match and tools report the alternatives; target names repeated across packages need the same
  rule. Friction: names are bare (no container or package qualification), which targets would
  need from the start.

- (after D46) *A source file participates in multiple configurations* and *a build target depends
  on another* are no longer hypothetical. Cargo: packages own a directory, so membership by
  directory sufficed and needed no per-file rows; configurations (features, profiles) change
  what is compiled inside files (`#[cfg]`), which `cargo metadata` does not say, and in this
  repository changed no file's membership at all (the default and `--no-default-features`
  library builds both read the same 72 source files). Bazel would need per-file rows, because
  membership there is declared per target and varies by configuration (see the proposal). The
  topology tables use package names as identity within a system and carry no configuration; that
  is the friction a second system or a configuration question must settle, not before.
- (after D46) *A lane that runs an external tool* needed three decisions the others did not: an
  explicit tool, not part of `sync_incremental`, because running `cargo` executes the repository's
  own Cargo configuration; a timeout and a refusal to download toolchains; and its own staleness
  check (manifest mtimes against the lane time), since the symbol lane's staleness scan does not
  see manifests.

## Open questions for the maintainer

- Is a 3.6 s no-op sync at 4,000 files acceptable for the hooks that call it? Skipping
  derivation when no file changed is the obvious reduction; it needs a record that the last run
  finished, which the `indexing` lane mark (D44) now gives.
- Verification rows accumulate without bound. Keep them all, or only changes of state?
