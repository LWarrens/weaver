use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Row, Sqlite, SqlitePool, Transaction};
use std::collections::HashMap;
use std::fs::File;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

use crate::domain::entities::{AdrDocument, AdrStatus, DecisionSummary};
use crate::error::Error;

const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

const QUERY_EDGE_TYPES: &[&str] = &["applies_to", "conflicts_with", "supports", "depends_on"];

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// One observed content version of a file and everything parsed from it.
#[derive(Debug, Clone)]
pub struct FileObservation {
    /// Repo-relative, '/'-separated.
    pub path: String,
    pub content_hash: String,
    pub symbols: Vec<crate::adapters::symbols::Symbol>,
    /// In extraction order.
    pub refs: Vec<crate::adapters::edges::RawEdge>,
    pub bindings: Vec<crate::adapters::edges::RawBinding>,
    pub routes: Vec<crate::adapters::routes::ExtractedRoute>,
}

// ---------------------------------------------------------------------------
// trace_symbol_history types
// ---------------------------------------------------------------------------

/// A commit's observation that a symbol was added to or removed from a file.
/// `source_time` is the commit's time.
#[derive(Debug, Clone)]
pub struct SymbolChange {
    pub commit_id: String,
    pub sha: String,
    pub message: Option<String>,
    pub source_time: String,
    pub file_path: String,
    pub kind: String,
    pub change: String,
}

// ---------------------------------------------------------------------------
// Call-path traversal types
// ---------------------------------------------------------------------------

/// Resolved symbol reference used in call-path traversal.
#[derive(Debug, Clone)]
pub struct SymbolRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: Option<i64>,
    pub end_line: Option<i64>,
}

impl SymbolRow {
    /// 1-indexed inclusive lines of the declaration.
    pub fn line_span(&self) -> Option<(u32, u32)> {
        let start = self.line?.max(1);
        let end = self.end_line.unwrap_or(start).max(start);
        Some((start as u32, end as u32))
    }
}

/// The distinct files of `symbols`, in their order.
pub fn symbol_files(symbols: &[SymbolRow]) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    for s in symbols {
        if !files.contains(&s.file) {
            files.push(s.file.clone());
        }
    }
    files
}

/// An edge returned during BFS traversal.
/// A commit as read from git.
pub struct CommitRecord<'a> {
    pub sha: &'a str,
    pub author: Option<&'a str>,
    pub message: Option<&'a str>,
    pub source_time: &'a str,
    pub files: &'a [String],
    pub symbol_changes: Vec<NewSymbolChange<'a>>,
}

pub struct NewSymbolChange<'a> {
    pub file_path: &'a str,
    pub name: &'a str,
    pub kind: &'a str,
    /// "added" or "removed".
    pub change: &'static str,
}

/// A relationship whose name did not settle on one symbol.
#[derive(Debug, Clone)]
pub struct Unsettled {
    pub edge_type: String,
    /// "ambiguous-caller", "ambiguous-target", "several-definitions",
    /// or "not-indexed" (no symbol of that name is stored).
    pub reason: String,
    pub to_name: String,
    /// The symbols that may have made the reference.
    pub callers: Vec<SymbolRow>,
    /// The symbols it may mean.
    pub targets: Vec<SymbolRow>,
}

