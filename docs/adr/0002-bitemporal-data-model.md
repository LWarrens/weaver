# ADR-0002: Bitemporal data model for every fact

## Status

Accepted.

## Context

An architectural fact has two independent timelines: when it was true in the architecture, and
when weaver's own index learned about it. Collapsing these into a single "current state" table
loses the ability to answer "what did we believe governed this file last quarter" or to
distinguish a decision that was superseded from one that was simply re-ingested. weaver also
never wants an ingest run to silently destroy a prior fact it turns out to have been wrong to
remove.

## Decision

Every meaningful entity (`decisions`, `constraints`, `temporal_edges`, `claims`, and related
tables) carries `valid_from` / `valid_to` (when the fact was true in the architecture),
`ingested_at` (when weaver learned it), and `source_time` (when the source artifact was
authored or committed) per `docs/INTERNALS.md` "Temporal Model". Historical facts must never be
destructively overwritten. When a fact is superseded, its `valid_to` is set and the old record
is preserved; a new record is created rather than the old one being mutated in place.

## Consequences

- `valid_at` queries use the bitemporal model, not "latest wins" - a query pinned to a past
  timestamp must return what was true then, not the current row.
- Supersession (ADRs, claims, decisions) must always close `valid_to` on the superseded record
  before or atomically with creating the superseding one; deleting a row instead of closing it
  is a bug.
- This model is the load-bearing precondition for [[0003-claims-and-evidence-anchors]], which
  depends on old claims and anchors staying queryable as history even after a decision is
  superseded or retracted.
- Storage cost grows monotonically with history; weaver accepts this over the alternative of
  losing auditability.

## Amendment (docs/REFACTOR.md I1, D41)

`valid_from` / `valid_to` mean belief time only: when weaver held the row. When a decision took
effect is `effective_from` (or the source's own date), and when a source says something happened
is `source_time` / `occurred_at`. "True in the architecture" is not a column, and `valid_at` asks
what weaver believed.
