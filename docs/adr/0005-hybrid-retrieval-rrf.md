# ADR-0005: Hybrid retrieval via Reciprocal Rank Fusion

## Status

Accepted. Date: 2026-05-06.

## Context

No single retrieval strategy covers weaver's query needs. Keyword search (SQLite FTS) finds
exact terms but misses paraphrases; semantic search (embeddings) finds conceptually related
decisions but requires an external embedding provider that may not be configured; graph
expansion (BFS over typed temporal edges) finds structurally connected facts a text query would
never surface, but only from a starting point. Requiring all three to be present would make
`query` unusable in the common case where no embedding provider is configured (REQ-050).

## Decision

`query` fans a text query out to three retrievers - keyword FTS, semantic embeddings, and graph
BFS over typed temporal edges - and merges their results with Reciprocal Rank Fusion (RRF). The
semantic and graph retrievers are optional and degrade gracefully: with no embedding provider
configured, `query` runs keyword + graph retrieval only, and episodes are still stored without
extraction. Implemented via `src/embeddings.rs` (`EmbeddingProvider` trait), `mcp__weaver__embed_all`
for backfill, and the fusion logic in the `query` tool path. Full retrieval provenance is
returned by the same tool with `explain: true`.

Amended (docs/REFACTOR.md D35): RRF merges the keyword and semantic ranks, the two judgments of
relevance to the query. Graph expansion starts from those results, so it adds no weight to them;
the few decisions only it reached follow the matches, and the response names them.

## Consequences

- `query` must not hard-fail when `WEAVER_EMBEDDING_PROVIDER` is unset - it must fall back to
  keyword + graph only.
- Adding a fourth retriever must go through RRF fusion, not a bespoke weighting scheme, to keep
  the merge strategy consistent.
- `embedding` lane absence must be reflected in the lane manifest (`index_status`) so a `strict`
  query that needs `semantic_query` capability can error explicitly rather than silently skip.
- Retrieval provenance (which retriever surfaced which result, at what rank) must remain
  queryable via `query(explain: true)` for debugging fused rankings.
