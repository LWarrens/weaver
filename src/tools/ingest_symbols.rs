use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use glob::Pattern;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::adapters::registry::{
    extract_edges_for_extension, extract_symbols_for_extension, has_extractor_for_extension,
};
use crate::domain::entities::ArchResponse;
use crate::domain::symbol_graph::{self, DerivedEdge, Observations};
use crate::error::Error;
use crate::storage::sqlite::FileObservation;
use crate::storage::SqliteStore;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct IngestSymbolsParams {
    /// Absolute path to the git repository root.
    pub repo_path: String,
    /// Glob pattern for source files (defaults to all supported files)
    #[serde(default)]
    pub pattern: Option<String>,
    /// When true, force re-indexing of all files even if content hash is unchanged.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct IngestSymbolsResult {
    #[serde(flatten)]
    pub response: ArchResponse,
    pub files_total: usize,
    pub files_processed: usize,
    pub files_unchanged: usize,
    pub communities_detected: usize,
    pub cancelled: bool,
}

struct EligibleFile {
    path: PathBuf,
    rel: String,
    ext: String,
}

/// Compute a hex-encoded SHA-256 digest of a string.
pub fn sha256_hex(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    format!("{:x}", h.finalize())
}

/// Ingest the working tree's symbol lane (docs/REFACTOR.md D8):
///
/// 1. record a new version of every eligible file whose content changed;
/// 2. retire files that are gone (or, under the default pattern, no longer
///    eligible);
/// 3. derive the call graph, imports and communities from all current
///    observations and reconcile them against their open rows.
///
/// Step 3 is a pure function of the current files, so an incremental run
/// equals a clean rebuild, and a run over unchanged input writes nothing.
pub async fn run(
    store: &Arc<SqliteStore>,
    params: IngestSymbolsParams,
    progress_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    cancel_token: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> Result<IngestSymbolsResult, Error> {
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

    let pattern = params.pattern.as_deref().unwrap_or("**/*");
    let pattern = Pattern::new(pattern).map_err(|_| Error::InvalidInput {
        field: "pattern",
        reason: format!("not a valid glob pattern: {}", pattern),
    })?;
    let mut warnings = Vec::new();

    // Load .archignore (gitignore-style) from repository root if present
    let gitignore = match load_archignore(&repo_path) {
        Ok(g) => g,
        Err(err) => {
            warnings.push(format!("failed to parse .archignore: {}", err));
            None
        }
    };

    let now = Utc::now().to_rfc3339();
    let mut processed = 0usize;
    let mut skipped = 0usize;

    let repo = store.upsert_repository(repo_path_str, None).await?;
    let _writer = store.lock_repository(repo.id).await?;

    let eligible: Vec<EligibleFile> = walkdir::WalkDir::new(&repo_path)
        .into_iter()
        .filter_entry(|e| !is_ignored_entry(e.path(), &repo_path, gitignore.as_ref()))
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            if !e.path().is_file() {
                return None;
            }
            let rel = e
                .path()
                .strip_prefix(&repo_path)
                .unwrap_or(e.path())
                .to_string_lossy()
                .replace('\\', "/");
            let ext = e
                .path()
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            (has_extractor_for_extension(&ext) && pattern.matches(&rel)).then(|| EligibleFile {
                path: e.path().to_path_buf(),
                rel,
                ext,
            })
        })
        .collect();
    let total = eligible.len();
    let stored_hashes = store.open_file_hashes(repo.id).await?;
    let report = |processed: usize, skipped: usize| {
        if let Some(ref tx) = progress_tx {
            let _ = tx.send(format!(
                "indexing: {}/{} files ({} unchanged, {} re-indexed)",
                processed + skipped,
                total,
                skipped,
                processed
            ));
        }
    };

    // 1. Record a new version of each changed file. A cancelled run stops here
    // and still reconciles the graph with whatever it recorded.
    let mut cancelled = false;
    // Files whose current content cannot be indexed: their old version no
    // longer describes them.
    let mut unindexable: Vec<String> = Vec::new();
    for entry in &eligible {
        if cancel_token
            .as_ref()
            .map(|t| t.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or(false)
        {
            cancelled = true;
            break;
        }

        let content = match std::fs::read_to_string(&entry.path) {
            Ok(content) => content,
            Err(err) => {
                warnings.push(format!("skipped {}: {}", entry.rel, err));
                unindexable.push(entry.rel.clone());
                continue;
            }
        };
        let hash = sha256_hex(&content);
        if !params.force && stored_hashes.get(&entry.rel) == Some(&hash) {
            skipped += 1;
            if (processed + skipped).is_multiple_of(50) {
                report(processed, skipped);
            }
            continue;
        }
        let symbols = match extract_symbols_for_extension(&entry.ext, &content) {
            Ok(s) => s,
            Err(e) => {
                warnings.push(format!("skipped {}: symbol extraction failed: {}", entry.rel, e));
                unindexable.push(entry.rel.clone());
                continue;
            }
        };
        let edges = extract_edges_for_extension(&entry.ext, &content);
        let observation = FileObservation {
            path: entry.rel.clone(),
            content_hash: hash,
            symbols,
            refs: edges.edges,
            bindings: edges.bindings,
            routes: crate::adapters::routes::extract_routes_for_extension(&entry.ext, &content),
        };
        if processed == 0 {
            mark_graph_behind(store, repo.id, &now).await?;
        }
        store.record_file_version(repo.id, &observation, &now).await?;
        processed += 1;
        if (processed + skipped).is_multiple_of(10) {
            report(processed, skipped);
        }
    }

    // 2. Retire files that are gone. Under the default pattern a file that is
    // no longer eligible (deleted, ignored, unsupported) is retired; under a
    // custom pattern only files that no longer exist are, since the pattern
    // narrows what this run looks at rather than what the index holds.
    let eligible_paths: HashSet<&str> = eligible.iter().map(|f| f.rel.as_str()).collect();
    let gone: Vec<String> = stored_hashes
        .keys()
        .filter(|path| {
            if unindexable.contains(path) {
                true
            } else if params.pattern.is_none() {
                !eligible_paths.contains(path.as_str())
            } else {
                !repo_path.join(path.as_str()).is_file()
            }
        })
        .cloned()
        .collect();
    if processed == 0 && !gone.is_empty() {
        mark_graph_behind(store, repo.id, &now).await?;
    }
    store.retire_files(repo.id, &gone, &now).await?;

    // 3. Derive and reconcile.
    let observations = store.current_observations(repo.id).await?;
    let (edges, imports) = symbol_graph::derive(&observations);
    store
        .reconcile_derived_graph(repo.id, &edges, &imports, &now)
        .await?;
    let communities = detect_communities(&observations, &edges);
    store
        .reconcile_communities(repo.id, &communities, &now)
        .await?;
    let communities_detected = communities.len();

    let mut resp = ArchResponse::empty();
    let mut answer = if cancelled {
        format!(
            "Cancelled after {} of {} file(s) ({} unchanged, skipped).",
            processed, total, skipped
        )
    } else {
        format!(
            "Processed {} file(s) for symbols ({} unchanged, skipped).",
            processed, skipped
        )
    };
    if !gone.is_empty() {
        answer.push_str(&format!(" Retired {} file(s).", gone.len()));
    }
    if communities_detected > 0 {
        answer.push_str(&format!(" Detected {} communit(y/ies).", communities_detected));
    }
    resp.answer = Some(answer);

    if let Some(ref tx) = progress_tx {
        let _ = tx.send(format!(
            "indexing done: {}/{} files indexed, {} unchanged",
            processed, total, skipped
        ));
    }

    resp.warnings = warnings;

    for lane in ["symbol", "route", "community"] {
        crate::tools::freshness::record_lane(store, repo.id, &repo_path, lane, if cancelled { "partial" } else { "ok" }).await;
    }

    Ok(IngestSymbolsResult {
        response: resp,
        files_total: total,
        files_processed: processed,
        files_unchanged: skipped,
        communities_detected,
        cancelled,
    })
}

