# ADR-0004: Strict-mode refusal instead of stale answers

## Status

Accepted. Date: 2026-09-20.

## Context

Before per-claim freshness existed, a retrieval tool had no way to say "this specific answer
relies on evidence that has drifted" - it would either return a stale answer with unwarranted
confidence, or fall back to a single repo-wide staleness heuristic that could not say which
decision was affected or why. For a tool like `inspect_change_against_decisions`, which an agent
consults right before editing code, a wrong "no constraints apply" answer is worse than an
explicit failure, because it directly causes a bad merge.

## Decision

Every claim resolves to a disposition of `unaffected`, `affected`, or `unprovable` (REQ-058),
computed from its anchors' freshness plus whether replacement content is available.
`unprovable` is terminal, not a low confidence score. Retrieval tools accept a `verify` param
(`fresh` default / `skip` / `strict`; amended: a `cached` mode keyed on HEAD reported uncommitted edits as unaffected and was removed, docs/REFACTOR.md D28); in `strict` mode, if any claim on the returned
path is `affected` or `unprovable`, the tool must refuse and return a structured
`RebuildObligation` (drifted anchor ids plus the exact ingest command to run) instead of a
possibly-wrong answer. `inspect_change_against_decisions` defaults to `strict`; other retrieval
tools default to `fresh` and only annotate. `src/tools/freshness.rs` assembles the manifest and
builds the refusal; `src/tools/verify_index_integrity.rs` (REQ-058, hardened in commit
`8eab64d` to run its scratch rebuild fully offline) provides the off-hot-path correctness check
that this refusal path depends on being trustworthy.

## Consequences

- Non-strict modes must never refuse; they only annotate the response with the freshness
  manifest.
- A `strict` refusal must name the exact drifted anchors and the runnable command to fix them
  (`sync_incremental`, `sync_adrs_from_git`, or `sync_commits_from_git`), never a generic error.
- `verify_index_integrity`'s scratch rebuild must not depend on network or daemon state - it
  runs fully offline so CI can trust its divergence report without flakiness from live services.
- Changing the strict-default tool set is an architectural decision, not a per-call preference -
  today it is `inspect_change_against_decisions` only, deliberately not `query`.
