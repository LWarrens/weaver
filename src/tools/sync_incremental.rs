use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::storage::SqliteStore;
use crate::tools::sync_adrs::{run as sync_adrs, SyncAdrsFromGitParams};
use crate::tools::ingest_symbols::{run as ingest_symbols, IngestSymbolsParams};

// ---------------------------------------------------------------------------
// Input / Output
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SyncIncrementalParams {
    /// Absolute path to the repository root.
    pub repo_path: String,
    /// Glob pattern used to match ADR files (relative to repo root).
    /// Defaults to "docs/adr/*.md".
    #[serde(default)]
    pub adr_glob: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SyncIncrementalResult {
    /// ADRs that gained a new version.
    pub adrs_synced: usize,
    pub adrs_unchanged: usize,
    /// ADRs closed because their file is gone.
    pub adrs_closed: usize,
    /// Source files that gained a new version.
    pub files_processed: usize,
    pub files_unchanged: usize,
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Bring the ADR and symbol lanes up to date with the working tree. Both lanes
/// compare content with what is stored and write only differences, so an
/// unchanged repository costs reading it, and the result equals a clean
/// rebuild whatever happened in between: edits, reverts, checkouts.
pub async fn run(
    store: &Arc<SqliteStore>,
    params: SyncIncrementalParams,
) -> Result<SyncIncrementalResult, Error> {
    let adrs = sync_adrs(
        store,
        SyncAdrsFromGitParams {
            repo_path: params.repo_path.clone(),
            adr_glob: params.adr_glob.unwrap_or_else(|| "docs/adr/*.md".to_string()),
        },
    )
    .await?;
    let symbols = ingest_symbols(
        store,
        IngestSymbolsParams {
            repo_path: params.repo_path,
            pattern: None,
            force: false,
        },
        None,
        None,
    )
    .await?;

    let mut warnings = adrs.warnings;
    warnings.extend(symbols.response.warnings);
    warnings.truncate(50);
    Ok(SyncIncrementalResult {
        adrs_synced: adrs.synced,
        adrs_unchanged: adrs.unchanged,
        adrs_closed: adrs.closed,
        files_processed: symbols.files_processed,
        files_unchanged: symbols.files_unchanged,
        warnings,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    async fn make_store(td: &tempfile::TempDir) -> Arc<SqliteStore> {
        let db_path = td.path().join("db.sqlite");
        let db_url = format!("sqlite:{}?mode=rwc", db_path.display());
        let store = Arc::new(SqliteStore::connect(&db_url).await.unwrap());
        store.run_migrations().await.unwrap();
        store
    }

    fn git_commit_all(repo: &git2::Repository, message: &str) {
        let sig = git2::Signature::now("Test", "test@test.com").unwrap();
        let mut index = repo.index().unwrap();
        index.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
        let parents: Vec<&git2::Commit> = parent.as_ref().map(|c| vec![c]).unwrap_or_default();
        repo.commit(Some("HEAD"), &sig, &sig, message, &tree, &parents).unwrap();
    }

    #[tokio::test]
    async fn incremental_syncs_adrs_from_scratch() -> Result<(), Box<dyn std::error::Error>> {
        let td = tempdir()?;
        let repo_dir = td.path().join("repo");
        fs::create_dir_all(repo_dir.join("docs/adr"))?;
        let git_repo = git2::Repository::init(&repo_dir)?;

        let content = "# ADR-0001: Use SQLite\n\n## Status\nAccepted\n\n## Context\nStorage.\n\n## Decision\nUse SQLite.\n\n## Consequences\nSimple.\n";
        fs::write(repo_dir.join("docs/adr/0001-use-sqlite.md"), content)?;
        git_commit_all(&git_repo, "add ADR");

        let store = make_store(&td).await;
        let result = run(
            &store,
            SyncIncrementalParams {
                repo_path: repo_dir.to_string_lossy().to_string(),
                adr_glob: Some("docs/adr/*.md".to_string()),
            },
        )
        .await?;

        assert_eq!(result.adrs_synced, 1);
        Ok(())
    }

    #[tokio::test]
    async fn incremental_writes_only_what_changed() -> Result<(), Box<dyn std::error::Error>> {
        let td = tempdir()?;
        let repo_dir = td.path().join("repo");
        fs::create_dir_all(repo_dir.join("docs/adr"))?;
        let git_repo = git2::Repository::init(&repo_dir)?;
        let content = "# ADR-0001: Use SQLite\n\n## Status\nAccepted\n\n## Context\nStorage.\n\n## Decision\nUse SQLite.\n\n## Consequences\nSimple.\n";
        fs::write(repo_dir.join("docs/adr/0001-use-sqlite.md"), content)?;
        git_commit_all(&git_repo, "add ADR");

        let store = make_store(&td).await;
        let params = || SyncIncrementalParams {
            repo_path: repo_dir.to_string_lossy().to_string(),
            adr_glob: None,
        };
        run(&store, params()).await?;
        fs::create_dir_all(repo_dir.join("src"))?;
        fs::write(repo_dir.join("src/main.rs"), "fn main() {}")?;
        let result = run(&store, params()).await?;

        assert_eq!((result.adrs_synced, result.adrs_unchanged), (0, 1));
        assert_eq!(result.files_processed, 1);
        Ok(())
    }
}