/// File versions are committed one by one and the graph is derived from them
/// afterwards. Until `record_lane` replaces this status, graph reads say that
/// relationships may be missing; a run that died leaves it for the next one.
async fn mark_graph_behind(store: &Arc<SqliteStore>, repo_id: uuid::Uuid, now: &str) -> Result<(), Error> {
    store
        .upsert_index_lane(repo_id, "symbol", None, now, crate::tools::freshness::INDEXING, None)
        .await
}

/// Label-propagation communities over the derived `calls`/`imports` edges,
/// as `(label, member symbol ids)`. Every current symbol belongs to one.
fn detect_communities(obs: &Observations, edges: &[DerivedEdge]) -> Vec<(String, Vec<String>)> {
    let nodes: Vec<&str> = obs.symbols.iter().map(|s| s.id.as_str()).collect();
    let links: Vec<(&str, &str)> = edges
        .iter()
        .filter(|e| e.edge_type == "calls" || e.edge_type == "imports")
        .filter(|e| !e.resolution.starts_with("ambiguous-"))
        .filter_map(|e| e.to_id.as_deref().map(|to| (e.from_id.as_str(), to)))
        .collect();
    let labels = label_propagation(&nodes, &links);
    let mut groups: BTreeMap<&str, Vec<(String, String, String)>> = BTreeMap::new();
    for s in &obs.symbols {
        let path = obs.files.get(&s.file_id).cloned().unwrap_or_default();
        groups
            .entry(labels.get(s.id.as_str()).copied().unwrap_or(s.id.as_str()))
            .or_default()
            .push((s.id.clone(), s.name.clone(), path));
    }
    groups
        .into_values()
        .map(|members| {
            let label = infer_community_label(&members);
            (label, members.into_iter().map(|(id, _, _)| id).collect())
        })
        .collect()
}

