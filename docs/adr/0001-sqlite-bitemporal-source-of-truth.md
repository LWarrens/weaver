# ADR-0001: SQLite as the sole bitemporal source of truth

## Status

Accepted.

## Context

weaver reconciles three disconnected truths about a codebase - code, git history, and ADRs -
into one queryable store. It needs a storage engine that ships as a single file (no external
service to stand up for a local MVP), supports transactional writes from one process, and can
hold every fact (decisions, constraints, symbols, commits, claims, evidence anchors) with full
history rather than overwriting rows in place.

## Decision

SQLite via `sqlx::SqlitePool`, single-writer, is the sole source of truth. All derived query
surfaces - the retrieval graph (`temporal_edges`, `symbol_edges`), the embedding index, the FTS
index - are built from SQLite rows, never treated as independently authoritative. The storage
layer is abstracted behind `src/storage/mod.rs` so SQLite could later be replaced by Postgres
without changing tool logic in `src/tools/`.

## Consequences

- `src/storage/sqlite/mod.rs` owns migrations (`migrations/0001...0021`, append-only) and all
  connection/row-conversion logic; no other module opens a raw connection.
- Every retrieval tool must resolve its answer, including graph expansion and semantic search,
  back to rows in SQLite - vector similarity and graph traversal are never treated as truth on
  their own (see [[0007-typed-temporal-graph-edges]]).
- One writable connection per process and a per-repository file lock serialize writers, across
  processes too; read tools take a read snapshot and do not wait for them (docs/REFACTOR.md D21,
  D44). This is a local tool, not a general-purpose deployment target.
- A future Postgres migration must preserve the storage-trait boundary in `src/storage/mod.rs`
  rather than leaking SQL dialect into tool code.
