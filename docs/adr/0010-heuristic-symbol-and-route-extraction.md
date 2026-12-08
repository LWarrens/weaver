# ADR-0010: Heuristic tree-sitter extraction, not full name resolution

## Status

Accepted. Date: 2026-09-05.

## Context

Building a full semantic name resolver per supported language (Rust, TS/JS, Python, Go, Java,
C/C++, C#, Ruby) to get exact call-graph and route edges would be a multi-language type-checker
effort disproportionate to weaver's job of connecting code to governing decisions, not proving
program correctness. A resolver-free, tree-sitter-pattern-matching approach ships symbol,
call-graph, and route extraction across all target languages at once, at the cost of some edges
being heuristic guesses rather than certainties (REQ-020, REQ-022).

## Decision

Symbol extraction uses tree-sitter (`src/adapters/registry.rs`, `src/adapters/symbols.rs`).
Call-graph and route edges are heuristic AST pattern matching, not full name resolution
(`src/adapters/edges.rs`, rewritten for scoped per-file import tables in commit `e4bdfbf`;
route extraction rewritten on tree-sitter with Spring MVC and Go support added in commit
`f01f5c0`). Because these are heuristics, every call-graph and route edge carries an explicit
confidence score rather than being asserted as certain. Supported route frameworks: Express
(JS/TS), FastAPI and Flask (Python), Actix-web (Rust), Spring MVC (Java), and net/http, Gin, and
chi (Go).

## Consequences

- A confidence score does not make a guess traversable: a reference that does not settle on one
  symbol is not walked, and is reported with its candidates (docs/REFACTOR.md D42).

- Call-graph and route edges must always carry a confidence score; no tool may present them with
  the same certainty as a deterministic ADR-parsed fact.
- This scope limit is documented as a known rough edge (README "Rough edges / WIP"), not hidden
  from callers - `trace_call_path` and route-lookup results must expose confidence, not silently
  round it away.
- Adding a new language or route framework means adding tree-sitter pattern rules, not a
  resolver; weaver does not take on full semantic analysis as a goal.
- `find_decisions_for_code`'s module/service resolution similarly leans on entity-name matching
  with a path-segment fallback, and must flag matches that came only from that fallback.
