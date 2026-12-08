# ADR-0007: Typed temporal graph edges over ad-hoc joins

## Status

Accepted. Date: 2026-08-30.

## Context

Architectural relationships - an ADR defining a decision, a decision imposing a constraint, a
commit evidencing a decision - could be modeled as ad-hoc foreign-key joins between existing
tables, growing a new join path for each new relationship the tools need. That approach loses
the ability to reason generically about "what connects to what" (needed by `impact_of` and
`query`'s graph expansion) and cannot attach per-relationship temporal validity or confidence.

## Decision

Architectural knowledge is stored in SQLite tables with a fixed vocabulary of node types (`ADR`,
`Decision`, `Constraint`, `Repository`, `Commit`, `PR`, `File`, `Symbol`, `Module`, `Service`,
`Episode`) and edge types (`defines`, `imposes`, `applies_to`, `evidences`, `modifies`,
`affects`, `supersedes`, `mentions`, `conflicts_with`, `supports`, `depends_on`) recorded in
`temporal_edges`. Every edge, like every entity, carries `valid_from`, `valid_to`, `ingested_at`,
`confidence`, and `evidence_refs` (see [[0002-bitemporal-data-model]]). `temporal_edges` is
populated by ADR sync, episode ingestion (`defines`/`imposes`), `sync_commits_from_git`
(`evidences` Commit→Decision), and `sync_prs_from_git` (`evidences` PR→Decision, `includes`
PR→Commit). `symbol_edges` holds finer-grained symbol-level edges (`CALLS`, `IMPORTS`,
`contains`) from `ingest_symbols`, kept separate because symbol graph views keep file paths as
symbol metadata rather than organizing symbols through synthetic file-to-symbol containment
edges.

## Consequences

- A new relationship type must be added to the fixed edge vocabulary in `docs/INTERNALS.md`
  before any tool emits it - edges are not free-form strings.
- `impact_of` and `query`'s graph expansion must traverse only `temporal_edges` (and
  `symbol_edges` for symbol-level traversal), never a bespoke join, so the traversal semantics
  stay uniform across tools.
- Every edge write must include a confidence score; inferred (non-deterministic) edges must
  never be written without one.
- `symbol_edges` and `temporal_edges` must stay separate: file/module/service-level architecture
  edges do not belong in the symbol-level table, and vice versa.

## Amendment (refactor, docs/REFACTOR.md D40)

The commit/PR→Decision edge is named `refers_to`, not `evidences`: it records that one names or
resembles the other, which is no evidence that the decision holds.

## Amendment (refactor, docs/REFACTOR.md D5)

Edges were stored twice when a relation already had a typed home: `defines` duplicated
`decisions.adr_id`, `imposes` duplicated `constraints.decision_id`, `evidences` duplicated
`decision_git_links`, `includes` duplicated `pull_requests.merge_sha`. The copies drifted (different
times, different closing rules). Each relation is now stored once, and the uniform traversal
surface this ADR asks for is the `graph_edges` SQL view (migration 0024), which projects
`temporal_edges` plus those typed relations into one vocabulary with validity and confidence.
`temporal_edges` stores only relations with no other home (`applies_to`, `depends_on`,
`conflicts_with`, `supports`, `mentions`, extracted facts). Traversal reads `graph_edges`, never
the underlying tables.