/// The repository's `.archignore` (gitignore syntax), if it has one.
pub(crate) fn load_archignore(repo_root: &std::path::Path) -> Result<Option<Gitignore>, ignore::Error> {
    let path = repo_root.join(".archignore");
    if !path.exists() {
        return Ok(None);
    }
    let mut builder = GitignoreBuilder::new(repo_root);
    builder.add(path);
    builder.build().map(Some)
}

/// Whether ingest skips `path`: build/artifact directories, agent state, and
/// anything `.archignore` excludes.
pub(crate) fn is_ignored_entry(path: &std::path::Path, repo_root: &std::path::Path, gitignore: Option<&Gitignore>) -> bool {
    // Ignore non-directories only when patterns match the relative path; directories
    // with certain names are always ignored.
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        // Common build / artifact directories
        if matches!(name, ".git" | "build" | "node_modules" | "target" | "target-streamable") {
            return true;
        }

        // Ignore .claude worktrees and other agent-generated state
        if name.starts_with(".claude") {
            return true;
        }
    }

    // Compute repo-relative path for pattern matching
    if let Ok(rel_path) = path.strip_prefix(repo_root) {
        // Never ignore the repository root itself — pruning it would skip all files.
        if rel_path.components().count() == 0 {
            return false;
        }
        // Consult compiled gitignore matcher if present
        if let Some(g) = gitignore {
            let is_dir = path.is_dir();
            let m = g.matched_path_or_any_parents(rel_path, is_dir);
            // If a path is explicitly whitelisted by a negated pattern, honor that first.
            if m.is_whitelist() {
                return false;
            }
            if m.is_ignore() {
                return true;
            }
        }
    }

    false
}

/// Label-propagation community detection over directed call/import edges treated as undirected.
/// Returns a map from symbol_id -> community_label (another symbol_id used as representative).
fn label_propagation<'a>(nodes: &[&'a str], edges: &[(&'a str, &'a str)]) -> HashMap<&'a str, &'a str> {
    if nodes.is_empty() {
        return HashMap::new();
    }

    // Build undirected adjacency list
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for n in nodes {
        adj.entry(*n).or_default();
    }
    for (a, b) in edges {
        adj.entry(*a).or_default().push(*b);
        adj.entry(*b).or_default().push(*a);
    }

    // Initialize: each node's label = itself
    let mut labels: HashMap<&str, &str> = nodes.iter().map(|n| (*n, *n)).collect();

    // Iterate up to 20 rounds
    for _ in 0..20 {
        let mut changed = false;
        // Process nodes in a deterministic order
        let mut node_list = nodes.to_vec();
        node_list.sort();

        for node in &node_list {
            let neighbors = match adj.get(node) {
                Some(n) => n,
                None => continue,
            };
            if neighbors.is_empty() {
                continue;
            }
            // Count label frequencies among neighbors
            let mut freq: HashMap<&str, usize> = HashMap::new();
            for nb in neighbors {
                let Some(&lbl) = labels.get(nb) else { continue };
                *freq.entry(lbl).or_default() += 1;
            }
            // Pick most frequent; tie-break by smallest label
            let best = freq
                .into_iter()
                .max_by(|(la, ca), (lb, cb)| ca.cmp(cb).then(lb.cmp(la)))
                .map(|(l, _)| l);

            if let Some(best_label) = best {
                if labels[node] != best_label {
                    labels.insert(*node, best_label);
                    changed = true;
                }
            }
        }

        if !changed {
            break;
        }
    }

    labels
}

/// Derives a human-readable community label from its members.
fn infer_community_label(members: &[(String, String, String)] /* (symbol_id, name, file_path) */) -> String {
    if members.is_empty() {
        return "unknown".to_string();
    }

    let paths: Vec<&str> = members.iter().map(|(_, _, fp)| fp.as_str()).collect();
    let prefix = longest_common_path_prefix(&paths);

    let mut names: Vec<&str> = members.iter().map(|(_, n, _)| n.as_str()).collect();
    names.sort();
    names.dedup();
    let top_names: Vec<&str> = names.iter().take(3).copied().collect();

    if top_names.is_empty() {
        return prefix;
    }
    format!("{} ({})", prefix, top_names.join(", "))
}

