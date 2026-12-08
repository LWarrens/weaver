# Boundary probe of the D51 `source_check` (binary at 006ed24; deterministic, no agents)

A scratch repository with `src/main.rs` and `docs/notes.md`; episodes recorded through `record_decision_episode`
with a relative `source_uri`; `docs/notes.md` then edited; `query` asked for each episode's distinctive words.

| episode | what it is | `source_check.state` | correct answer |
| --- | --- | --- | --- |
| "We discussed src/main.rs in review: the entry point should stay empty..." (`src/main.rs`) | an observation *about* a file | `changed` | not a copy: no claim about the file applies |
| "On 2026-12-01 docs/notes.md said: the capture was partial..." (`docs/notes.md`) | a historical quotation | `changed` | correct as history; "changed" reads as "wrong" |
| "Excluding on build evidence was rejected." (`docs/notes.md`), file now: "...rejected. Reconsidered: allowed with a qualifier." | an exact copy of a sentence whose meaning the file reversed | `unchanged` | no longer applies |

First two are false alarms, the third a false assurance. Reproduce: record the three episodes, rewrite the file, query.
