# ADR-0006: ADRs are evidence, not memory

## Status

Accepted.

## Context

It would be simpler to treat `docs/adr/*.md` files as weaver's memory directly - read them at
query time, keep a `status` string per file, done. But ADR markdown drifts from reality (a file
says "Accepted" long after a later, unwritten decision superseded it), and a flat status field
cannot express supersession chains or let weaver reconcile an ADR against git and episode
evidence that might disagree with it (REQ-010, REQ-064).

## Decision

weaver reads `docs/adr/*.md` as human-facing evidence for accepted decisions; the decisions
themselves live in the database (`decisions`, `adr_documents`), so
`accepted` and `superseded` never collapse into one flat field on the markdown file. Sourced
facts reconcile with fixed precedence when they disagree (`docs/INTERNALS.md` "Reconciliation"):
git wins for repository state, ADR markdown wins for accepted decisions, `accepted` outranks
`proposed`, and `superseded`/`deprecated` never counts as current guidance. `sync_adrs_from_git`
performs the ingest; `adr_lineage` exposes the supersession chain.

## Consequences

- weaver must never collapse ADR status into a flat field without a supersession relation - this
  is an explicit non-goal in `docs/INTERNALS.md`.
- weaver is not a replacement for ADR files; humans keep authoring `docs/adr/*.md`, and
  `generate_adr_draft` / `generate_adr_patch` return drafts and patches rather than writing to
  the repo (see [[0012-mcp-tool-boundary-layering]]).
- Supersession is a relation stated by the documents: the newer ADR's "Supersedes ADR-N" or the
  older ADR's "Superseded by ADR-N" (either suffices). It is derived on read from the current ADR
  rows (`domain::entities::supersession_pairs`), so `adr_lineage` can reconstruct the chain, and it
  never closes the superseded ADR: superseded is a status, not a retraction.

## Amendment (refactor, docs/REFACTOR.md D2)

The original consequence required a `supersession_edges` row per supersession. That table keyed
the relation by ADR *version* UUIDs, so every ADR re-sync left it pointing at closed versions, and
supersession also closed the superseded ADR's row, which made the next sync re-insert it. The table
is gone; the relation is derived from the document statements that were already stored.
- Every tool that returns decisions reports one whose ADR is superseded as `status: "superseded"`
  with `superseded_by`, whatever its own status line says, and change inspection does not enforce
  superseded, deprecated or rejected decisions. A proposed or rejected ADR supersedes nothing.
- When ADR markdown and git history disagree about repository state, git wins; when they
  disagree about whether a decision is accepted, the ADR markdown wins.
