use std::sync::Arc;

use chrono::Utc;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::domain::entities::{
    ArchResponse, ConstraintSummary, DecisionSummary, RetrievalCandidate, RetrievalTrace, TemporalContext,
};
use crate::embeddings::provider_from_env;
use crate::error::Error;
use crate::domain::relevance::{self, query_terms};
use crate::storage::SqliteStore;

// ---------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ArchQueryParams {
    /// Absolute path to the repository root.
    pub repo_path: String,
    /// Natural-language or keyword query, e.g. "authentication" or "SQLite storage".
    pub query: String,
    /// ISO-8601 timestamp to query as-of. Defaults to current time.
    #[serde(default)]
    pub valid_at: Option<String>,
    /// Maximum number of decisions to return.
    #[serde(default = "default_top_k")]
    pub top_k: usize,
    /// Temporal graph expansion depth. Defaults to one hop.
    #[serde(default = "default_graph_depth")]
    pub graph_depth: usize,
    /// Minimum decision confidence to include.
    #[serde(default)]
    pub min_confidence: f64,
    /// Return full decision and constraint text. Defaults to false: text is
    /// truncated to a 280-char snippet. Set true when you need the full ADR body.
    #[serde(default)]
    pub include_full_text: bool,
    /// Freshness verification mode for the evidence behind the returned
    /// decisions: `fresh` (default), `skip`, or `strict`.
    #[serde(default)]
    pub verify: Option<String>,
    /// Also return `retrieval`: the keyword terms, graph seeds and each
    /// candidate's keyword, semantic and graph rank with its fused score.
    #[serde(default)]
    pub explain: bool,
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub async fn run(store: &Arc<SqliteStore>, params: ArchQueryParams) -> Result<ArchResponse, Error> {
    let now = Utc::now().to_rfc3339();

    // --- Validation ---------------------------------------------------------
    if params.query.trim().is_empty() {
        return Err(Error::InvalidInput {
            field: "query",
            reason: "query must not be empty".to_string(),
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

    let mut response = ArchResponse::empty();
    response.temporal_context = TemporalContext {
        valid_at: params.valid_at.clone(),
        ingested_at: Some(now.clone()),
    };

    if let Some(w) = crate::tools::freshness::stale_index_warning(store, repo.id, &repo_path).await {
        response.warnings.push(w);
    }

    let top_k = params.top_k.max(1);
    let graph_depth = params.graph_depth.min(2);
    let min_confidence = params.min_confidence.clamp(0.0, 1.0);

    // --- Search -------------------------------------------------------------
    let keyword_decisions: Vec<DecisionSummary> = store
        .score_decisions(repo.id, &params.query, valid_at, min_confidence, None)
        .await?
        .into_iter()
        .map(|(d, _)| d)
        .collect();

    let query_embedding: Option<Vec<f32>> = match provider_from_env() {
        None => {
            response.warnings.push(
                "Semantic retrieval skipped: no embedding provider is configured \
                 (WEAVER_EMBEDDING_PROVIDER)."
                    .to_string(),
            );
            None
        }
        Some(provider) => match provider.embed_chunked(&params.query, 512).await {
            Ok(embedding) => Some(embedding),
            Err(e) => {
                response
                    .warnings
                    .push(format!("Semantic retrieval failed: {e}"));
                None
            }
        },
    };
    let semantic_decisions = store
        .semantic_decisions_if_available(
            repo.id,
            query_embedding.as_deref(),
            valid_at,
            min_confidence,
        )
        .await?
        .unwrap_or_default();

    let seed_ids = keyword_decisions
        .iter()
        .chain(&semantic_decisions)
        .take(5)
        .map(|d| d.id.clone())
        .collect::<Vec<_>>();
    let graph_decisions = store
        .graph_neighbor_decisions(repo.id, &seed_ids, graph_depth, valid_at, min_confidence)
        .await?;
    let fused = rrf_merge(&keyword_decisions, &semantic_decisions, &graph_decisions);

    if params.explain {
        response.retrieval = Some(retrieval_trace(&params.query, seed_ids, &fused, top_k));
    }
    if params.graph_depth > graph_depth {
        response
            .warnings
            .push("graph_depth was capped at 2 to keep query latency bounded.".to_string());
    }
    let (decisions, neighbours): (Vec<_>, Vec<_>) = fused
        .into_iter()
        .take(top_k)
        .map(|f| {
            let neighbour = (!f.is_match()).then(|| f.decision.adr_id.clone());
            (f.decision, neighbour)
        })
        .unzip();
    let neighbours: Vec<String> = neighbours.into_iter().flatten().collect();
    if !neighbours.is_empty() {
        response.warnings.push(format!(
            "related to the matches but not matching the query themselves: {}",
            neighbours.join(", ")
        ));
    }

    // Recorded observations that match, whether or not anything was extracted from them.
    response.passages = store
        .search_episode_passages(repo.id, &params.query, valid_at, top_k.min(MAX_PASSAGES))
        .await?;
    if !response.passages.is_empty() {
        response.warnings.push(
            concat!(
                "passages are recorded observations quoted as written, not decisions or constraints; ",
                "retractions recorded against their episode are listed on each passage."
            )
                .to_string(),
        );
    }

    if decisions.is_empty() {
        response.answer = Some(if response.passages.is_empty() {
            format!(
                "No decisions found matching '{}'. Try syncing ADRs first with sync_adrs_from_git.",
                params.query
            )
        } else {
            format!(
                "No decisions match '{}'; {} passage(s) of recorded observations do.",
                params.query,
                response.passages.len()
            )
        });
        return Ok(response);
    }

    // Fetch constraints for all matched decisions
    let decision_ids: Vec<String> = decisions.iter().map(|d| d.id.clone()).collect();
    let constraints = store.find_constraints_for_decisions(&decision_ids, valid_at).await?;

    response.answer = Some(format!(
        "Found {} decision(s) matching '{}'.",
        decisions.len(),
        params.query
    ));
    response.decisions = decisions;
    response.constraints = select_constraints(constraints, &params.query, &mut response);

    if !params.include_full_text {
        truncate_response_text(&mut response);
    }

    crate::tools::freshness::attach_manifest(
        store,
        repo.id,
        &repo_path,
        &mut response,
        crate::tools::freshness::VerifyMode::parse(params.verify.as_deref()),
    )
    .await?;

    Ok(response)
}

/// The constraints worth reading first: those mentioning the query's words,
/// then those of the best-ranked decisions.
fn select_constraints(
    mut constraints: Vec<ConstraintSummary>,
    query: &str,
    response: &mut ArchResponse,
) -> Vec<ConstraintSummary> {
    const LIMIT: usize = 15;
    let terms = query_terms(query);
    constraints.sort_by_cached_key(|c| {
        let rank = response.decisions.iter().position(|d| d.id == c.decision_id);
        (!relevance::mentions_any(&c.text, &terms), rank, c.id.clone())
    });
    if constraints.len() > LIMIT {
        response.warnings.push(format!(
            "showing {LIMIT} of {} constraints of these decisions; find_decisions_for_code or a narrower query reaches the rest",
            constraints.len()
        ));
        constraints.truncate(LIMIT);
    }
    constraints
}

pub(crate) fn truncate_response_text(response: &mut crate::domain::entities::ArchResponse) {
    for d in &mut response.decisions {
        d.text = snippet(&d.text, 280);
    }
    for c in &mut response.constraints {
        c.text = snippet(&c.text, 160);
    }
}

pub(crate) fn snippet(s: &str, max_chars: usize) -> String {
    let mut chars = s.char_indices();
    match chars.nth(max_chars) {
        None => s.to_string(),
        Some((byte_pos, _)) => format!("{}…", &s[..byte_pos]),
    }
}

/// Most passages of observations returned by one `query`.
const MAX_PASSAGES: usize = 5;

fn default_top_k() -> usize {
    10
}

fn default_graph_depth() -> usize {
    1
}

/// A decision after fusion, with the 1-based rank each retriever gave it
/// (keyword, semantic, graph).
struct Fused {
    decision: DecisionSummary,
    score: f64,
    ranks: [Option<usize>; 3],
}

impl Fused {
    /// Found by what it says, not only by what it is related to.
    fn is_match(&self) -> bool {
        self.ranks[0].is_some() || self.ranks[1].is_some()
    }
}

/// Reciprocal Rank Fusion of the two retrievers that judge relevance to the
/// query. Graph expansion starts from their results, so it adds no weight to
/// them: decisions it alone reached follow, in its order, as context. Ties break
/// on confidence, title and id, so one index always yields one order.
fn rrf_merge(
    keyword: &[DecisionSummary],
    semantic: &[DecisionSummary],
    graph: &[DecisionSummary],
) -> Vec<Fused> {
    const RRF_K: f64 = 60.0;
    const NEIGHBOURS: usize = 3;

    let mut fused = std::collections::HashMap::<&str, Fused>::new();
    for (retriever, ranked_list) in [keyword, semantic, graph].into_iter().enumerate() {
        for (index, decision) in ranked_list.iter().enumerate() {
            let entry = fused.entry(&decision.id).or_insert_with(|| Fused {
                decision: decision.clone(),
                score: 0.0,
                ranks: [None; 3],
            });
            if retriever < 2 {
                entry.score += 1.0 / (RRF_K + index as f64 + 1.0);
            }
            entry.ranks[retriever] = Some(index + 1);
        }
    }

    let mut ranked = fused.into_values().collect::<Vec<_>>();
    ranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.ranks[2].cmp(&b.ranks[2]))
            .then_with(|| b.decision.confidence.total_cmp(&a.decision.confidence))
            .then_with(|| a.decision.title.cmp(&b.decision.title))
            .then_with(|| a.decision.id.cmp(&b.decision.id))
    });
    let direct = ranked.iter().filter(|f| f.is_match()).count();
    ranked.truncate(direct + NEIGHBOURS);
    ranked
}

