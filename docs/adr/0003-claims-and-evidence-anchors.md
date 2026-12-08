# ADR-0003: Claims decomposed into content-hashed evidence anchors

## Status

Accepted. Date: 2026-09-01.

## Context

Traceability in weaver used to stop at the record level: `evidence_refs` was a JSON array of
UUIDs pointing at other rows, not at the exact text that justified a fact, and `confidence` was
a single float conflating two unrelated things - how well a fact was grounded when recorded, and
whether the cited code still looked the way it did. A caller could not tell, for a given answer,
whether to trust it, re-read the code first, or treat it as unrecoverable. "ADR-0042 governs
this file" was returned with identical authority whether the cited function was untouched or
deleted last week. This design adopts two pieces of prior art: EA-Graph's content-hashed anchors
with evidence grade and freshness as independent axes, and CodeNib's per-view manifest and
offline output-equality check (see `docs/DESIGN-claims-and-freshness.md`).

## Decision

Decisions, constraints, and observed leads decompose into individually verifiable `claims`
(REQ-053), each with an `evidence_grade` on the lattice `unknown < partial < proven` - model
output never enters at `proven` without deterministic re-extraction. Each claim cites exact
source spans via `evidence_anchors` (REQ-054) under a canonical, alias-resolved identity
`(source_kind, source_uri, subpath)`, hashed at span granularity
(`content_hash = sha256(normalize_ws(anchored_text))`). Anchors are immutable; a changed citation
creates a new anchor. Implemented in `src/domain/claims.rs`, `src/domain/anchors.rs`,
`src/storage/sqlite/claims.rs` (migrations `0015_claims.sql`, `0016_evidence_anchors.sql`).

## Consequences

- `evidence_grade` and `freshness` must stay orthogonal: a claim can be `proven` and `stale`
  simultaneously (a correctly-parsed ADR constraint whose governed function was since deleted).
- A claim's anchors must never be mutated once written; re-verification appends to
  `evidence_verifications` instead (see [[0004-strict-mode-refusal-over-stale-answers]]).
- `sync_adrs_from_git` and `record_observation` must populate `claims` for every decision
  and constraint they store; model observations stored by the former lead synthesis carry one `observation` claim each
  (the tool was removed, docs/REFACTOR.md D37).
- A claim with zero anchors is valid and must be reported `unprovable` with reason `no anchors`,
  never silently dropped.
- `evidence_spans` (the prior unpopulated table) is dropped once claims/anchors take over
  (migration `0019`).
