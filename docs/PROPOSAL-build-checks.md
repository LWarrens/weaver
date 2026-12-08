# Proposal: recorded check runs (first build-data integration)

Status: **deferred, reordered.** Build topology comes first (the build-topology proposal (not included in this tree), implemented); this proposal is kept for its ideas, with one correction: matching input hashes establishes equivalence of the recorded inputs, not of the execution environment, so a recorded outcome must travel with its environment and never stand for compliance (§7 there). Grounded in the code at the [refactor checkpoint](CHECKPOINT.md).

## The question

> This ADR says a constraint is checked by a particular test. Did that test pass **on the code as
> it is now**, in **which build configuration**, and if that is no longer known, **which input
> changed**?

Weaver cannot answer it. `verify_claims` reporting `unaffected` means the cited sources are
unchanged, never that code complies (D40). Inspection lists constraints that *may* bear on a
change and executes nothing. The symbol lane indexes every file and knows nothing of feature
flags.

This repository has the case: D42 ("an unsettled name is not walked") is held by
`tests/symbol_contracts.rs`. CI tests the default features and only *builds*
`--no-default-features`, so nothing states whether that rule was ever checked there.

## Sources considered

| Source | What it offers | What it would test in Weaver | Verdict |
|---|---|---|---|
| **Cargo artifacts, dep-info and test results** | per target: features, profile, the files compiled in; per test: outcome | observations that cannot be rebuilt, configurations, invalidation by inputs, the line between a reference and evidence | **chosen** |
| `cargo metadata` | package and target dependency graph | graph traversal only; this repository is one package; useful answers need a dependency-rule language | later |
| Compiler diagnostics (`--message-format=json`) | findings with spans | mostly storage and display; findings are about code, not about claims | later |
| `compile_commands.json` | per-file C/C++ configurations | configurations well, but no outcomes; no C codebase here to check against | later |
| Coverage (`llvm-cov`) | exact lines a test ran | finer invalidation, at high run cost; does not itself say pass or fail | refinement |
| CI provider API | outcomes of remote runs | outcomes without their inputs, plus network and auth | no |

Reading dependency graphs would be easier. It would not exercise the parts of the model most
likely to be wrong.

Checked on this repository: `cargo test --no-run --message-format=json` names each target with
its 33 enabled features and its executable; the library's dep-info file lists 108 inputs,
including all 33 migrations, and the environment variables it read. A test target's dep-info
lists only its own sources, so its inputs are the union over the path packages it links.

## Slice

**1. A human declares the check, in the ADR.** In a constraint's own text:

```
- An unsettled name must not be walked. (check: weaver test symbol_contracts::an_ambiguous_call_is_not_walked_at_any_confidence_and_names_its_candidates)
```

The binding is versioned with the ADR like the constraint itself, so no identity across versions
is needed. Weaver never infers a binding from names or words.

**2. A collector outside Weaver runs the check.** A script (`scripts/weaver-observe`) hashes the
inputs, builds with JSON messages, runs the test binaries, reads dep-info, hashes again, and
writes one bundle. If a hash changed during the run, the bundle says so and is refused. Weaver
executes nothing from a repository.

**3. One write tool, `record_check_run(repo_path, bundle)`.** Three append-only tables, written in
one transaction under the repository writer lock:

- `check_runs`: commit, dirty flag, target triple, profile, features, toolchain, started,
  finished, ingested, bundle hash (the same bundle twice writes nothing);
- `check_results`: run, package, target kind and name, test name, `passed | failed | ignored`;
- `check_inputs`: run, target, repo-relative path, content hash.

A configuration is the string (triple, profile, sorted features). No configuration entity, no
provider interface: one adapter that reads one bundle format.

**4. Standing is computed at read time, per configuration**, from the latest run containing the
test, against the working tree:

| standing | meaning |
|---|---|
| `passed_on_current_inputs` / `failed_on_current_inputs` | every recorded input hashes as it did |
| `inputs_changed` | lists them; the old outcome is shown as history |
| `not_run` | declared, never recorded |
| `not_in_build` | recorded runs of that target do not contain the test |

No result says "satisfied". A passing check on current inputs is a fact about that check.

**5. Two existing tools carry it.** `verify_claims` adds `checks` to a constraint claim that
declares one. `inspect_change_against_decisions` adds the declared checks that have a changed file
among their inputs and no current outcome: the list of what to run.

## What it should teach, and what would refute the design

- *Existing evidence cannot hold this.* Expectation: inputs do not fit `evidence_anchors`, which
  are spans cited by one claim and re-verified one row per `HEAD`; at 108 inputs per claim that
  multiplies the rows already seen to accumulate. If anchors turn out to express it without that,
  drop `check_inputs`.
- *Standing is computable from stored rows and the tree.* If answering needs a re-run of Cargo to
  learn the input set (a new file that would now be compiled in, say a new `mod`, changes an
  existing input; a build script reading a directory may not), the freshness model does not extend
  and the standing must be weaker than proposed.
- *Dep-info is a lower bound.* Files a test reads at run time (fixtures, ADR markdown) do not
  appear. Standing therefore speaks of recorded inputs; the bundle may name extra ones. If
  most checks here need them, dep-info is the wrong source.
- *Non-rebuildable lanes generalise.* `delete_repo` must count runs as it counts episodes, and
  `retract` must accept a run. If that needs a second parallel ownership scheme, the episode rule
  was too specific.

## Acceptance

Contract tests, on a fixture crate with two features:

1. A recorded pass reads as `passed_on_current_inputs`; editing a compiled source makes it
   `inputs_changed` naming that file; restoring the content restores it.
2. Editing a file outside the input set changes nothing.
3. A pass in one configuration says nothing about another.
4. A test compiled out by a feature is `not_in_build` there, not passed.
5. A bundle whose inputs moved during the run is refused.
6. A commit message or episode naming the test changes no standing.
7. Retracting a run restores the previous standing; `delete_repo` refuses to drop runs silently.

Then the real use: record default and `--no-default-features` runs of this repository, declare
the D42 check, and ask the question.

## Out of scope

Running builds from Weaver, scheduling, CI integration, diagnostics, coverage, non-Cargo systems,
a general evidence-provider or workflow abstraction, and any inference that a test checks a
constraint.

## Risks

Stable `cargo test` reports outcomes only as text, so the collector parses it; that parser is the
fragile part. Reading standing hashes each recorded input (hundreds of files), a cost to measure
against the existing verification times before extending it further.