fn retrieval_trace(
    query: &str,
    graph_seeds: Vec<String>,
    fused: &[Fused],
    top_k: usize,
) -> RetrievalTrace {
    const MIN_CANDIDATES: usize = 25;
    let terms = query_terms(query);
    let candidates = fused
        .iter()
        .take(top_k.max(MIN_CANDIDATES))
        .map(|f| {
            let text = format!("{} {}", f.decision.title, f.decision.text).to_lowercase();
            RetrievalCandidate {
                decision_id: f.decision.id.clone(),
                adr_id: f.decision.adr_id.clone(),
                title: f.decision.title.clone(),
                score: f.score,
                keyword_rank: f.ranks[0],
                semantic_rank: f.ranks[1],
                graph_rank: f.ranks[2],
                matched_terms: terms
                    .iter()
                    .filter(|t| relevance::mentions_any(&text, std::slice::from_ref(*t)))
                    .cloned()
                    .collect(),
            }
        })
        .collect();
    RetrievalTrace {
        terms,
        graph_seeds,
        candidates,
        candidates_total: fused.len(),
    }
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

    const SQLITE_ADR: &str = r#"# ADR-0001 Use SQLite for local storage

## Status

Accepted. Date: 2024-01-15.

## Context

We need a lightweight embedded database.

## Decision

We will use SQLite via sqlx for all persistent storage. The module `src/storage/db.rs`
must implement the repository interface. All queries must use parameterized statements.

## Consequences

- Queries must never use string interpolation.
"#;

    const PERSISTENCE_ADR: &str = r#"# ADR-0002 Keep persistence portable

## Status

Accepted. Date: 2024-01-16.

## Context

The application writes architecture memory locally.

## Decision

The persistence layer must stay behind repository methods so callers do not depend
on concrete storage details.

## Consequences

- Query tools use storage helpers instead of building SQL in tool modules.
"#;

    const CONSTRAINTS_ADR: &str = r#"# ADR-0003 Preserve query constraints

## Status

Accepted. Date: 2024-01-17.

## Context

Search tools return architectural knowledge to agents.

## Decision

Query retrieval must include constraints attached to returned decisions.

## Consequences

- Ranking changes must not drop decision constraints.
"#;

    fn summary(id: &str, title: &str) -> crate::domain::entities::DecisionSummary {
        crate::domain::entities::DecisionSummary {
            id: id.to_string(),
            adr_id: id.to_string(),
            episode_id: None,
            title: title.to_string(),
            status: "accepted".to_string(),
            superseded_by: Vec::new(),
            text: title.to_string(),
            valid_from: "2024-01-01T00:00:00Z".to_string(),
            valid_to: None,
            confidence: 1.0,
        }
    }

    #[tokio::test]
    async fn query_returns_matching_decision() {
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");

        std::fs::write(dir.path().join("0001-sqlite.md"), SQLITE_ADR).expect("write");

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
            ArchQueryParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                query: "sqlite".to_string(),
                valid_at: None,
                top_k: 10,
                graph_depth: 1,
                min_confidence: 0.0,
                include_full_text: true,
                verify: None,
                explain: false,
            },
        )
        .await
        .expect("query");

        assert!(
            !result.decisions.is_empty(),
            "expected at least one decision for query 'sqlite'; warnings: {:?}",
            result.warnings
        );
        assert_eq!(result.decisions[0].adr_id, "ADR-0001");
    }

    #[tokio::test]
    async fn query_returns_empty_for_no_match() {
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");

        std::fs::write(dir.path().join("0001-sqlite.md"), SQLITE_ADR).expect("write");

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
            ArchQueryParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                query: "kubernetes".to_string(),
                valid_at: None,
                top_k: 10,
                graph_depth: 1,
                min_confidence: 0.0,
                include_full_text: true,
                verify: None,
                explain: false,
            },
        )
        .await
        .expect("query");

        assert!(
            result.decisions.is_empty(),
            "expected no match for 'kubernetes'"
        );
    }

    /// Verify that cosine-similarity search returns decisions when the stored
    /// embedding closely matches the query embedding.
    ///
    /// We bypass the HTTP embedding provider entirely by writing pre-computed
    /// embeddings directly into the DB and then calling
    /// `fetch_decisions_with_embeddings` + the cosine helpers.
    #[tokio::test]
    async fn cosine_search_returns_similar_decisions() {
        use crate::embeddings::{cosine_similarity, pack_f32, unpack_f32};

        // Two identical 3-d unit vectors → cosine = 1.0
        let v: Vec<f32> = vec![0.6, 0.8, 0.0];
        let blob = pack_f32(&v);
        let recovered = unpack_f32(&blob);
        let sim = cosine_similarity(&v, &recovered);
        assert!(
            (sim - 1.0).abs() < 1e-5,
            "cosine of identical vectors should be 1.0, got {}",
            sim
        );

        // Two orthogonal vectors → cosine = 0.0
        let a: Vec<f32> = vec![1.0, 0.0];
        let b: Vec<f32> = vec![0.0, 1.0];
        assert!(
            cosine_similarity(&a, &b).abs() < 1e-6,
            "orthogonal vectors should have cosine 0"
        );

        // Simulate the storage path: sync an ADR, manually write an embedding,
        // then verify fetch_decisions_with_embeddings returns it.
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("0001-sqlite.md"), SQLITE_ADR).expect("write");

        sync_adrs(
            &store,
            SyncAdrsFromGitParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                adr_glob: "*.md".to_string(),
            },
        )
        .await
        .expect("sync");

        let repo_path = dir.path().canonicalize().expect("canonicalize");
        let repo_path_str = repo_path.to_str().unwrap();
        let repo = store.upsert_repository(repo_path_str, None).await.expect("repo");

        // Fetch the raw decisions, write embeddings for each
        let pairs = store
            .fetch_decisions_with_embeddings(repo.id, None)
            .await
            .expect("fetch embeddings");
        assert!(!pairs.is_empty(), "no decisions found after sync");

        let target_vec: Vec<f32> = vec![0.5, 0.5, 0.0];
        let target_blob = pack_f32(&target_vec);

        for (summary, _) in &pairs {
            let id: uuid::Uuid = summary.id.parse().expect("decision UUID");
            store
                .update_decision_embedding(id, &target_blob)
                .await
                .expect("update embedding");
        }

        // Now cosine-search with a near-identical query vector
        let query_vec: Vec<f32> = vec![0.49, 0.51, 0.0];
        let all = store
            .fetch_decisions_with_embeddings(repo.id, None)
            .await
            .expect("fetch embeddings 2");

        const COSINE_THRESHOLD: f32 = 0.30;
        let matched: Vec<_> = all
            .into_iter()
            .filter_map(|(summary, blob)| {
                let blob = blob?;
                let vec = unpack_f32(&blob);
                let sim = cosine_similarity(&query_vec, &vec);
                if sim >= COSINE_THRESHOLD { Some(summary) } else { None }
            })
            .collect();

        assert!(
            !matched.is_empty(),
            "cosine search should return at least one decision"
        );
    }

    #[tokio::test]
    async fn query_expands_to_temporal_edge_neighbor() {
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");

        std::fs::write(dir.path().join("0001-sqlite.md"), SQLITE_ADR).expect("write sqlite");
        std::fs::write(dir.path().join("0002-persistence.md"), PERSISTENCE_ADR)
            .expect("write persistence");

        sync_adrs(
            &store,
            SyncAdrsFromGitParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                adr_glob: "*.md".to_string(),
            },
        )
        .await
        .expect("sync");

        let repo = store
            .upsert_repository(dir.path().canonicalize().unwrap().to_str().unwrap(), None)
            .await
            .expect("repo");
        let sqlite_decision = store
            .search_decisions(repo.id, "sqlite", None)
            .await
            .expect("sqlite decision")
            .remove(0);
        let persistence_decision = store
            .search_decisions(repo.id, "portable", None)
            .await
            .expect("persistence decision")
            .remove(0);

        store
            .insert_test_temporal_edge(
                "conflicts_with",
                &sqlite_decision.id,
                &persistence_decision.id,
                "2024-01-16T00:00:00Z",
                "2024-01-16T00:00:00Z",
            )
            .await
            .expect("edge");

        let result = run(
            &store,
            ArchQueryParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                query: "sqlite".to_string(),
                valid_at: None,
                top_k: 10,
                graph_depth: 1,
                min_confidence: 0.0,
                include_full_text: true,
                verify: None,
                explain: false,
            },
        )
        .await
        .expect("query");

        let adr_ids = result
            .decisions
            .iter()
            .map(|d| d.adr_id.as_str())
            .collect::<Vec<_>>();
        assert!(adr_ids.contains(&"ADR-0001"));
        assert!(
            adr_ids.contains(&"ADR-0002"),
            "expected BFS expansion to include linked decision; got {:?}",
            adr_ids
        );
    }

    #[tokio::test]
    async fn query_respects_top_k() {
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");

        std::fs::write(dir.path().join("0001-sqlite.md"), SQLITE_ADR).expect("write sqlite");
        std::fs::write(dir.path().join("0002-persistence.md"), PERSISTENCE_ADR)
            .expect("write persistence");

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
            ArchQueryParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                query: "storage persistence".to_string(),
                valid_at: None,
                top_k: 1,
                graph_depth: 1,
                min_confidence: 0.0,
                include_full_text: true,
                verify: None,
                explain: false,
            },
        )
        .await
        .expect("query");

        assert_eq!(result.decisions.len(), 1);
    }

    #[tokio::test]
    async fn query_graph_depth_reaches_second_hop_neighbor() {
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");

        std::fs::write(dir.path().join("0001-sqlite.md"), SQLITE_ADR).expect("write sqlite");
        std::fs::write(dir.path().join("0002-persistence.md"), PERSISTENCE_ADR)
            .expect("write persistence");
        std::fs::write(dir.path().join("0003-constraints.md"), CONSTRAINTS_ADR)
            .expect("write constraints");

        sync_adrs(
            &store,
            SyncAdrsFromGitParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                adr_glob: "*.md".to_string(),
            },
        )
        .await
        .expect("sync");

        let repo = store
            .upsert_repository(dir.path().canonicalize().unwrap().to_str().unwrap(), None)
            .await
            .expect("repo");
        let sqlite_decision = store
            .search_decisions(repo.id, "sqlite", None)
            .await
            .expect("sqlite decision")
            .remove(0);
        let persistence_decision = store
            .search_decisions(repo.id, "portable", None)
            .await
            .expect("persistence decision")
            .remove(0);
        let constraints_decision = store
            .search_decisions(repo.id, "constraints", None)
            .await
            .expect("constraints decision")
            .remove(0);

        store
            .insert_test_temporal_edge(
                "supports",
                &sqlite_decision.id,
                &persistence_decision.id,
                "2024-01-16T00:00:00Z",
                "2024-01-16T00:00:00Z",
            )
            .await
            .expect("first edge");
        store
            .insert_test_temporal_edge(
                "supports",
                &persistence_decision.id,
                &constraints_decision.id,
                "2024-01-17T00:00:00Z",
                "2024-01-17T00:00:00Z",
            )
            .await
            .expect("second edge");

        let one_hop = run(
            &store,
            ArchQueryParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                query: "sqlite".to_string(),
                valid_at: None,
                top_k: 10,
                graph_depth: 1,
                min_confidence: 0.0,
                include_full_text: true,
                verify: None,
                explain: false,
            },
        )
        .await
        .expect("one hop query");
        let two_hop = run(
            &store,
            ArchQueryParams {
                repo_path: dir.path().to_str().unwrap().to_string(),
                query: "sqlite".to_string(),
                valid_at: None,
                top_k: 10,
                graph_depth: 2,
                min_confidence: 0.0,
                include_full_text: true,
                verify: None,
                explain: false,
            },
        )
        .await
        .expect("two hop query");

        assert!(!one_hop.decisions.iter().any(|d| d.adr_id == "ADR-0003"));
        assert!(two_hop.decisions.iter().any(|d| d.adr_id == "ADR-0003"));
    }

    #[tokio::test]
    async fn explain_reports_the_ranks_behind_the_returned_decisions() {
        let td = tempfile::tempdir().expect("tempdir");
        git2::Repository::init(td.path()).expect("git init");
        std::fs::write(td.path().join("0001-sqlite.md"), SQLITE_ADR).expect("write adr");
        let store = test_store().await;
        sync_adrs(
            &store,
            SyncAdrsFromGitParams {
                repo_path: td.path().to_string_lossy().to_string(),
                adr_glob: "*.md".to_string(),
            },
        )
        .await
        .expect("sync");

        let ask = |explain| ArchQueryParams {
            repo_path: td.path().to_string_lossy().to_string(),
            query: "sqlite storage".to_string(),
            valid_at: None,
            top_k: 10,
            graph_depth: 1,
            min_confidence: 0.0,
            include_full_text: false,
            verify: None,
            explain,
        };
        let plain = run(&store, ask(false)).await.expect("query");
        assert!(plain.retrieval.is_none());

        let explained = run(&store, ask(true)).await.expect("explained query");
        let trace = explained.retrieval.expect("retrieval trace");
        assert_eq!(trace.terms, ["sqlite", "storage"]);
        assert!(!explained.decisions.is_empty());
        let returned: Vec<&str> = explained.decisions.iter().map(|d| d.id.as_str()).collect();
        let ranked: Vec<&str> = trace
            .candidates
            .iter()
            .take(returned.len())
            .map(|c| c.decision_id.as_str())
            .collect();
        assert_eq!(returned, ranked);
        assert_eq!(trace.candidates[0].keyword_rank, Some(1));
        assert!(trace.candidates[0].matched_terms.contains(&"sqlite".to_string()));
    }

    #[test]
    fn rrf_boosts_decisions_seen_by_multiple_retrievers() {
        let keyword = vec![summary("A", "keyword only"), summary("B", "both")];
        let semantic = vec![summary("B", "both")];
        let graph = Vec::new();

        let ranked = rrf_merge(&keyword, &semantic, &graph);

        assert_eq!(ranked[0].decision.id, "B");
        assert_eq!(ranked[0].ranks, [Some(2), Some(1), None]);
    }

    #[test]
    fn being_related_to_a_match_does_not_outrank_a_match() {
        let keyword = vec![summary("A", "best"), summary("B", "weaker")];
        let graph = ["N1", "B", "N2", "N3", "N4"].map(|id| summary(id, id));

        let ranked = rrf_merge(&keyword, &[], &graph);

        let order: Vec<&str> = ranked.iter().map(|f| f.decision.id.as_str()).collect();
        assert_eq!(order, ["A", "B", "N1", "N2", "N3"]);
    }
}
