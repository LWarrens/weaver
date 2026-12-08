use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use chrono::Utc;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::domain::entities::{DecisionSummary, TemporalContext};
use crate::error::Error;
use crate::storage::sqlite::symbol_files;
use crate::storage::SqliteStore;
use crate::tools::trace_call_path::TraceDirection;

// ---------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InspectChangeParams {
    /// Absolute path to the repository root.
    pub repo_path: String,
    /// Paths of changed files, relative to the repository root.
    pub files: Vec<String>,
    /// Optional human-readable summary of the change. Summary terms are checked
    /// against active constraints alongside file path terms.
    #[serde(default)]
    pub change_summary: Option<String>,
    /// Optional symbol names touched by the change. Their containing files will
    /// also be checked against constraints.
    #[serde(default)]
    pub symbols: Vec<String>,
    /// ISO-8601 timestamp to query as-of. Defaults to current time.
    #[serde(default)]
    pub valid_at: Option<String>,
    /// Freshness verification mode for the evidence behind the flagged
    /// decisions. Defaults to `strict`: if a decision on the path has drifted
    /// evidence, the tool refuses with a rebuild obligation rather than letting
    /// a change land against a decision it can no longer prove.
    #[serde(default)]
    pub verify: Option<String>,
    /// Maximum constraints to list per call, strongest basis first. Default 20; raise it to take more
    /// at once, or page with `offset`.
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Constraints to skip, for paging: pass the previous result's `next_offset`. Default 0.
    #[serde(default)]
    pub offset: usize,
    /// Return full decision text. Defaults to false: a 280-char snippet.
    #[serde(default)]
    pub include_full_text: bool,
}

