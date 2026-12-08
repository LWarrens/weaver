# ADR-0012: MCP tool-boundary layering, and weaver never writes to the target repo

## Status

Accepted.

## Context

weaver exposes 36 MCP tools (REQ-090) spanning ingestion, querying, verification, history,
authoring, and curation. Without an organizing boundary, tools accumulate ad-hoc responsibility
- an "authoring" tool could easily drift into writing files back into the user's repository,
which would make weaver an autonomous editor rather than the "architectural control plane" it's
meant to be (README "This is not a chatbot"), and would put an unreviewed LLM write path
directly into someone's source tree.

## Decision

Tools are grouped into six layers (README "Tools"): **Ingest** (`sync_adrs_from_git`,
`ingest_symbols`, `sync_commits_from_git`, `sync_prs_from_git`, `sync_incremental`,
`record_observation`, `embed_all`), **Ask** (`query`, `find_decisions_for_code`,
`get_architecture`, `focused_file_brief`, `trace_call_path`, `impact_of`),
**Verify** (`inspect_change_against_decisions`, `verify_claims`, `verify_index_integrity`,
`find_stale_decisions`, `check_consistency`, `index_status`, `validate_adr`), **History**
(`trace_symbol_history`, `adr_lineage`, `diff_architecture`), **Author** (`generate_adr_draft`,
`generate_adr_patch`), and **Curate** (`propose_links`, `retract`,
`decision_coverage`, `list_repos`, `delete_repo`). `generate_adr_draft` and `generate_adr_patch`
(REQ-012) support ADR authoring without directly modifying files: they return generated text and
patches to the caller, never write to the target repository.

## Consequences

- No tool in the Author layer, or any layer, may write to a file inside the repo weaver is
  indexing - this is an explicit non-goal (README "weaver does not: modify your repository").
- A new tool must be placed in exactly one layer based on its role (ingest data in, answer a
  question, verify freshness, reconstruct history, produce authoring output, or curate existing
  facts) - a tool needing two layers' responsibilities should be split.
- `docs/TOOLS.md` is the authoritative contract surface for every tool's request/response shape;
  this ADR governs grouping and the no-repo-write boundary, not per-tool schemas.
- `get_graph_schema`, `get_graph_snapshot`, and `reload_daemon` sit outside the six domain
  layers as schema/ops utilities, not miscellaneous catch-alls.
