# ADR-0011: Pull requests reconstructed from commit messages, GitHub-enrichable

## Status

Accepted. Date: 2026-09-05.

## Context

Linking pull requests to decisions (REQ-032) is valuable evidence, but requiring a GitHub API
token as a hard dependency would break weaver for any repo without one configured, and weaver
already treats external providers as optional (see [[0005-hybrid-retrieval-rrf]] for the same
pattern with embeddings). Merge and squash commit messages already carry enough signal
(`(#N)` suffixes, merge commit subjects) to reconstruct most PRs from git history alone.

## Decision

`sync_prs_from_git` (REQ-032, commit `a85fcf8`, surfaced further in `index_status`/`embed_all`/
graph snapshot in commit `c0ed6b5`) reconstructs pull requests from merge and squash commit
messages via `src/adapters/pr_refs.rs`, with `includes` PR→Commit and `refers_to` PR→Decision (formerly `evidences`, docs/REFACTOR.md D40)
temporal edges (see [[0007-typed-temporal-graph-edges]]). `src/github.rs` (`WEAVER_GITHUB_TOKEN`,
falling back to `GITHUB_TOKEN`) optionally enriches reconstructed PRs with real titles, bodies,
and reviews when a token is set. Without a token, PRs are still ingested from commit messages
alone.

## Consequences

- A squash commit subject ending in `(#N)` is accepted as a PR reference even though it could be
  an issue reference - this is a documented approximation (README "Rough edges / WIP"), not
  silently treated as certain. When GitHub enrichment is active the reference is verified: a
  number GitHub confirms is an issue is not ingested, and one it cannot confirm is kept and left
  `enrichment: git` (unverified). A merge-commit PR is never dropped on the API's say-so.
- `sync_prs_from_git` must not fail when no GitHub token is configured; enrichment is additive,
  not required.
- GitHub Enterprise support (`WEAVER_GITHUB_API_BASE`) must not change the reconstruction path -
  it only changes where enrichment calls go.
- If commit message conventions change in a way that breaks `(#N)` detection, PR reconstruction
  degrades gracefully to fewer PRs found, not to an ingestion failure.