#[derive(Debug)]
pub struct EdgeRow {
    pub neighbor_id: String,
    pub to_name: String,
    pub edge_type: String,
    pub confidence: f64,
    /// The build calls the relationship structurally unlikely without excluding it.
    pub qualified: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GraphNodeRow {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GraphEdgeRow {
    pub id: String,
    pub source: String,
    pub target: String,
    pub edge_type: String,
    pub confidence: f64,
    pub cross_file: bool,
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

/// Held while one writer works on a repository. See
/// [`SqliteStore::lock_repository`].
pub struct RepositoryLock {
    // Declared first so the file is released before the next local waiter runs.
    _file: Option<File>,
    _local: tokio::sync::OwnedMutexGuard<()>,
}

#[derive(Clone, Debug)]
pub struct SqliteStore {
    pool: SqlitePool,
    db_file: Option<PathBuf>,
    writer_locks: Arc<Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>>,
    /// In a read view, the writable pool that observations are appended to.
    observations: Option<SqlitePool>,
}

impl SqliteStore {
    /// Raw pool access for in-crate tests that assert on schema-level rows for
    /// which no read-side API exists yet. Not part of the production surface.
    #[cfg(test)]
    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.pool
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SchemaColumn {
    pub name: String,
    pub column_type: String,
    pub not_null: bool,
    pub primary_key: bool,
}

#[derive(Debug, Clone)]
pub struct SchemaRelation {
    pub name: String,
    pub is_view: bool,
    pub columns: Vec<SchemaColumn>,
    pub count: Option<i64>,
}

/// Everything one version of an ADR document declares, written as a unit.
pub struct AdrVersion {
    /// The open version this one supersedes, if the document changed.
    pub replaces: Option<Uuid>,
    pub document: AdrDocument,
    pub decision: Option<crate::domain::entities::Decision>,
    pub constraints: Vec<crate::domain::entities::Constraint>,
    pub claims: Vec<(
        crate::domain::entities::Claim,
        crate::domain::entities::EvidenceAnchor,
    )>,
    pub code_links: Vec<crate::domain::entities::DecisionCodeLink>,
    /// (entity name, entity type) mentioned by the decision.
    pub mentions: Vec<(String, &'static str)>,
}

#[derive(Debug, Clone)]
pub struct TemporalEdge {
    pub id: Uuid,
    pub edge_type: String,
    pub source_id: String,
    pub source_type: String,
    pub target_id: String,
    pub target_type: String,
    pub valid_from: String,
    pub valid_to: Option<String>,
    pub ingested_at: String,
    pub confidence: f64,
    pub evidence_refs: Vec<Uuid>,
}

/// Embedding and ingestion coverage data returned by `index_status_counts`.
#[derive(Debug, Clone)]
pub struct IndexStatusCounts {
    pub adrs_total: i64,
    pub adrs_last_ingested_at: Option<String>,
    pub decisions_total: i64,
    pub decisions_embedded: i64,
    pub decisions_last_ingested_at: Option<String>,
    pub constraints_total: i64,
    pub constraints_last_ingested_at: Option<String>,
    pub episodes_total: i64,
    pub episodes_last_ingested_at: Option<String>,
    pub commits_total: i64,
    pub commits_embedded: i64,
    pub commits_last_ingested_at: Option<String>,
    pub prs_total: i64,
    pub prs_last_ingested_at: Option<String>,
    pub symbols_total: i64,
    pub symbols_last_ingested_at: Option<String>,
    pub files_total: i64,
    pub files_last_ingested_at: Option<String>,
}

fn sqlite_limit(limit: Option<usize>) -> i64 {
    limit
        .map(|value| value.min(i64::MAX as usize) as i64)
        .unwrap_or(-1)
}

fn within_budget(count: usize, limit: Option<usize>) -> bool {
    limit.map(|value| count < value).unwrap_or(true)
}


// ---------------------------------------------------------------------------
// Submodules - one file per query family; every file extends `SqliteStore`
// with an inherent impl block.
// ---------------------------------------------------------------------------

mod adrs;
mod bazel;
mod build;
mod call_paths;
mod claims;
mod decisions;
mod embeddings;
mod entities;
mod episodes;
mod git;
mod graph;
mod reconcile;
mod repositories;
mod search;
mod symbols;
mod tool_support;

pub use bazel::{
    BazelAffected, BazelCapture, BazelConfiguration, BazelImpact, BazelRecorded, BazelRelation, BazelTarget,
    DEPENDENCY_ATTRIBUTES, KIND_EXTERNAL, KIND_TARGET, KIND_UNKNOWN, MEMBER_ATTRIBUTES,
};
pub use build::{
    is_attributed, AffectedPackage, BuildImpact, BuildPackage, BuildRecorded, BuildRelationships, BuildTarget,
    BuildUnit, OwnedFile, PackageOverview, TopologyInput,
};
pub use episodes::{EpisodeWriter, NewEpisode, Statement};
pub use tool_support::RetractionNote;

#[cfg(test)]
mod tests;

/// Wait for an exclusive OS lock on the file named `<db><suffix>`.
async fn lock_beside(db: &std::path::Path, suffix: &str, what: &str) -> Result<File, Error> {
    let mut path = db.to_path_buf().into_os_string();
    path.push(suffix);
    tokio::task::spawn_blocking(move || -> std::io::Result<File> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        file.lock()?;
        Ok(file)
    })
    .await
    .map_err(|e| Error::Other(e.into()))?
    .map_err(|e| Error::Other(anyhow::anyhow!("{what} lock: {e}")))
}

impl SqliteStore {
    /// Connect to the SQLite database and enable WAL mode.
    pub async fn connect(url: &str) -> Result<Self, Error> {
        // Another process may hold SQLite's write lock; wait for it.
        let options = SqliteConnectOptions::from_str(url)?
            .busy_timeout(BUSY_TIMEOUT)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1) // single-writer model
            .connect_with(options)
            .await?;

        // Empty for an in-memory database, which no other process can open.
        let file: String =
            sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
                .fetch_one(&pool)
                .await?;
        let db_file = (!file.is_empty()).then(|| PathBuf::from(file));

        // Changing the journal mode fails at once, without waiting, if another
        // process is doing it, so processes starting together take turns.
        let _starting = match &db_file {
            Some(db) => Some(lock_beside(db, ".startup.lock", "startup").await?),
            None => None,
        };
        sqlx::query("PRAGMA journal_mode=WAL")
            .execute(&pool)
            .await?;

        Ok(SqliteStore {
            pool,
            db_file,
            writer_locks: Arc::default(),
            observations: None,
        })
    }

    /// The database as it is now, held for one request that reads more than
    /// once: a commit by any process in between is not seen, so the answer
    /// cannot mix two states. The view reads on its own connection and refuses
    /// writes; freshness observations go to the writable store. Drop it when
    /// the request ends. An in-memory database has no other connection to give,
    /// and is returned as it is.
    pub async fn read_view(self: &Arc<Self>) -> Result<Arc<Self>, Error> {
        let Some(db) = &self.db_file else {
            return Ok(self.clone());
        };
        let options = SqliteConnectOptions::new()
            .filename(db)
            .busy_timeout(BUSY_TIMEOUT)
            .pragma("query_only", "ON");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(options)
            .await?;
        sqlx::query("BEGIN").execute(&pool).await?;
        // A deferred transaction takes its snapshot at the first read.
        sqlx::query("SELECT 1 FROM sqlite_master LIMIT 1")
            .fetch_optional(&pool)
            .await?;
        Ok(Arc::new(SqliteStore {
            pool,
            db_file: self.db_file.clone(),
            writer_locks: self.writer_locks.clone(),
            observations: Some(self.pool.clone()),
        }))
    }

    /// Take the writer lock of one repository. Every operation that reads its
    /// stored state and writes from what it read holds this guard, so two runs
    /// cannot both act on the same "before".
    ///
    /// SQLite's own write lock covers the whole database and only as long as a
    /// transaction, too wide and too short for a run that parses between its
    /// read and its write. The guard is therefore an OS lock on a file beside
    /// the database: it spans processes and is released if one dies.
    pub async fn lock_repository(&self, repo_id: Uuid) -> Result<RepositoryLock, Error> {
        let lock = self
            .writer_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(repo_id)
            .or_default()
            .clone();
        // Queue within the process first, so waiters do not occupy threads.
        let local = lock.lock_owned().await;
        let file = match &self.db_file {
            None => None,
            Some(db) => Some(lock_beside(db, &format!(".{repo_id}.lock"), "repository").await?),
        };
        Ok(RepositoryLock {
            _file: file,
            _local: local,
        })
    }

    /// Begin a transaction that will write. It takes SQLite's write lock
    /// first: one that reads and then upgrades fails at once, ignoring the
    /// busy timeout, if another process has written in between.
    async fn begin_write(&self) -> Result<Transaction<'_, Sqlite>, Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE repositories SET id = id WHERE 0")
            .execute(&mut *tx)
            .await?;
        Ok(tx)
    }

    /// Run all pending migrations from the `migrations/` directory.
    pub async fn run_migrations(&self) -> Result<(), Error> {
        // sqlx does not serialize migrators of one SQLite file, and processes
        // that start together would apply the same migration twice.
        let _migrating = match &self.db_file {
            Some(db) => Some(lock_beside(db, ".startup.lock", "startup").await?),
            None => None,
        };
        sqlx::migrate!("./migrations")
            .run(&self.pool)
            .await
            .map_err(|e| Error::Migration(e.to_string()))?;
        Ok(())
    }

}

// ---------------------------------------------------------------------------
// Row conversion helper
// ---------------------------------------------------------------------------

fn row_to_adr(r: &sqlx::sqlite::SqliteRow) -> Result<AdrDocument, Error> {
    let id_str: String = r.get("id");
    let repo_id_str: String = r.get("repo_id");
    let supersedes_json: String = r.get("supersedes");
    let file_mentions_json: String = r.get("file_mentions");
    let service_mentions_json: String = r.get("service_mentions");
    let module_mentions_json: String = r.get("module_mentions");

    Ok(AdrDocument {
        id: Uuid::parse_str(&id_str).map_err(|e| Error::Parse(e.to_string()))?,
        repo_id: Uuid::parse_str(&repo_id_str).map_err(|e| Error::Parse(e.to_string()))?,
        adr_id: r.get("adr_id"),
        title: r.get("title"),
        status: AdrStatus::from_str(r.get::<&str, _>("status")),
        date: r.get("date"),
        context: r.get("context"),
        decision: r.get("decision"),
        consequences: r.get("consequences"),
        supersedes: serde_json::from_str(&supersedes_json).unwrap_or_default(),
        superseded_by: r.get("superseded_by"),
        file_mentions: serde_json::from_str(&file_mentions_json).unwrap_or_default(),
        service_mentions: serde_json::from_str(&service_mentions_json).unwrap_or_default(),
        module_mentions: serde_json::from_str(&module_mentions_json).unwrap_or_default(),
        source_uri: r.get("source_uri"),
        effective_from: r.get("effective_from"),
        effective_to: r.get("effective_to"),
        valid_from: r.get("valid_from"),
        valid_to: r.get("valid_to"),
        ingested_at: r.get("ingested_at"),
        source_time: r.get("source_time"),
        confidence: r.get("confidence"),
    })
}

fn row_to_temporal_edge(r: &sqlx::sqlite::SqliteRow) -> Result<TemporalEdge, Error> {
    let evidence_refs_json: String = r.get("evidence_refs");
    let evidence_refs = serde_json::from_str::<Vec<String>>(&evidence_refs_json)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|id| Uuid::parse_str(&id).ok())
        .collect();

    Ok(TemporalEdge {
        id: Uuid::parse_str(r.get::<&str, _>("id")).map_err(|e| Error::Parse(e.to_string()))?,
        edge_type: r.get("edge_type"),
        source_id: r.get("source_id"),
        source_type: r.get("source_type"),
        target_id: r.get("target_id"),
        target_type: r.get("target_type"),
        valid_from: r.get("valid_from"),
        valid_to: r.get("valid_to"),
        ingested_at: r.get("ingested_at"),
        confidence: r.get("confidence"),
        evidence_refs,
    })
}

// ---------------------------------------------------------------------------
// Communities
// ---------------------------------------------------------------------------

/// A row selecting `id, adr_id, episode_id, title, status, text, valid_from,
/// valid_to, confidence` of a decision.
pub(crate) fn decision_summary(row: &sqlx::sqlite::SqliteRow) -> DecisionSummary {
    DecisionSummary {
        id: row.get("id"),
        adr_id: row.get("adr_id"),
        episode_id: row.get("episode_id"),
        title: row.get("title"),
        status: row.get("status"),
        superseded_by: Vec::new(),
        text: row.get("text"),
        valid_from: row.get("valid_from"),
        valid_to: row.get("valid_to"),
        confidence: row.get("confidence"),
    }
}

async fn count_query(
    pool: &SqlitePool,
    query: &str,
    repo_id: Uuid,
    bind_repo_twice: bool,
) -> Result<i64, Error> {
    let mut query = sqlx::query(query).bind(repo_id.to_string());
    if bind_repo_twice {
        query = query.bind(repo_id.to_string());
    }
    let row = query.fetch_one(pool).await?;
    Ok(row.get("count"))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