fn default_limit() -> usize {
    20
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct InspectChangeResult {
    /// Constraints that may bear on the change. None is an established
    /// violation: the change itself is not analysed.
    pub constraints_to_check: Vec<ConstraintToCheck>,
    /// Number of such constraints before `limit` and `offset`.
    pub total_constraints: usize,
    /// True when constraints remain beyond this window; `next_offset` is where the next call starts.
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    /// Decisions behind the listed constraints, plus those naming a file in scope.
    pub relevant_decisions: Vec<DecisionSummary>,
    /// What the recorded build graph says the change reaches. Absent when none
    /// is recorded (`sync_build_graph`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<BuildSection>,
    /// The targets of a captured Bazel query that contain a changed file, and
    /// what depends on them within the capture (`sync_bazel_capture`). Labels
    /// are Bazel's; this is not the Cargo `build` section.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bazel: Option<crate::storage::sqlite::BazelImpact>,
    /// Freshness of the evidence behind the flagged decisions. `None` when
    /// `verify: skip` or nothing was flagged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freshness: Option<crate::domain::entities::FreshnessManifest>,
    /// Present when `verify: strict` (the default) found drifted evidence on a
    /// flagged decision — act on the rebuild obligation before trusting the
    /// violation check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<crate::domain::entities::RebuildObligation>,
    pub warnings: Vec<String>,
    pub temporal_context: TemporalContext,
}

/// The packages a change reaches through the build's declared dependencies.
/// Tests that might be affected, not tests that are: nothing was run.
#[derive(Debug, Serialize)]
pub struct BuildSection {
    /// Packages owning a changed file first, then those that depend on them.
    pub packages: Vec<crate::storage::sqlite::AffectedPackage>,
    pub total_packages: usize,
    /// Changed files no recorded package claims (docs, scripts, fixtures,
    /// non-Rust sources): the build graph says nothing about them.
    pub unattributed: Vec<String>,
    /// Symbol relationships of the changed files that directories place in two
    /// packages with no dependency path recorded between them: marked, and
    /// still walked.
    pub relationships: crate::storage::sqlite::BuildRelationships,
}

const BUILD_PACKAGES_SHOWN: usize = 20;

async fn build_section(
    store: &Arc<SqliteStore>,
    repo_id: uuid::Uuid,
    repo_path: &std::path::Path,
    changed: &[String],
    warnings: &mut Vec<String>,
) -> Result<Option<BuildSection>, Error> {
    let recorded = store.recorded_packages(repo_id).await?;
    if recorded.is_empty() {
        if repo_path.join("Cargo.toml").is_file() {
            warnings.push("no build graph is recorded for this Cargo workspace: run sync_build_graph to learn which packages and tests the change reaches".to_string());
        }
        return Ok(None);
    }
    // Inputs the topology was read from (member and workspace manifests, lock
    // file, cargo configuration, toolchain file): compared by content, not time.
    let drifted: Vec<String> = store
        .build_recorded_hashes(repo_id)
        .await?
        .into_iter()
        .filter(|(path, hash)| {
            std::fs::read_to_string(repo_path.join(path))
                .map(|c| crate::tools::ingest_symbols::sha256_hex(&c) != *hash)
                .unwrap_or(true)
        })
        .map(|(path, _)| path)
        .collect();
    if !drifted.is_empty() {
        warnings.push(format!(
            "{} file(s) the build topology was read from differ on disk from what was recorded ({}): the recorded topology may no longer apply: run sync_build_graph",
            drifted.len(),
            drifted.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    let impact = store.build_impact(repo_id, changed).await?;
    let total_packages = impact.packages.len();
    let mut packages = impact.packages;
    packages.truncate(BUILD_PACKAGES_SHOWN);
    let mut unattributed = impact.unattributed;
    unattributed.truncate(10);
    let relationships = store.build_relationships(repo_id, changed).await?;
    Ok(Some(BuildSection { packages, total_packages, unattributed, relationships }))
}

#[derive(Debug, Serialize)]
pub struct ConstraintToCheck {
    pub decision_id: String,
    pub adr_id: String,
    /// Authority of the decision: its ADR status, or `episode`.
    pub status: String,
    pub constraint: String,
    /// Why it is listed.
    pub basis: Basis,
    /// The files the basis refers to.
    pub files: Vec<String>,
    /// Words the constraint shares with a changed path or the summary.
    pub matched_terms: Vec<String>,
    pub matched_summary: bool,
}

/// How a constraint was connected to the change, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    /// The decision names a changed file.
    NamesChangedFile,
    /// The decision names a file that calls into a changed file.
    NamesCaller,
    /// Only shared words. A reason to read it, nothing more.
    SharedWords,
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub async fn run(
    store: &Arc<SqliteStore>,
    params: InspectChangeParams,
) -> Result<InspectChangeResult, Error> {
    let now = Utc::now().to_rfc3339();

    // --- Validation ---------------------------------------------------------
    if params.files.is_empty() && params.symbols.is_empty() {
        return Err(Error::InvalidInput {
            field: "files",
            reason: "at least one file or symbol must be provided".to_string(),
        });
    }

    let repo_path = dunce::canonicalize(&params.repo_path)
        .map_err(|_| Error::InvalidInput {
            field: "repo_path",
            reason: format!(
                "path does not exist or is not accessible: {}",
                params.repo_path
            ),
        })?;

    let repo_path_str = repo_path.to_str().ok_or_else(|| Error::InvalidInput {
        field: "repo_path",
        reason: "path contains non-UTF-8 characters".to_string(),
    })?;

    if let Some(ref ts) = params.valid_at {
        chrono::DateTime::parse_from_rfc3339(ts).map_err(|_| Error::InvalidInput {
            field: "valid_at",
            reason: format!("not a valid ISO-8601 timestamp: {}", ts),
        })?;
    }

    let valid_at = params.valid_at.as_deref();
    let repo = store.find_repository(repo_path_str).await?;

    let mut warnings: Vec<String> = vec![];

    // --- Build the full set of changed files --------------------------------
    // Start with explicitly listed files, then expand via symbol lookup.
    let mut changed_files: Vec<String> =
        params.files.iter().map(|f| f.replace('\\', "/")).collect();

    for symbol in &params.symbols {
        let defining = symbol_files(&store.symbols_named(repo.id, symbol, valid_at).await?);
        if defining.is_empty() {
            warnings.push(format!(
                "symbol '{}' not found in symbol index — run ingest_symbols first",
                symbol
            ));
        }
        for f in defining {
            if !changed_files.contains(&f) {
                changed_files.push(f);
            }
        }
    }

    // --- Callers, up to 3 hops ----------------------------------------------
    let mut callers: Vec<String> = Vec::new();
    if store.has_symbol_edges(repo.id).await? {
        let mut frontier = changed_files.clone();
        for _ in 0..3 {
            let found = store
                .find_one_hop_caller_files(repo.id, &frontier, valid_at)
                .await?;
            // The next hop starts from the files this hop added, not all so far.
            frontier.clear();
            for f in found {
                if !changed_files.contains(&f) && !callers.contains(&f) {
                    callers.push(f.clone());
                    frontier.push(f);
                }
            }
            if frontier.is_empty() {
                break;
            }
        }
    }

    warnings.extend(crate::tools::freshness::graph_behind_warning(store, repo.id).await?);
    let build = build_section(store, repo.id, &repo_path, &changed_files, &mut warnings).await?;
    let bazel = store.bazel_impact(repo.id, &changed_files).await?;

    // A caller the walk could not settle is named, not silently left out.
    let at = valid_at.unwrap_or(&now);
    let mut own = Vec::new();
    for file in &changed_files {
        own.extend(
            store
                .symbol_ids_in_file(repo.id, file, at)
                .await?,
        );
    }
    let mut possible: BTreeSet<String> = store
        .unsettled_relations(repo.id, &own, &TraceDirection::Inbound, at)
        .await?
        .into_iter()
        .filter(|u| u.edge_type == "calls")
        .flat_map(|u| u.callers.into_iter().map(|s| s.file))
        .collect();
    possible.retain(|f| !changed_files.contains(f) && !callers.contains(f));
    if !possible.is_empty() {
        const SHOWN: usize = 10;
        warnings.push(format!(
            "{} other file(s) may call into the change through names that did not resolve to one symbol, and were not walked: {}{}",
            possible.len(),
            possible.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", "),
            if possible.len() > SHOWN { ", …" } else { "" }
        ));
    }

    // --- Load ALL active decisions for this repo ----------------------------
    // Constraint violation detection compares every active constraint against
    // the changed file paths via keyword overlap — not only decisions that have
    // explicit file links. This matches the intent from the TypeScript prototype.
    let all_decisions = store.list_all_decisions(repo.id, valid_at).await?;

    if all_decisions.is_empty() {
        warnings.push(
            "no decisions found for this repository; sync ADRs first with sync_adrs_from_git"
            .to_string(),
        );
        return Ok(InspectChangeResult {
            constraints_to_check: vec![],
            total_constraints: 0,
            truncated: false,
            next_offset: None,
            relevant_decisions: vec![],
            build,
            bazel,
            freshness: None,
            refused: None,
            warnings,
            temporal_context: TemporalContext {
                valid_at: params.valid_at,
                ingested_at: Some(now),
            },
        });
    }

    // --- Fetch constraints for all decisions --------------------------------
    let decision_ids: Vec<String> = all_decisions.iter().map(|d| d.id.clone()).collect();
    let constraints = store.find_constraints_for_decisions(&decision_ids, params.valid_at.as_deref()).await?;

    // Build a fast decision lookup by id
    let decision_map: std::collections::HashMap<String, &crate::domain::entities::DecisionSummary> =
        all_decisions.iter().map(|d| (d.id.clone(), d)).collect();

    // --- Connect constraints to the change ----------------------------------
    let in_scope: Vec<String> = changed_files.iter().chain(&callers).cloned().collect();
    let links = store.decision_links_to_files(&in_scope, valid_at).await?;
    let summary_words = significant_words(params.change_summary.as_deref().unwrap_or(""));

    let mut listed: HashMap<(String, String), ConstraintToCheck> = HashMap::new();
    for constraint in &constraints {
        let decision = decision_map.get(&constraint.decision_id);
        if decision.is_some_and(|d| !d.is_current_guidance()) {
            continue;
        }
        let words = significant_words(&constraint.text);

        // Words are matched whole, against changed files only.
        let mut terms: BTreeSet<String> = words.intersection(&summary_words).cloned().collect();
        let matched_summary = !terms.is_empty();
        let mut word_files: Vec<String> = Vec::new();
        for file in &changed_files {
            let shared: Vec<String> = words.intersection(&significant_words(file)).cloned().collect();
            if !shared.is_empty() {
                word_files.push(file.clone());
                terms.extend(shared);
            }
        }

        let named = |scope: &[String]| -> Vec<String> {
            links
                .iter()
                .filter(|(d, f)| *d == constraint.decision_id && scope.contains(f))
                .map(|(_, f)| f.clone())
                .collect()
        };
        let (named_changed, named_callers) = (named(&changed_files), named(&callers));
        let (basis, files) = if !named_changed.is_empty() {
            (Basis::NamesChangedFile, named_changed)
        } else if !named_callers.is_empty() {
            (Basis::NamesCaller, named_callers)
        } else if !terms.is_empty() {
            (Basis::SharedWords, word_files)
        } else {
            continue;
        };

        listed
            .entry((constraint.decision_id.clone(), constraint.text.clone()))
            .or_insert(ConstraintToCheck {
                decision_id: constraint.decision_id.clone(),
                adr_id: decision.map_or_else(|| constraint.decision_id.clone(), |d| d.adr_id.clone()),
                status: decision.map_or_else(|| "unknown".to_string(), |d| d.status.clone()),
                constraint: constraint.text.clone(),
                basis,
                files,
                matched_terms: terms.into_iter().collect(),
                matched_summary,
            });
    }

    let mut constraints_to_check: Vec<ConstraintToCheck> = listed.into_values().collect();
    let unaccepted = |c: &ConstraintToCheck| !c.status.eq_ignore_ascii_case("accepted");
    constraints_to_check.sort_by(|a, b| {
        (a.basis, unaccepted(a), std::cmp::Reverse(a.matched_terms.len()), &a.adr_id, &a.constraint, &a.decision_id)
            .cmp(&(b.basis, unaccepted(b), std::cmp::Reverse(b.matched_terms.len()), &b.adr_id, &b.constraint, &b.decision_id))
    });

    // --- Freshness of the flagged decisions --------------------------------
    // Strict by default: if a flagged decision's evidence has drifted, refuse
    // rather than let a change land against a decision we cannot prove.
    let mode = crate::tools::freshness::VerifyMode::parse(Some(
        params.verify.as_deref().unwrap_or("strict"),
    ));
    let mut freshness = None;
    let mut refused = None;
    if mode != crate::tools::freshness::VerifyMode::Skip {
        let flagged_ids: Vec<uuid::Uuid> = constraints_to_check
            .iter()
            .filter_map(|v| uuid::Uuid::parse_str(&v.decision_id).ok())
            .collect();
        if !flagged_ids.is_empty() {
            let claim_ids = store.claim_ids_for_decisions(&flagged_ids).await?;
            if let Some(mut m) = crate::tools::freshness::build_manifest(
                store, repo.id, &repo_path, &claim_ids, mode,
            )
            .await?
            {
                if mode == crate::tools::freshness::VerifyMode::Strict {
                    refused = crate::tools::freshness::rebuild_obligation(&m, &repo_path);
                }
                crate::tools::freshness::condense(&mut m);
                freshness = Some(m);
            }
        }
    }

    // --- Bound the response ------------------------------------------------
    let total_constraints = constraints_to_check.len();
    let end = params.offset.saturating_add(params.limit).min(total_constraints);
    let start = params.offset.min(end);
    constraints_to_check = constraints_to_check.drain(start..end).collect();
    let next_offset = (end < total_constraints).then_some(end);
    if next_offset.is_some() {
        warnings.push(format!(
            "showing constraints {}-{end} of {total_constraints}; call again with offset {end} (or a larger limit) for the rest",
            start + 1
        ));
    }
    let flagged: std::collections::HashSet<&str> = constraints_to_check
        .iter()
        .map(|v| v.decision_id.as_str())
        .collect();
    let mut relevant_decisions: Vec<DecisionSummary> = all_decisions
        .iter()
        .filter(|d| {
            flagged.contains(d.id.as_str()) || links.iter().any(|(id, _)| *id == d.id)
        })
        .cloned()
        .collect();
    if !params.include_full_text {
        for d in &mut relevant_decisions {
            d.text = crate::tools::architecture_query::snippet(&d.text, 280);
        }
    }

    Ok(InspectChangeResult {
        constraints_to_check,
        total_constraints,
        truncated: next_offset.is_some(),
        next_offset,
        relevant_decisions,
        build,
        bazel,
        freshness,
        refused,
        warnings,
        temporal_context: TemporalContext {
            valid_at: params.valid_at,
            ingested_at: Some(now),
        },
    })
}

/// Lower-cased words of four or more characters that say something about a
/// subject, from prose or a path.
fn significant_words(text: &str) -> BTreeSet<String> {
    const COMMON: &[&str] = &[
        "also", "always", "been", "code", "does", "each", "every", "file", "files", "from",
        "have", "into", "must", "never", "only", "other", "shall", "should", "such", "than",
        "that", "their", "them", "then", "there", "these", "they", "this", "through", "used",
        "uses", "using", "when", "where", "which", "will", "with", "without",
    ];
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 3 && !COMMON.contains(w))
        .map(str::to_string)
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::sync_adrs::{run as sync_adrs, SyncAdrsFromGitParams};

    async fn test_store() -> Arc<SqliteStore> {
        let store = SqliteStore::connect("sqlite::memory:")
            .await
            .expect("in-memory store");
        store.run_migrations().await.expect("migrations");
        Arc::new(store)
    }

    const AUTH_ADR: &str = r#"# ADR-0010 Authentication must use JWT tokens

## Status

Accepted

Date: 2024-01-15.

## Context

We need stateless auth.

## Decision

Use JWT tokens signed with RS256. The file `src/auth/login.rs` must implement token validation.

## Consequences

- Stateless authentication.

## Constraints

- All auth flows must use JWT RS256 tokens.
- No session cookies in API services.
"#;

    const PROPOSED_AUTH_ADR: &str = r#"# ADR-0011 Authentication may use opaque API tokens

## Status

Proposed

Date: 2024-01-16.

## Context

We are evaluating service tokens.

## Decision

Internal auth flows must use opaque API tokens.

## Consequences

- Token introspection may be required.

## Constraints

- Internal auth flows must use opaque API tokens.
"#;

    #[tokio::test]
    async fn only_decisions_bearing_on_the_change_are_returned_and_violations_are_bounded() {
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("ADR-0010.md"), AUTH_ADR).expect("write");
        // A second match of lower confidence, and a decision with none.
        std::fs::write(dir.path().join("ADR-0011.md"), PROPOSED_AUTH_ADR).expect("write");
        std::fs::write(
            dir.path().join("ADR-0012.md"),
            "# ADR-0012 Reports are CSV\n\n## Status\n\nAccepted\n\n## Context\n\nExports.\n\n## Decision\n\nEmit CSV.\n",
        )
        .expect("write");
        sync_adrs(
            &store,
            SyncAdrsFromGitParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                adr_glob: "*.md".to_string(),
            },
        )
        .await
        .expect("sync");

        let result = run(
            &store,
            InspectChangeParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                files: vec!["src/auth/session.rs".to_string()],
                change_summary: None,
                symbols: vec![],
                valid_at: None,
                verify: Some("skip".to_string()),
                limit: 1,
                offset: 0,
                include_full_text: false,
            },
        )
        .await
        .expect("inspect");

        assert_eq!(result.constraints_to_check.len(), 1);
        assert!(result.total_constraints >= 2);
        assert!(result.truncated && result.next_offset == Some(1));
        let page2 = run(
            &store,
            InspectChangeParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                files: vec!["src/auth/session.rs".to_string()],
                change_summary: None,
                symbols: vec![],
                valid_at: None,
                verify: Some("skip".to_string()),
                limit: 1,
                offset: 1,
                include_full_text: false,
            },
        )
        .await
        .expect("page 2");
        assert_eq!(page2.constraints_to_check.len(), 1);
        assert_ne!(
            page2.constraints_to_check[0].constraint, result.constraints_to_check[0].constraint,
            "the next page continues, it does not repeat"
        );
        assert_eq!(page2.truncated, page2.total_constraints > 2);
        let ids: Vec<&str> = result.relevant_decisions.iter().map(|d| d.adr_id.as_str()).collect();
        assert!(!ids.is_empty() && ids.iter().all(|id| *id == "ADR-0010"), "{ids:?}");
    }

    #[tokio::test]
    async fn detects_violation_for_auth_file() {
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");

        std::fs::write(dir.path().join("ADR-0010.md"), AUTH_ADR).expect("write");

        sync_adrs(
            &store,
            SyncAdrsFromGitParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                adr_glob: "*.md".to_string(),
            },
        )
        .await
        .expect("sync");

        let result = run(
            &store,
            InspectChangeParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                files: vec!["src/auth/session.rs".to_string()],
                change_summary: None,
                symbols: vec![],
                valid_at: None,
                verify: None,
                limit: default_limit(),
                offset: 0,
                include_full_text: false,
            },
        )
        .await
        .expect("inspect");

        assert!(
            !result.constraints_to_check.is_empty(),
            "expected a violation for src/auth/session.rs; warnings: {:?}",
            result.warnings
        );
        assert_eq!(result.constraints_to_check[0].adr_id, "ADR-0010");
        // The ADR names another file; this one only shares words.
        assert_eq!(result.constraints_to_check[0].basis, Basis::SharedWords);
        assert_eq!(result.constraints_to_check[0].matched_terms, ["auth"]);
    }

    #[tokio::test]
    async fn a_proposed_adr_is_listed_with_its_status() {
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");

        std::fs::write(dir.path().join("ADR-0011.md"), PROPOSED_AUTH_ADR).expect("write");

        sync_adrs(
            &store,
            SyncAdrsFromGitParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                adr_glob: "*.md".to_string(),
            },
        )
        .await
        .expect("sync");

        let result = run(
            &store,
            InspectChangeParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                files: vec!["src/auth/tokens.rs".to_string()],
                change_summary: None,
                symbols: vec![],
                valid_at: None,
                verify: None,
                limit: default_limit(),
                offset: 0,
                include_full_text: false,
            },
        )
        .await
        .expect("inspect");

        let violation = result
            .constraints_to_check
            .iter()
            .find(|v| v.adr_id == "ADR-0011")
            .expect("expected proposed ADR violation");

        assert_eq!(violation.status, "proposed");
    }

    #[tokio::test]
    async fn no_violation_for_unrelated_file() {
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");

        std::fs::write(dir.path().join("ADR-0010.md"), AUTH_ADR).expect("write");

        sync_adrs(
            &store,
            SyncAdrsFromGitParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                adr_glob: "*.md".to_string(),
            },
        )
        .await
        .expect("sync");

        let result = run(
            &store,
            InspectChangeParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                files: vec!["src/billing/invoice.rs".to_string()],
                change_summary: None,
                symbols: vec![],
                valid_at: None,
                verify: None,
                limit: default_limit(),
                offset: 0,
                include_full_text: false,
            },
        )
        .await
        .expect("inspect");

        assert!(
            result.constraints_to_check.is_empty(),
            "expected no violations for billing file; got: {:?}",
            result.constraints_to_check
        );
    }

    #[tokio::test]
    async fn strict_mode_refuses_when_flagged_decision_evidence_drifted() {
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let adr_path = dir.path().join("ADR-0010.md");
        std::fs::write(&adr_path, AUTH_ADR).expect("write");

        sync_adrs(
            &store,
            SyncAdrsFromGitParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                adr_glob: "*.md".to_string(),
            },
        )
        .await
        .expect("sync");

        // Rewrite the Decision section on disk without re-syncing: the decision
        // claim's anchor can no longer be found.
        std::fs::write(
            &adr_path,
            AUTH_ADR.replace(
                "Use JWT tokens signed with RS256. The file `src/auth/login.rs` must implement token validation.",
                "Use a third-party identity provider for all authentication.",
            ),
        )
        .expect("rewrite");

        let result = run(
            &store,
            InspectChangeParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                files: vec!["src/auth/session.rs".to_string()],
                change_summary: None,
                symbols: vec![],
                valid_at: None,
                verify: None, // defaults to strict
                limit: default_limit(),
                offset: 0,
                include_full_text: false,
            },
        )
        .await
        .expect("inspect");

        assert!(
            result.refused.is_some(),
            "strict mode should refuse; freshness: {:?}",
            result.freshness
        );
        assert!(!result.refused.unwrap().commands.is_empty());
    }

    #[tokio::test]
    async fn detects_violation_from_change_summary() {
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");

        std::fs::write(dir.path().join("ADR-0010.md"), AUTH_ADR).expect("write");

        sync_adrs(
            &store,
            SyncAdrsFromGitParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                adr_glob: "*.md".to_string(),
            },
        )
        .await
        .expect("sync");

        let result = run(
            &store,
            InspectChangeParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                files: vec!["src/runtime/session.rs".to_string()],
                change_summary: Some("Replace JWT auth flow with opaque API tokens".to_string()),
                symbols: vec![],
                valid_at: None,
                verify: None,
                limit: default_limit(),
                offset: 0,
                include_full_text: false,
            },
        )
        .await
        .expect("inspect");

        let violation = result
            .constraints_to_check
            .iter()
            .find(|v| v.adr_id == "ADR-0010")
            .expect("expected summary-based violation");

        assert!(violation.matched_summary);
        assert_eq!(violation.basis, Basis::SharedWords);
    }

    #[tokio::test]
    async fn a_named_file_outranks_shared_words_and_needs_none() {
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("ADR-0010.md"), AUTH_ADR).expect("write");
        std::fs::write(
            dir.path().join("ADR-0020.md"),
            "# ADR-0020 Bounded retries\n\n## Status\n\nAccepted\n\n## Context\n\nSee `src/net/client.rs`.\n\n## Decision\n\nRetry.\n\n## Constraints\n\n- Attempts must be bounded.\n",
        )
        .expect("write");
        sync_adrs(
            &store,
            SyncAdrsFromGitParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                adr_glob: "*.md".to_string(),
            },
        )
        .await
        .expect("sync");

        let result = run(
            &store,
            InspectChangeParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                files: vec!["src/net/client.rs".to_string()],
                change_summary: Some("Rework auth tokens".to_string()),
                symbols: vec![],
                valid_at: None,
                verify: Some("skip".to_string()),
                limit: default_limit(),
                offset: 0,
                include_full_text: false,
            },
        )
        .await
        .expect("inspect");

        let first = &result.constraints_to_check[0];
        assert_eq!((first.adr_id.as_str(), first.basis), ("ADR-0020", Basis::NamesChangedFile));
        assert_eq!(first.files, ["src/net/client.rs"]);
        assert!(result.constraints_to_check[1..].iter().all(|c| c.basis == Basis::SharedWords));
    }
}
