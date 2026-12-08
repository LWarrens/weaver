# ADR-0009: Offline integrity oracle checks incremental sync off the hot path

## Status

Accepted. Date: 2026-09-20.

## Context

`sync_incremental` (REQ-031) writes only what differs from the stored index,
which is fast but creates a correctness risk: incremental maintenance logic can
silently drift from what a full re-sync would produce, and nothing on the serving path would
catch it. Verifying correctness inline on every query would be too expensive (NFR-004) and is
the wrong place to catch a maintenance bug anyway - it needs to be caught in CI, not by an agent
mid-query.

## Decision

`verify_index_integrity` (NFR-004, hardened to run fully offline in commit `8eab64d` for
REQ-058) is an oracle adapted from CodeNib's output-equality check, deliberately excluded from
agent-facing tool routing. It runs a full `sync_adrs_from_git` and `ingest_symbols` into a
throwaway in-memory store from the same working tree, with no provider calls, and compares that
store's declared-fact projections against the live index: for ADRs, documents, supersession
edges, decision text, constraint text + polarity, decision-code links, temporal edges, and
ADR-anchored claims; for symbols, open symbols, call-graph edges, file imports, and routes. A
non-empty diff means `sync_incremental` (or a claim/anchor population path) has drifted from a
clean build. It is intended to run in CI on PRs that touch ingestion or storage.

The ADR and symbol lanes are audited: they are the lanes `sync_incremental` maintains
incrementally. The symbol lane is reported `not_audited` for a repo that was never
symbol-indexed. The commit lane has no incremental path (it is written only by explicit,
idempotent `sync_commits_from_git` / `sync_prs_from_git` runs), so there is no
incremental-versus-full divergence for the oracle to catch there and it is always `not_audited`.

## Consequences

- `verify_index_integrity`'s scratch rebuild must not depend on network, a running daemon, or
  any external provider - offline-only, so CI results are deterministic.
- `verify_index_integrity` must not be registered on any agent-facing hot path; it is O(full
  re-index) and is CI/manual-audit only.
- Any lane that `sync_incremental` maintains incrementally must be added to the declared-fact
  projection this oracle compares, or drift in that lane goes undetected.
- A divergence report from this oracle is a signal to fix `sync_incremental`'s incremental logic,
  not to suppress or widen the comparison to make the diff empty.
