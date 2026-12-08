use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::domain::entities::{supersession_pairs, AdrDocument};
use crate::error::Error;
use crate::storage::SqliteStore;

// ---------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------

fn default_max_hops() -> usize {
    10
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AdrLineageParams {
    /// Absolute path to the git repository root.
    pub repo_path: String,
    /// ADR ID to start from, e.g. "ADR-0003", "ADR-3", "0003", or "3".
    pub adr_id: String,
    /// How many hops to follow in each direction (default: 10).
    #[serde(default = "default_max_hops")]
    pub max_hops: usize,
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct LineageNode {
    pub adr_id: String,
    pub title: Option<String>,
    pub status: String,
    pub valid_from: String,
    pub valid_to: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AdrLineageResult {
    pub root: LineageNode,
    /// ADRs that this one superseded (predecessors), ordered oldest→newest.
    pub superseded: Vec<LineageNode>,
    /// ADRs that superseded this one (successors), ordered oldest→newest.
    pub superseded_by: Vec<LineageNode>,
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub async fn run(
    store: &Arc<SqliteStore>,
    params: AdrLineageParams,
) -> Result<AdrLineageResult, Error> {
    if params.adr_id.trim().is_empty() {
        return Err(Error::InvalidInput {
            field: "adr_id",
            reason: "must not be empty".to_string(),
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

    let repo = store.find_repository(repo_path_str).await?;

    let mut warnings = Vec::new();

    let root_doc = store
        .find_current_adr_by_id(repo.id, &params.adr_id)
        .await?;

    let (root_node, superseded, superseded_by) = if let Some(doc) = root_doc {
        let adrs = store.list_current_adrs(repo.id).await?;
        let pairs = supersession_pairs(&adrs);
        let by_id = |id: &str| adrs.iter().find(|a| a.adr_id == id).cloned();
        let preds = walk(&doc.adr_id, &pairs, params.max_hops, |(newer, older), at| {
            (newer == at).then_some(older)
        });
        let succs = walk(&doc.adr_id, &pairs, params.max_hops, |(newer, older), at| {
            (older == at).then_some(newer)
        });
        for missing in preds.iter().chain(&succs).filter(|id| by_id(id).is_none()) {
            warnings.push(format!("{missing} is referenced by supersession but not indexed"));
        }
        let superseded = preds.iter().filter_map(|id| by_id(id)).map(adr_to_node).collect();
        let superseded_by = succs.iter().filter_map(|id| by_id(id)).map(adr_to_node).collect();
        (adr_to_node(doc), superseded, superseded_by)
    } else {
        warnings.push(format!(
            "ADR '{}' not found in repository",
            params.adr_id
        ));
        let root = LineageNode {
            adr_id: params.adr_id,
            title: None,
            status: "unknown".to_string(),
            valid_from: String::new(),
            valid_to: None,
        };
        (root, vec![], vec![])
    };

    Ok(AdrLineageResult {
        root: root_node,
        superseded,
        superseded_by,
        warnings,
    })
}

/// Breadth-first walk over supersession pairs from `start`, following `step`,
/// up to `max_hops`. Returns ADR ids in discovery order, excluding `start`.
fn walk<'a>(
    start: &str,
    pairs: &'a [(String, String)],
    max_hops: usize,
    step: impl Fn((&'a str, &'a str), &str) -> Option<&'a str>,
) -> Vec<String> {
    let mut seen: Vec<String> = vec![start.to_string()];
    let mut frontier: Vec<String> = vec![start.to_string()];
    for _ in 0..max_hops {
        let mut next = Vec::new();
        for at in &frontier {
            for (a, b) in pairs {
                if let Some(id) = step((a.as_str(), b.as_str()), at) {
                    if !seen.iter().any(|s| s == id) {
                        seen.push(id.to_string());
                        next.push(id.to_string());
                    }
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    seen.remove(0);
    seen
}

fn adr_to_node(doc: AdrDocument) -> LineageNode {
    LineageNode {
        adr_id: doc.adr_id,
        title: Some(doc.title),
        status: doc.status.as_str().to_string(),
        valid_from: doc.valid_from,
        valid_to: doc.valid_to,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entities::{AdrDocument, AdrStatus};
    use crate::storage::SqliteStore;
    use uuid::Uuid;

    async fn test_store() -> Arc<SqliteStore> {
        let store = SqliteStore::connect("sqlite::memory:")
            .await
            .expect("in-memory store");
        store.run_migrations().await.expect("migrations");
        Arc::new(store)
    }

    fn make_adr(repo_id: Uuid, adr_id: &str, title: &str, status: AdrStatus) -> AdrDocument {
        let now = "2024-01-01T00:00:00Z".to_string();
        AdrDocument {
            id: Uuid::new_v4(),
            repo_id,
            adr_id: adr_id.to_string(),
            title: title.to_string(),
            status,
            date: None,
            context: None,
            decision: None,
            consequences: None,
            supersedes: vec![],
            superseded_by: None,
            file_mentions: vec![],
            service_mentions: vec![],
            module_mentions: vec![],
            source_uri: format!("docs/adr/{}.md", adr_id.to_lowercase()),
            effective_from: None,
            effective_to: None,
            valid_from: now.clone(),
            valid_to: None,
            ingested_at: now,
            source_time: None,
            confidence: 1.0,
        }
    }

    #[tokio::test]
    async fn adr_lineage_returns_chain() {
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_path = dir.path().canonicalize().expect("canonicalize");
        let repo_path_str = repo_path.to_str().unwrap();

        let repo = store
            .upsert_repository(repo_path_str, None)
            .await
            .expect("repo");

        // ADR-0001 states it is superseded by ADR-0002 ("ADR-2" spelling);
        // ADR-0003 states it supersedes ADR-0002. Both directions count.
        let mut adr1 = make_adr(repo.id, "ADR-0001", "Use SQLite", AdrStatus::Superseded);
        adr1.superseded_by = Some("ADR-2".to_string());
        let adr2 = make_adr(repo.id, "ADR-0002", "Use PostgreSQL", AdrStatus::Superseded);
        let mut adr3 = make_adr(repo.id, "ADR-0003", "Use DuckDB", AdrStatus::Accepted);
        adr3.supersedes = vec!["ADR-0002".to_string()];

        store.insert_adr(&adr1).await.expect("insert adr1");
        store.insert_adr(&adr2).await.expect("insert adr2");
        store.insert_adr(&adr3).await.expect("insert adr3");

        let result = run(
            &store,
            AdrLineageParams {
                repo_path: repo_path_str.to_string(),
                adr_id: "2".to_string(),
                max_hops: 10,
            },
        )
        .await
        .expect("lineage");

        assert_eq!(result.root.adr_id, "ADR-0002");
        assert!(result.warnings.is_empty());
        assert_eq!(result.superseded.len(), 1);
        assert_eq!(result.superseded[0].adr_id, "ADR-0001");
        assert_eq!(result.superseded_by.len(), 1);
        assert_eq!(result.superseded_by[0].adr_id, "ADR-0003");
    }

    #[tokio::test]
    async fn adr_lineage_unknown_adr_returns_warning() {
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_path = dir.path().canonicalize().expect("canonicalize");

        // An empty repository that has been registered, as any ingest does.

        store

            .upsert_repository(&dunce::canonicalize(&repo_path).unwrap().to_string_lossy(), None)

            .await

            .unwrap();

        let result = run(
            &store,
            AdrLineageParams {
                repo_path: repo_path.to_str().unwrap().to_string(),
                adr_id: "ADR-9999".to_string(),
                max_hops: 10,
            },
        )
        .await
        .expect("lineage");

        assert_eq!(result.root.adr_id, "ADR-9999");
        assert!(!result.warnings.is_empty());
        assert!(result.warnings[0].contains("not found"));
        assert!(result.superseded.is_empty());
        assert!(result.superseded_by.is_empty());
    }
}
