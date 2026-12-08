//! Which indexed files recorded decisions name, by directory.
//!
//! A link exists where an ADR or episode names a file. Its absence says only
//! that nothing names the file: most code needs no decision of its own, so
//! this reports coverage, not defects.

use std::collections::BTreeMap;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::storage::SqliteStore;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DecisionCoverageParams {
    /// Absolute path to the repository root.
    pub repo_path: String,
    /// Optional path prefix filter (relative to repo root, e.g. "src/payments").
    #[serde(default)]
    pub path_prefix: Option<String>,
    /// Maximum directories and maximum unnamed files to list. Counts are
    /// always complete.
    #[serde(default = "default_limit")]
    pub limit: usize,
}

fn default_limit() -> usize {
    30
}

#[derive(Debug, Serialize)]
pub struct DecisionCoverage {
    pub files_total: usize,
    /// Files at least one current decision names.
    pub files_named: usize,
    /// Directories, those with most unnamed files first.
    pub directories: Vec<DirectoryCoverage>,
    /// Files no decision names, in path order.
    pub unnamed_files: Vec<String>,
    pub truncated: bool,
    pub note: &'static str,
}

#[derive(Debug, Serialize)]
pub struct DirectoryCoverage {
    pub path: String,
    pub files: usize,
    pub named: usize,
}

const NOTE: &str = "A file no decision names is not a defect and needs no ADR. Use this to see \
    where recorded decisions say nothing, not as a list of documents to write.";

pub async fn run(
    store: &Arc<SqliteStore>,
    params: DecisionCoverageParams,
) -> Result<DecisionCoverage, Error> {
    let repo_path = dunce::canonicalize(&params.repo_path).map_err(|_| Error::InvalidInput {
        field: "repo_path",
        reason: format!("path does not exist: {}", params.repo_path),
    })?;
    let repo_path_str = repo_path.to_str().ok_or_else(|| Error::InvalidInput {
        field: "repo_path",
        reason: "path contains non-UTF-8 characters".to_string(),
    })?;
    let repo = store.find_repository(repo_path_str).await?;

    let files = store
        .files_named_by_decisions(repo.id, params.path_prefix.as_deref())
        .await?;
    let mut by_dir: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for (path, named) in &files {
        let dir = path.rsplit_once('/').map_or(".", |(d, _)| d);
        let entry = by_dir.entry(dir).or_default();
        entry.0 += 1;
        entry.1 += usize::from(*named);
    }
    let directories_total = by_dir.len();
    let mut directories: Vec<DirectoryCoverage> = by_dir
        .into_iter()
        .map(|(path, (files, named))| DirectoryCoverage {
            path: path.to_string(),
            files,
            named,
        })
        .collect();
    directories.sort_by_key(|d| std::cmp::Reverse(d.files - d.named));
    directories.truncate(params.limit);

    let unnamed = files.iter().filter(|(_, named)| !named);
    let unnamed_total = unnamed.clone().count();
    Ok(DecisionCoverage {
        files_total: files.len(),
        files_named: files.len() - unnamed_total,
        truncated: directories_total > directories.len() || unnamed_total > params.limit,
        directories,
        unnamed_files: unnamed.take(params.limit).map(|(p, _)| p.clone()).collect(),
        note: NOTE,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ingest_symbols::{run as ingest, IngestSymbolsParams};
    use crate::tools::sync_adrs::{run as sync_adrs, SyncAdrsFromGitParams};
    use std::fs;

    #[tokio::test]
    async fn coverage_counts_named_files_and_bounds_listings() {
        let td = tempfile::tempdir().unwrap();
        let repo = td.path().join("repo");
        fs::create_dir_all(repo.join("docs/adr")).unwrap();
        fs::create_dir_all(repo.join("src")).unwrap();
        git2::Repository::init(&repo).unwrap();
        fs::write(
            repo.join("docs/adr/0001-use-main.md"),
            "# ADR-0001: Use main\n\n## Status\nAccepted\n\n## Context\nSee `src/main.rs`.\n\n## Decision\nUse it.\n",
        )
        .unwrap();
        for f in ["main", "a", "b"] {
            fs::write(repo.join(format!("src/{f}.rs")), format!("fn {f}() {{}}\n")).unwrap();
        }
        let store = Arc::new(SqliteStore::connect("sqlite::memory:").await.unwrap());
        store.run_migrations().await.unwrap();
        let repo_path = repo.to_string_lossy().to_string();
        sync_adrs(
            &store,
            SyncAdrsFromGitParams { repo_path: repo_path.clone(), adr_glob: "docs/adr/*.md".into() },
        )
        .await
        .unwrap();
        ingest(
            &store,
            IngestSymbolsParams { repo_path: repo_path.clone(), pattern: None, force: false },
            None,
            None,
        )
        .await
        .unwrap();

        let out = run(
            &store,
            DecisionCoverageParams { repo_path, path_prefix: Some("src/".into()), limit: 1 },
        )
        .await
        .unwrap();
        assert_eq!((out.files_total, out.files_named), (3, 1));
        assert_eq!(out.unnamed_files, ["src/a.rs"]);
        assert!(out.truncated);
    }
}
