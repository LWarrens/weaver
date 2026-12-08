# ADR-0008: Controlled-write policy for LLM-derived facts

## Status

Accepted. Date: 2026-05-20.

## Context

weaver ingests LLM-extracted facts (episode extraction, candidate link
discovery). Left unconstrained, an LLM-derived observation could silently become an
"architectural decision" indistinguishable from a human-authored, ADR-backed one, corrupting the
one thing weaver promises: that every fact is traceable and honestly graded. Agents given a
write path will also take the path of least resistance unless the write surface actively
prevents shortcuts (`docs/INTERNALS.md` "Design Philosophy").

## Decision

Writes are controlled by explicit policy (`docs/INTERNALS.md` "Writes Are Controlled"): no
freeform memory, no vague entities, no duplicate decisions, no implicit acceptance of decisions,
no invented links without confidence scores. Concretely: Weaver does not synthesize
decisions (docs/REFACTOR.md D37; `synthesize_adr_leads` was removed, synthesis belongs to the
calling agent); `propose_links` (REQ-072, commit `39e350d`) proposes candidate links that stay
candidates and are never auto-promoted; `retract` (REQ-073, commit `58c480a`) is the sole
correction path for incorrect facts, implemented as a soft delete (closes `valid_to`) that
preserves history rather than deleting rows.

## Consequences

- No tool may write a `decisions` row directly from unreviewed LLM output.
- `propose_links` output must carry a confidence score and must never be auto-accepted into
  `temporal_edges` without a separate acceptance step.
- Correcting a wrong fact must go through `retract`, which closes `valid_to` and leaves the
  record as history (per [[0002-bitemporal-data-model]]) - never a hard delete.
- `unprovable` claims (see [[0003-claims-and-evidence-anchors]]) must never trigger `retract`
  automatically; disposition and retention are separate concerns (DISP separation).