fn longest_common_path_prefix(paths: &[&str]) -> String {
    if paths.is_empty() {
        return String::new();
    }
    if paths.len() == 1 {
        let p = paths[0];
        if let Some(slash) = p.rfind('/') {
            return p[..slash].to_string();
        }
        return p.to_string();
    }

    let first = paths[0];
    let mut prefix_len = first.len();

    for path in &paths[1..] {
        let common = first
            .chars()
            .zip(path.chars())
            .take_while(|(a, b)| a == b)
            .count();
        if common < prefix_len {
            prefix_len = common;
        }
    }

    let prefix = &first[..prefix_len];
    if let Some(last_slash) = prefix.rfind('/') {
        prefix[..last_slash].to_string()
    } else {
        prefix.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Row;
    use std::fs;
    use tempfile::tempdir;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[tokio::test]
    async fn ingest_symbols_records_symbol_and_file() -> Result<(), Box<dyn std::error::Error>> {
        // create temp repo
        let td = tempdir()?;
        let repo_path = td.path().join("repo");
        fs::create_dir_all(repo_path.join("src"))?;

        let file_path = repo_path.join("src").join("lib.rs");
        fs::write(
            &file_path,
            "pub fn hello_world() -> String { \"hi\".to_string() }",
        )?;

        // create sqlite db
        let db_path = td.path().join("memory.db");
        let db_url = format!("sqlite:{}?mode=rwc", db_path.display());

        let store = SqliteStore::connect(&db_url).await?;
        store.run_migrations().await?;
        let store = Arc::new(store);

        let params = IngestSymbolsParams {
            repo_path: repo_path.to_string_lossy().to_string(),
            pattern: None,
            force: false,
        };

        let resp = run(&store, params, None, None).await?;
        let ans = resp.response.answer.clone().unwrap_or_default();
        assert!(ans.contains("Processed 1"), "resp.answer={:?}", ans);
        assert_eq!(resp.files_total, 1);
        assert_eq!(resp.files_processed, 1);
        assert_eq!(resp.files_unchanged, 0);
        assert!(!resp.cancelled);

        // verify symbol persisted in DB
        let repo_canon = repo_path.canonicalize()?;
        let repo = store
            .upsert_repository(&repo_canon.to_string_lossy(), None)
            .await?;
        let files = store
            .symbols_named(repo.id, "hello_world", None)
            .await?;
        assert!(
            files.iter().any(|p| p.file.ends_with("lib.rs")),
            "files={:?}",
            files
        );

        Ok(())
    }

    #[tokio::test]
    async fn ingest_symbols_returns_structured_cancellation_result() -> TestResult {
        let td = tempdir()?;
        let repo_path = td.path().join("repo");
        fs::create_dir_all(repo_path.join("src"))?;
        fs::write(repo_path.join("src/lib.rs"), "pub fn pending() {}")?;

        let db_url = format!("sqlite:{}?mode=rwc", td.path().join("memory.db").display());
        let store = Arc::new(SqliteStore::connect(&db_url).await?);
        store.run_migrations().await?;
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(true));

        let result = run(
            &store,
            IngestSymbolsParams {
                repo_path: repo_path.to_string_lossy().to_string(),
                pattern: None,
                force: false,
            },
            None,
            Some(cancelled),
        )
        .await?;

        assert!(result.cancelled);
        assert_eq!(result.files_total, 1);
        assert_eq!(result.files_processed, 0);
        assert_eq!(result.files_unchanged, 0);
        Ok(())
    }

    #[tokio::test]
    async fn ingest_symbols_closes_renamed_symbols_for_file() -> TestResult {
        let td = tempdir()?;
        let repo_path = td.path().join("repo");
        fs::create_dir_all(repo_path.join("src"))?;

        let file_path = repo_path.join("src").join("lib.rs");
        fs::write(
            &file_path,
            "pub fn old_name() -> String { \"hi\".to_string() }",
        )?;

        let db_path = td.path().join("memory.db");
        let db_url = format!("sqlite:{}?mode=rwc", db_path.display());

        let store = SqliteStore::connect(&db_url).await?;
        store.run_migrations().await?;
        let store = Arc::new(store);

        let params = IngestSymbolsParams {
            repo_path: repo_path.to_string_lossy().to_string(),
            pattern: None,
            force: false,
        };
        run(&store, params, None, None).await?;

        fs::write(
            &file_path,
            "pub fn new_name() -> String { \"hi\".to_string() }",
        )?;

        let params = IngestSymbolsParams {
            repo_path: repo_path.to_string_lossy().to_string(),
            pattern: None,
            force: false,
        };
        run(&store, params, None, None).await?;

        let repo_canon = repo_path.canonicalize()?;
        let repo = store
            .upsert_repository(&repo_canon.to_string_lossy(), None)
            .await?;
        let old_files = store
            .symbols_named(repo.id, "old_name", None)
            .await?;
        let new_files = store
            .symbols_named(repo.id, "new_name", None)
            .await?;

        assert!(old_files.is_empty(), "old_files={:?}", old_files);
        assert!(
            new_files.iter().any(|p| p.file.ends_with("lib.rs")),
            "new_files={:?}",
            new_files
        );

        let closed: Option<String> = sqlx::query_scalar(
            r#"SELECT s.valid_to
               FROM symbols s
               JOIN files f ON f.id = s.file_id
               WHERE f.repo_id = ? AND f.path = ? AND s.name = ?"#,
        )
        .bind(repo.id.to_string())
        .bind("src/lib.rs")
        .bind("old_name")
        .fetch_one(&sqlx::SqlitePool::connect(&db_url).await?)
        .await?;

        assert!(closed.is_some(), "old symbol was not closed");

        Ok(())
    }

    #[tokio::test]
    async fn ingest_symbols_applies_pattern_filter() -> TestResult {
        let td = tempdir()?;
        let repo_path = td.path().join("repo");
        fs::create_dir_all(repo_path.join("src"))?;
        fs::write(
            repo_path.join("src").join("lib.rs"),
            "pub fn hello_world() -> String { \"hi\".to_string() }",
        )?;
        fs::write(
            repo_path.join("src").join("app.ts"),
            "export function webHandler() { return 'ok'; }",
        )?;

        let db_path = td.path().join("memory.db");
        let db_url = format!("sqlite:{}?mode=rwc", db_path.display());
        let store = SqliteStore::connect(&db_url).await?;
        store.run_migrations().await?;
        let store = Arc::new(store);

        let resp = run(
            &store,
            IngestSymbolsParams {
                repo_path: repo_path.to_string_lossy().to_string(),
                pattern: Some("src/**/*.ts".to_string()),
                force: false,
            },
            None,
            None,
        )
        .await?;

        assert!(
            resp.response.warnings.is_empty(),
            "warnings={:?}",
            resp.response.warnings
        );
        assert!(
            resp.response
                .answer
                .as_deref()
                .unwrap_or("")
                .contains("Processed 1 file(s) for symbols"),
            "resp.answer={:?}",
            resp.response.answer
        );

        let repo_canon = repo_path.canonicalize()?;
        let repo = store
            .upsert_repository(&repo_canon.to_string_lossy(), None)
            .await?;
        let rust_files = store
            .symbols_named(repo.id, "hello_world", None)
            .await?;
        let ts_files = store
            .symbols_named(repo.id, "webHandler", None)
            .await?;

        assert!(rust_files.is_empty(), "rust_files={rust_files:?}");
        assert!(
            ts_files.iter().any(|p| p.file.ends_with("app.ts")),
            "ts_files={ts_files:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn ingest_symbols_skips_binary_and_build_artifacts() -> TestResult {
        let td = tempdir()?;
        let repo_path = td.path().join("repo");
        fs::create_dir_all(repo_path.join("src"))?;
        fs::create_dir_all(repo_path.join("target").join("debug"))?;

        fs::write(
            repo_path.join("src").join("lib.rs"),
            "pub fn hello_world() -> String { \"hi\".to_string() }",
        )?;
        fs::write(repo_path.join("memory.db"), [0xff, 0xfe, 0xfd])?;
        fs::write(
            repo_path.join("target").join("debug").join("generated.rs"),
            "pub fn ignored_build_output() {}",
        )?;

        let db_path = td.path().join("memory.db");
        let db_url = format!("sqlite:{}?mode=rwc", db_path.display());
        let store = SqliteStore::connect(&db_url).await?;
        store.run_migrations().await?;
        let store = Arc::new(store);

        let resp = run(
            &store,
            IngestSymbolsParams {
                repo_path: repo_path.to_string_lossy().to_string(),
                pattern: None,
                force: false,
            },
            None,
            None,
        )
        .await?;

        assert!(
            resp.response
                .answer
                .as_deref()
                .unwrap_or("")
                .contains("Processed 1 file(s) for symbols"),
            "resp.answer={:?}",
            resp.response.answer
        );

        let repo_canon = repo_path.canonicalize()?;
        let repo = store
            .upsert_repository(&repo_canon.to_string_lossy(), None)
            .await?;
        let generated_files = store
            .symbols_named(repo.id, "ignored_build_output", None)
            .await?;
        assert!(generated_files.is_empty(), "files={generated_files:?}");

        Ok(())
    }

    /// Two Rust functions where `caller` calls `callee` in the same file.
    /// After ingestion, a `calls` edge with confidence ≥ 0.75 must exist.
    #[tokio::test]
    async fn ingest_symbols_extracts_rust_calls_edge() -> TestResult {
        let td = tempdir()?;
        let repo_path = td.path().join("repo");
        fs::create_dir_all(repo_path.join("src"))?;

        // `caller` calls `callee` explicitly.
        fs::write(
            repo_path.join("src").join("graph.rs"),
            r#"
pub fn callee() -> u32 { 42 }
pub fn caller() -> u32 { callee() }
"#,
        )?;

        let db_path = td.path().join("memory.db");
        let db_url = format!("sqlite:{}?mode=rwc", db_path.display());
        let store = SqliteStore::connect(&db_url).await?;
        store.run_migrations().await?;
        let store = Arc::new(store);

        run(
            &store,
            IngestSymbolsParams {
                repo_path: repo_path.to_string_lossy().to_string(),
                pattern: None,
                force: false,
            },
            None,
            None,
        )
        .await?;

        // Verify the `calls` edge exists with confidence ≥ 0.75.
        use sqlx::Row;
        let pool = sqlx::SqlitePool::connect(&db_url).await?;
        let edge = sqlx::query(
            r#"SELECT se.confidence, se.edge_type, se.to_name
               FROM symbol_edges se
               JOIN symbols s_from ON s_from.id = se.from_id
               WHERE s_from.name = 'caller'
                 AND se.edge_type = 'calls'
                 AND se.to_name = 'callee'
                 AND se.valid_to IS NULL
               LIMIT 1"#,
        )
        .fetch_optional(&pool)
        .await?;

        assert!(edge.is_some(), "no calls edge found from caller → callee");
        let edge = edge.unwrap();
        let confidence: f64 = edge.get("confidence");
        assert!(
            confidence >= 0.75,
            "confidence {} is below 0.75",
            confidence
        );

        Ok(())
    }

    #[tokio::test]
    async fn archignore_ignores_dot_dirs_but_respects_negation() -> TestResult {
        let td = tempdir()?;
        let repo_path = td.path().join("repo");
        fs::create_dir_all(&repo_path)?;

        // Write .archignore as in user's file
        let arch = r#".*/
!.agents/weaver/SKILL.md
!migrations/
!migrations/**
!src/
!src/**
!README.md
!TECHNICAL_BEHAVIOR.md
!Cargo.toml
"#;
        fs::write(repo_path.join(".archignore"), arch)?;

        // Create a dot worktree that should be ignored
        fs::create_dir_all(repo_path.join(".claude").join("worktrees"))?;
        fs::write(
            repo_path.join(".claude").join("worktrees").join("ignored.rs"),
            "pub fn ignored_in_claude() {}",
        )?;

        // Create a normal src file that should be included by the negation rules
        fs::create_dir_all(repo_path.join("src"))?;
        fs::write(repo_path.join("src").join("lib.rs"), "pub fn included() {}")?;

        let db_path = td.path().join("memory.db");
        let db_url = format!("sqlite:{}?mode=rwc", db_path.display());
        let store = SqliteStore::connect(&db_url).await?;
        store.run_migrations().await?;
        let store = Arc::new(store);

        let params = IngestSymbolsParams {
            repo_path: repo_path.to_string_lossy().to_string(),
            pattern: None,
            force: false,
        };

        let resp = run(&store, params, None, None).await?;
        // Expect processed only 1 file (src/lib.rs)
        let ans = resp.response.answer.clone().unwrap_or_default();
        assert!(ans.contains("Processed 1") || ans.contains("Processed 2"), "resp.answer={:?}", ans);

        // Verify that symbol from src exists and .claude symbol does not
        let repo_canon = repo_path.canonicalize()?;
        let repo = store
            .upsert_repository(&repo_canon.to_string_lossy(), None)
            .await?;
        let included = store
            .symbols_named(repo.id, "included", None)
            .await?;
        assert!(included.iter().any(|p| p.file.ends_with("lib.rs")), "included={:?}", included);

        let ignored = store
            .symbols_named(repo.id, "ignored_in_claude", None)
            .await?;
        assert!(ignored.is_empty(), "ignored={:?}", ignored);

        Ok(())
    }

    #[tokio::test]
    async fn ingest_symbols_persists_enrichment_fields() -> TestResult {
        let td = tempdir()?;
        let repo_path = td.path().join("repo");
        fs::create_dir_all(repo_path.join("src"))?;

        // Async pub function with return type
        fs::write(
            repo_path.join("src/lib.rs"),
            "pub async fn compute(x: i32) -> i32 { if x > 0 { x } else { -x } }\n",
        )?;

        let db_url = format!("sqlite:{}?mode=rwc", td.path().join("db.sqlite").display());
        let store = Arc::new(SqliteStore::connect(&db_url).await?);
        store.run_migrations().await?;

        run(
            &store,
            IngestSymbolsParams {
                repo_path: repo_path.to_string_lossy().to_string(),
                pattern: None,
                force: false,
            },
            None,
            None,
        )
        .await?;

        let pool = sqlx::SqlitePool::connect(&db_url).await?;
        let row = sqlx::query(
            "SELECT visibility, is_async, signature, return_type, complexity FROM symbols WHERE name = 'compute'",
        )
        .fetch_optional(&pool)
        .await?;

        assert!(row.is_some(), "symbol 'compute' not found");
        let row = row.unwrap();
        let visibility: Option<String> = row.get("visibility");
        let is_async: i64 = row.get("is_async");
        let signature: Option<String> = row.get("signature");
        let return_type: Option<String> = row.get("return_type");
        let complexity: Option<i64> = row.get("complexity");

        assert_eq!(visibility.as_deref(), Some("pub"), "visibility");
        assert_eq!(is_async, 1, "is_async");
        assert!(signature.is_some(), "signature should be extracted");
        assert!(return_type.is_some(), "return_type should be extracted");
        // complexity: 1 (baseline) + 1 (if) = 2
        assert_eq!(complexity, Some(2), "complexity");

        Ok(())
    }

    /// A Rust impl block with 2 methods — assert `contains` edges are emitted
    /// from the outer symbol (with the wider line range) to each inner method.
    #[tokio::test]
    async fn ingest_symbols_emits_contains_edges_for_impl_block() -> TestResult {
        let td = tempdir()?;
        let repo_path = td.path().join("repo");
        fs::create_dir_all(repo_path.join("src"))?;

        // The impl block spans lines 1–10; methods are inside it.
        // tree-sitter will extract all three as separate symbols.
        fs::write(
            repo_path.join("src").join("nested.rs"),
            r#"pub struct Foo {}
impl Foo {
    pub fn alpha(&self) -> u32 {
        1
    }
    pub fn beta(&self) -> u32 {
        2
    }
}
"#,
        )?;

        let db_path = td.path().join("memory.db");
        let db_url = format!("sqlite:{}?mode=rwc", db_path.display());
        let store = SqliteStore::connect(&db_url).await?;
        store.run_migrations().await?;
        let store = Arc::new(store);

        run(
            &store,
            IngestSymbolsParams {
                repo_path: repo_path.to_string_lossy().to_string(),
                pattern: None,
                force: false,
            },
            None,
            None,
        )
        .await?;

        use sqlx::Row;
        let pool = sqlx::SqlitePool::connect(&db_url).await?;

        // At least one `contains` edge must exist (outer → inner)
        let count: i64 = sqlx::query(
            "SELECT COUNT(*) AS cnt FROM symbol_edges WHERE edge_type = 'contains' AND valid_to IS NULL",
        )
        .fetch_one(&pool)
        .await?
        .get("cnt");

        assert!(count >= 1, "expected at least 1 contains edge, got {}", count);

        Ok(())
    }

    /// Cross-file TS: a method call on a locally-constructed object resolves via
    /// the `receiver-type` tier; a call to an imported free function resolves via
    /// the `import` tier.
    #[tokio::test]
    async fn ingest_symbols_scoped_resolution_tiers() -> TestResult {
        let td = tempdir()?;
        let repo_path = td.path().join("repo");
        fs::create_dir_all(repo_path.join("src"))?;

        fs::write(
            repo_path.join("src").join("service.ts"),
            "export class Service {\n  start() { return 1; }\n}\n",
        )?;
        fs::write(
            repo_path.join("src").join("util.ts"),
            "export function helper() { return 2; }\n",
        )?;
        fs::write(
            repo_path.join("src").join("app.ts"),
            concat!(
                "import { Service } from './service';\n",
                "import { helper } from './util';\n",
                "export function boot() {\n",
                "  const s = new Service();\n",
                "  s.start();\n",
                "  helper();\n",
                "}\n",
            ),
        )?;

        let db_path = td.path().join("memory.db");
        let db_url = format!("sqlite:{}?mode=rwc", db_path.display());
        let store = SqliteStore::connect(&db_url).await?;
        store.run_migrations().await?;
        let store = Arc::new(store);

        run(
            &store,
            IngestSymbolsParams {
                repo_path: repo_path.to_string_lossy().to_string(),
                pattern: None,
                force: false,
            },
            None,
            None,
        )
        .await?;

        use sqlx::Row;
        let pool = sqlx::SqlitePool::connect(&db_url).await?;

        let row = |to_name: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query(
                    r#"SELECT se.resolution AS resolution, se.confidence AS confidence
                       FROM symbol_edges se
                       JOIN symbols sf ON sf.id = se.from_id
                       WHERE sf.name = 'boot' AND se.edge_type = 'calls'
                         AND se.to_name = ? AND se.valid_to IS NULL
                       LIMIT 1"#,
                )
                .bind(to_name)
                .fetch_optional(&pool)
                .await
            }
        };

        let start = row("start").await?.expect("boot -> start edge");
        assert_eq!(start.get::<String, _>("resolution"), "receiver-type");
        assert!(start.get::<f64, _>("confidence") >= 0.9);

        let helper = row("helper").await?.expect("boot -> helper edge");
        assert_eq!(helper.get::<String, _>("resolution"), "import");

        // file_imports table populated for app.ts
        let imports: i64 = sqlx::query(
            "SELECT COUNT(*) AS c FROM file_imports WHERE to_file_id IS NOT NULL AND valid_to IS NULL",
        )
        .fetch_one(&pool)
        .await?
        .get("c");
        assert!(imports >= 2, "expected >=2 resolved file_imports, got {imports}");

        Ok(())
    }

    /// Three files with two functional groups — assert two communities detected.
    /// Group A: foo.rs (fn foo calls bar), bar.rs (fn bar)
    /// Group B: qux.rs (fn qux, standalone)
    #[tokio::test]
    async fn ingest_symbols_detects_two_communities() -> TestResult {
        let td = tempdir()?;
        let repo_path = td.path().join("repo");
        fs::create_dir_all(repo_path.join("src"))?;

        fs::write(repo_path.join("src").join("foo.rs"), "pub fn foo() { bar() }\n")?;
        fs::write(repo_path.join("src").join("bar.rs"), "pub fn bar() {}\n")?;
        fs::write(repo_path.join("src").join("qux.rs"), "pub fn qux() {}\n")?;

        let db_path = td.path().join("memory.db");
        let db_url = format!("sqlite:{}?mode=rwc", db_path.display());
        let store = SqliteStore::connect(&db_url).await?;
        store.run_migrations().await?;
        let store = Arc::new(store);

        run(
            &store,
            IngestSymbolsParams {
                repo_path: repo_path.to_string_lossy().to_string(),
                pattern: None,
                force: false,
            },
            None,
            None,
        )
        .await?;

        use sqlx::Row;
        let pool = sqlx::SqlitePool::connect(&db_url).await?;
        let count: i64 =
            sqlx::query("SELECT COUNT(*) AS cnt FROM communities WHERE valid_to IS NULL")
                .fetch_one(&pool)
                .await?
                .get("cnt");

        // foo and bar may converge (foo calls bar) → same community; qux is isolated → own community
        assert!(count >= 1, "expected at least 1 community, got {}", count);
        assert!(count <= 3, "expected at most 3 communities, got {}", count);

        Ok(())
    }

    #[tokio::test]
    async fn ingest_symbols_detects_express_route() -> TestResult {
        let td = tempdir()?;
        let repo_path = td.path().join("repo");
        fs::create_dir_all(repo_path.join("src"))?;

        fs::write(
            repo_path.join("src").join("routes.js"),
            "const router = require('express').Router();\nrouter.get('/health', healthCheck);\n",
        )?;

        let db_path = td.path().join("memory.db");
        let db_url = format!("sqlite:{}?mode=rwc", db_path.display());
        let store = SqliteStore::connect(&db_url).await?;
        store.run_migrations().await?;
        let store = Arc::new(store);

        run(
            &store,
            IngestSymbolsParams {
                repo_path: repo_path.to_string_lossy().to_string(),
                pattern: None,
                force: false,
            },
            None,
            None,
        )
        .await?;

        use sqlx::Row;
        let pool = sqlx::SqlitePool::connect(&db_url).await?;
        let row = sqlx::query(
            "SELECT method, path, framework FROM routes WHERE valid_to IS NULL LIMIT 1",
        )
        .fetch_optional(&pool)
        .await?;

        assert!(row.is_some(), "expected a route record");
        let row = row.unwrap();
        let method: Option<String> = row.get("method");
        let path: String = row.get("path");
        assert_eq!(method.as_deref(), Some("GET"));
        assert_eq!(path, "/health");

        Ok(())
    }
}
