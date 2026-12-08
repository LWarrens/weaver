//! Lifecycle contracts for versioned rows (docs/REFACTOR.md, invariants I2, I4, I6).
//!
//! Each test drives the public lane entry points against a real repository on
//! disk and inspects the database through a second connection, so the
//! assertions are about stored state, not about any one read API.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sqlx::sqlite::SqlitePoolOptions;
use sqlx::SqlitePool;
use weaver::storage::SqliteStore;
use weaver::tools::adr_lineage::{self, AdrLineageParams};
use weaver::tools::sync_adrs::{self, SyncAdrsFromGitParams};

/// Tables whose rows carry `valid_from` / `valid_to` and are written by the ADR lane.
const ADR_LANE_TABLES: &[&str] = &[
    "adr_documents",
    "decisions",
    "constraints",
    "claims",
    "decision_code_links",
    "temporal_edges",
];

struct Fixture {
    _td: tempfile::TempDir,
    repo: PathBuf,
    store: Arc<SqliteStore>,
    db: SqlitePool,
}

async fn fixture() -> Fixture {
    let td = tempfile::tempdir().unwrap();
    let repo = td.path().join("repo");
    fs::create_dir_all(repo.join("docs/adr")).unwrap();
    git2::Repository::init(&repo).unwrap();
    let url = format!("sqlite://{}?mode=rwc", td.path().join("w.db").display());
    let store = SqliteStore::connect(&url).await.unwrap();
    store.run_migrations().await.unwrap();
    let db = SqlitePoolOptions::new().connect(&url).await.unwrap();
    Fixture {
        _td: td,
        repo: dunce::canonicalize(&repo).unwrap(),
        store: Arc::new(store),
        db,
    }
}

fn write_adr(repo: &Path, file: &str, body: &str) {
    fs::write(repo.join("docs/adr").join(file), body).unwrap();
}

async fn sync(f: &Fixture) -> sync_adrs::SyncAdrsResult {
    sync_adrs::run(
        &f.store,
        SyncAdrsFromGitParams {
            repo_path: f.repo.to_string_lossy().to_string(),
            adr_glob: "docs/adr/*.md".to_string(),
        },
    )
    .await
    .unwrap()
}

/// (open rows, all rows) per table.
async fn row_counts(db: &SqlitePool) -> BTreeMap<&'static str, (i64, i64)> {
    let mut out = BTreeMap::new();
    for t in ADR_LANE_TABLES {
        let open: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {t} WHERE valid_to IS NULL"))
            .fetch_one(db)
            .await
            .unwrap();
        let all: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {t}"))
            .fetch_one(db)
            .await
            .unwrap();
        out.insert(*t, (open, all));
    }
    out
}

const ADR_1_SUPERSEDED: &str = "# ADR-0001: Shared bus\n\n## Status\nSuperseded by ADR-0002\n\n## Context\nc\n\n## Decision\nServices must use the shared bus in `src/bus.rs`.\n";
const ADR_2_SUPERSEDES: &str = "# ADR-0002: Direct calls\n\n## Status\nAccepted\n\nSupersedes ADR-0001.\n\n## Context\nc\n\n## Decision\nServices must call each other directly.\n";

#[tokio::test]
async fn resync_of_unchanged_superseding_adrs_writes_nothing() {
    let f = fixture().await;
    write_adr(&f.repo, "0001-bus.md", ADR_1_SUPERSEDED);
    write_adr(&f.repo, "0002-direct.md", ADR_2_SUPERSEDES);

    let first = sync(&f).await;
    assert_eq!(first.synced, 2);
    let after_first = row_counts(&f.db).await;

    for _ in 0..2 {
        let again = sync(&f).await;
        assert_eq!((again.synced, again.unchanged, again.closed), (0, 2, 0));
        assert_eq!(row_counts(&f.db).await, after_first, "re-sync must not churn rows");
    }
}

#[tokio::test]
async fn superseded_adr_remains_believed_and_lineage_is_derived() {
    let f = fixture().await;
    write_adr(&f.repo, "0001-bus.md", ADR_1_SUPERSEDED);
    write_adr(&f.repo, "0002-direct.md", ADR_2_SUPERSEDES);
    sync(&f).await;

    let open_adrs: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM adr_documents WHERE valid_to IS NULL")
            .fetch_one(&f.db)
            .await
            .unwrap();
    assert_eq!(open_adrs, 2, "supersession is a relation, not a retraction");

    let lineage = adr_lineage::run(
        &f.store,
        AdrLineageParams {
            repo_path: f.repo.to_string_lossy().to_string(),
            adr_id: "adr-1".to_string(),
            max_hops: 5,
        },
    )
    .await
    .unwrap();
    assert_eq!(lineage.root.adr_id, "ADR-0001");
    let succ: Vec<_> = lineage.superseded_by.iter().map(|n| n.adr_id.as_str()).collect();
    assert_eq!(succ, ["ADR-0002"]);
}

#[tokio::test]
async fn deleting_an_adr_file_closes_everything_it_declared() {
    let f = fixture().await;
    write_adr(&f.repo, "0001-bus.md", ADR_1_SUPERSEDED);
    write_adr(&f.repo, "0002-direct.md", ADR_2_SUPERSEDES);
    sync(&f).await;

    fs::remove_file(f.repo.join("docs/adr/0001-bus.md")).unwrap();
    let res = sync(&f).await;
    assert_eq!(res.closed, 1);

    let open_for_adr1: i64 = sqlx::query_scalar(
        "SELECT
           (SELECT COUNT(*) FROM adr_documents WHERE adr_id = 'ADR-0001' AND valid_to IS NULL)
         + (SELECT COUNT(*) FROM decisions d JOIN adr_documents a ON a.id = d.adr_id
            WHERE a.adr_id = 'ADR-0001' AND d.valid_to IS NULL)
         + (SELECT COUNT(*) FROM decision_code_links l JOIN decisions d ON d.id = l.decision_id
            JOIN adr_documents a ON a.id = d.adr_id
            WHERE a.adr_id = 'ADR-0001' AND l.valid_to IS NULL)
         + (SELECT COUNT(*) FROM claims c JOIN decisions d ON d.id = c.subject_id
            JOIN adr_documents a ON a.id = d.adr_id
            WHERE a.adr_id = 'ADR-0001' AND c.valid_to IS NULL)",
    )
    .fetch_one(&f.db)
    .await
    .unwrap();
    assert_eq!(open_for_adr1, 0);

    // History is kept: the closed rows are still there.
    let all_adr1: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM adr_documents WHERE adr_id = 'ADR-0001'")
            .fetch_one(&f.db)
            .await
            .unwrap();
    assert_eq!(all_adr1, 1);
}

fn commit_all(repo: &Path, message: &str) {
    let git = git2::Repository::open(repo).unwrap();
    let mut index = git.index().unwrap();
    index
        .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    index.write().unwrap();
    let tree = git.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = git2::Signature::now("t", "t@example.com").unwrap();
    let parents: Vec<git2::Commit> = git
        .head()
        .ok()
        .and_then(|h| h.peel_to_commit().ok())
        .into_iter()
        .collect();
    let parents: Vec<&git2::Commit> = parents.iter().collect();
    git.commit(Some("HEAD"), &sig, &sig, message, &tree, &parents)
        .unwrap();
}

async fn sync_commits(f: &Fixture) {
    weaver::tools::sync_commits::run(
        &f.store,
        weaver::tools::sync_commits::SyncCommitsFromGitParams {
            repo_path: f.repo.to_string_lossy().to_string(),
            branch: None,
            since: None,
            limit: 500,
        },
    )
    .await
    .unwrap();
}

/// Open git links of the current decision of `adr_id`.
async fn open_commit_links(db: &SqlitePool, adr_id: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM decision_git_links l
         JOIN decisions d ON d.id = l.decision_id
         JOIN adr_documents a ON a.id = d.adr_id
         WHERE a.adr_id = ? AND l.valid_to IS NULL AND d.valid_to IS NULL",
    )
    .bind(adr_id)
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test]
async fn editing_an_adr_keeps_its_commit_evidence() {
    let f = fixture().await;
    write_adr(&f.repo, "0002-direct.md", ADR_2_SUPERSEDES);
    commit_all(&f.repo, "Implement ADR-0002 direct calls");
    sync(&f).await;
    sync_commits(&f).await;
    assert_eq!(open_commit_links(&f.db, "ADR-0002").await, 1);

    // Edit the ADR: a new decision version replaces the old one.
    write_adr(
        &f.repo,
        "0002-direct.md",
        &ADR_2_SUPERSEDES.replace("call each other directly", "call each other over gRPC"),
    );
    let res = sync(&f).await;
    assert_eq!(res.synced, 1);
    assert_eq!(
        open_commit_links(&f.db, "ADR-0002").await,
        1,
        "the new decision version is linked to the implementing commit"
    );

    // The old version's link is closed, not rewritten.
    let all_links: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM decision_git_links")
        .fetch_one(&f.db)
        .await
        .unwrap();
    assert_eq!(all_links, 2);
}

#[tokio::test]
async fn retracting_a_decision_closes_everything_it_carries() {
    let f = fixture().await;
    write_adr(&f.repo, "0001-bus.md", ADR_1_SUPERSEDED);
    commit_all(&f.repo, "Wire the bus per ADR-0001");
    sync(&f).await;
    sync_commits(&f).await;

    let decision_id: String = sqlx::query_scalar(
        "SELECT d.id FROM decisions d JOIN adr_documents a ON a.id = d.adr_id
         WHERE a.adr_id = 'ADR-0001' AND d.valid_to IS NULL",
    )
    .fetch_one(&f.db)
    .await
    .unwrap();

    weaver::tools::retract::run(
        &f.store,
        weaver::tools::retract::RetractParams {
            repo_path: f.repo.to_string_lossy().to_string(),
            entity_type: "decision".to_string(),
            entity_id: decision_id.clone(),
            reason: "wrong".to_string(),
            replacement: None,
        },
    )
    .await
    .unwrap();

    let still_open: i64 = sqlx::query_scalar(
        "SELECT
           (SELECT COUNT(*) FROM decisions WHERE id = ?1 AND valid_to IS NULL)
         + (SELECT COUNT(*) FROM constraints WHERE decision_id = ?1 AND valid_to IS NULL)
         + (SELECT COUNT(*) FROM decision_code_links WHERE decision_id = ?1 AND valid_to IS NULL)
         + (SELECT COUNT(*) FROM decision_git_links WHERE decision_id = ?1 AND valid_to IS NULL)
         + (SELECT COUNT(*) FROM claims WHERE valid_to IS NULL AND (subject_id = ?1
              OR subject_id IN (SELECT id FROM constraints WHERE decision_id = ?1)))
         + (SELECT COUNT(*) FROM temporal_edges WHERE valid_to IS NULL
              AND (source_id = ?1 OR target_id = ?1))",
    )
    .bind(&decision_id)
    .fetch_one(&f.db)
    .await
    .unwrap();
    assert_eq!(still_open, 0);
}

async fn sync_commits_limit(f: &Fixture, limit: usize) {
    weaver::tools::sync_commits::run(
        &f.store,
        weaver::tools::sync_commits::SyncCommitsFromGitParams {
            repo_path: f.repo.to_string_lossy().to_string(),
            branch: None,
            since: None,
            limit,
        },
    )
    .await
    .unwrap();
}

async fn commit_history(db: &SqlitePool) -> Vec<(String, String, String, String)> {
    sqlx::query_as(
        "SELECT c.sha, sc.file_path, sc.name, sc.change
         FROM commit_symbol_changes sc JOIN commits c ON c.id = sc.commit_id
         ORDER BY 1, 2, 3, 4",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

/// Commit history is a set of per-commit observations: ingesting it newest-first
/// in pieces (raising `limit`) must equal ingesting it at once, and must never
/// touch the working-tree symbol table.
#[tokio::test]
async fn commit_history_is_independent_of_ingest_order() {
    let piecewise = fixture().await;
    let src = piecewise.repo.join("src");
    fs::create_dir_all(&src).unwrap();
    for (i, body) in [
        "pub fn hello() {}\n",
        "pub fn hello() {}\npub fn world() {}\n",
        "pub fn world() {}\n",
    ]
    .iter()
    .enumerate()
    {
        fs::write(src.join("lib.rs"), body).unwrap();
        commit_all(&piecewise.repo, &format!("c{i}"));
    }
    sync_commits_limit(&piecewise, 1).await;
    sync_commits_limit(&piecewise, 2).await;
    sync_commits_limit(&piecewise, 500).await;

    let at_once = fixture().await;
    fs::remove_dir_all(&at_once.repo).unwrap();
    copy_repo(&piecewise.repo, &at_once.repo);
    sync_commits_limit(&at_once, 500).await;

    let history = commit_history(&piecewise.db).await;
    assert_eq!(history, commit_history(&at_once.db).await);
    let changes: Vec<(&str, &str)> = history
        .iter()
        .map(|(_, _, name, change)| (name.as_str(), change.as_str()))
        .collect();
    assert_eq!(changes.iter().filter(|c| **c == ("hello", "added")).count(), 1);
    assert_eq!(changes.iter().filter(|c| **c == ("hello", "removed")).count(), 1);
    assert_eq!(changes.iter().filter(|c| **c == ("world", "added")).count(), 1);

    let symbols: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM symbols")
        .fetch_one(&piecewise.db)
        .await
        .unwrap();
    assert_eq!(symbols, 0, "commit history never writes the working-tree table");
}

fn copy_repo(from: &Path, to: &Path) {
    for entry in walkdir::WalkDir::new(from) {
        let entry = entry.unwrap();
        let target = to.join(entry.path().strip_prefix(from).unwrap());
        if entry.file_type().is_dir() {
            fs::create_dir_all(&target).unwrap();
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

// ---------------------------------------------------------------------------
// Symbol lane (D8): per-file versions, derived graph.
// ---------------------------------------------------------------------------

const SYMBOL_LANE_TABLES: &[&str] = &["files", "symbols", "routes", "symbol_edges", "file_imports", "communities"];

async fn ingest(f: &Fixture) -> weaver::tools::ingest_symbols::IngestSymbolsResult {
    weaver::tools::ingest_symbols::run(
        &f.store,
        weaver::tools::ingest_symbols::IngestSymbolsParams {
            repo_path: f.repo.to_string_lossy().to_string(),
            pattern: None,
            force: false,
        },
        None,
        None,
    )
    .await
    .unwrap()
}

async fn symbol_lane_counts(db: &SqlitePool) -> BTreeMap<&'static str, (i64, i64)> {
    let mut out = BTreeMap::new();
    for t in SYMBOL_LANE_TABLES {
        let open: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {t} WHERE valid_to IS NULL"))
            .fetch_one(db)
            .await
            .unwrap();
        let all: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {t}"))
            .fetch_one(db)
            .await
            .unwrap();
        out.insert(*t, (open, all));
    }
    for t in ["symbol_refs", "symbol_bindings", "community_members"] {
        let all: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {t}"))
            .fetch_one(db)
            .await
            .unwrap();
        out.insert(t, (all, all));
    }
    out
}

const LIB_RS: &str = "pub struct A;\nimpl A {\n    pub fn new() -> A { A }\n}\npub struct B;\nimpl B {\n    pub fn new() -> B { B }\n}\npub fn helper() -> u32 { 1 }\n";
const MAIN_RS: &str = "pub fn run() -> u32 {\n    helper()\n}\n";

#[tokio::test]
async fn reingesting_unchanged_files_writes_nothing() {
    let f = fixture().await;
    fs::create_dir_all(f.repo.join("src")).unwrap();
    fs::write(f.repo.join("src/lib.rs"), LIB_RS).unwrap();
    fs::write(f.repo.join("src/main.rs"), MAIN_RS).unwrap();

    ingest(&f).await;
    let after_first = symbol_lane_counts(&f.db).await;
    for _ in 0..2 {
        let again = ingest(&f).await;
        assert_eq!((again.files_processed, again.files_unchanged), (0, 2));
        assert_eq!(symbol_lane_counts(&f.db).await, after_first, "re-ingest must not churn rows");
    }
}

#[tokio::test]
async fn same_named_symbols_in_one_file_stay_distinct() {
    let f = fixture().await;
    fs::create_dir_all(f.repo.join("src")).unwrap();
    fs::write(f.repo.join("src/lib.rs"), LIB_RS).unwrap();
    ingest(&f).await;

    let news: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT line, end_line FROM symbols WHERE name = 'new' AND valid_to IS NULL ORDER BY line",
    )
    .fetch_all(&f.db)
    .await
    .unwrap();
    assert_eq!(news.len(), 2, "two `new` methods are two symbols: {news:?}");
}

#[tokio::test]
async fn editing_a_file_versions_it_and_rederives_dependents() {
    let f = fixture().await;
    fs::create_dir_all(f.repo.join("src")).unwrap();
    fs::write(f.repo.join("src/lib.rs"), LIB_RS).unwrap();
    fs::write(f.repo.join("src/main.rs"), MAIN_RS).unwrap();
    ingest(&f).await;

    // Move `helper` down a line: a new version of lib.rs, main.rs unchanged.
    fs::write(f.repo.join("src/lib.rs"), format!("\n{LIB_RS}")).unwrap();
    let r = ingest(&f).await;
    assert_eq!((r.files_processed, r.files_unchanged), (1, 1));

    let versions: Vec<(Option<String>,)> =
        sqlx::query_as("SELECT valid_to FROM files WHERE path = 'src/lib.rs' ORDER BY valid_from")
            .fetch_all(&f.db)
            .await
            .unwrap();
    assert_eq!(versions.len(), 2, "the old version is kept as history");
    assert!(versions[0].0.is_some() && versions[1].0.is_none());

    let closed_symbols_open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM symbols s JOIN files f ON f.id = s.file_id
         WHERE f.valid_to IS NOT NULL AND s.valid_to IS NULL",
    )
    .fetch_one(&f.db)
    .await
    .unwrap();
    assert_eq!(closed_symbols_open, 0, "a closed version's symbols are closed with it");

    // The unchanged caller's edge now points at the new `helper`.
    let target: (Option<String>, String) = sqlx::query_as(
        "SELECT ts.valid_to, e.resolution FROM symbol_edges e
         JOIN symbols fs ON fs.id = e.from_id
         JOIN symbols ts ON ts.id = e.to_id
         WHERE fs.name = 'run' AND e.to_name = 'helper' AND e.valid_to IS NULL",
    )
    .fetch_one(&f.db)
    .await
    .unwrap();
    assert_eq!(target, (None, "unique-name".to_string()));

    let dangling: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM symbol_edges e
         LEFT JOIN symbols fs ON fs.id = e.from_id
         LEFT JOIN symbols ts ON ts.id = e.to_id
         WHERE e.valid_to IS NULL AND (fs.valid_to IS NOT NULL OR ts.valid_to IS NOT NULL)",
    )
    .fetch_one(&f.db)
    .await
    .unwrap();
    assert_eq!(dangling, 0, "no open edge touches a closed symbol");
}

#[tokio::test]
async fn a_linked_file_losing_all_symbols_is_a_staleness_signal() {
    use weaver::tools::find_stale_decisions::{self, FindStaleDecisionsParams};
    let f = fixture().await;
    fs::create_dir_all(f.repo.join("src")).unwrap();
    fs::write(f.repo.join("src/lib.rs"), LIB_RS).unwrap();
    write_adr(
        &f.repo,
        "0001-lib.md",
        "# ADR-0001: Lib\n\n## Status\nAccepted\n\n## Context\nc\n\n## Decision\nHelpers must live in `src/lib.rs`.\n",
    );
    sync(&f).await;
    ingest(&f).await;

    let kinds = |r: &find_stale_decisions::FindStaleDecisionsResult| -> Vec<String> {
        r.stale_decisions
            .iter()
            .flat_map(|d| d.signals.iter().map(|s| s.kind.clone()))
            .collect()
    };
    let params = || FindStaleDecisionsParams {
        repo_path: f.repo.to_string_lossy().to_string(),
        since: None,
        min_confidence: None,
    };
    let before = find_stale_decisions::run(&f.store, params()).await.unwrap();
    assert!(!kinds(&before).contains(&"missing_symbols".to_string()));

    fs::write(f.repo.join("src/lib.rs"), "// everything moved out\n").unwrap();
    ingest(&f).await;
    let after = find_stale_decisions::run(&f.store, params()).await.unwrap();
    assert!(kinds(&after).contains(&"missing_symbols".to_string()), "{:?}", kinds(&after));
}

#[tokio::test]
async fn reading_an_unindexed_repository_is_an_error_and_writes_nothing() {
    use weaver::tools::get_architecture::{self, GetArchitectureParams};
    let f = fixture().await;
    let err = get_architecture::run(
        &f.store,
        GetArchitectureParams {
            repo_path: f.repo.to_string_lossy().to_string(),
            valid_at: None,
            limit: 50,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, weaver::error::Error::InvalidInput { field: "repo_path", .. }),
        "{err:?}"
    );
    let repos: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM repositories")
        .fetch_one(&f.db)
        .await
        .unwrap();
    assert_eq!(repos, 0, "a read must not register the repository");
}

#[tokio::test]
async fn concurrent_ingests_of_one_repository_equal_a_single_ingest() {
    let single = fixture().await;
    let racing = fixture().await;
    for f in [&single, &racing] {
        fs::create_dir_all(f.repo.join("src")).unwrap();
        fs::write(f.repo.join("src/lib.rs"), LIB_RS).unwrap();
        fs::write(f.repo.join("src/main.rs"), MAIN_RS).unwrap();
        write_adr(
            &f.repo,
            "0001-one.md",
            "# ADR-0001: One\n\n## Status\nAccepted\n\n## Context\nSee `src/lib.rs`.\n\n## Decision\nThe library must stay small.\n",
        );
    }

    ingest(&single).await;
    sync(&single).await;
    tokio::join!(ingest(&racing), ingest(&racing), sync(&racing), sync(&racing));

    assert_eq!(symbol_lane_counts(&racing.db).await, symbol_lane_counts(&single.db).await);
    assert_eq!(row_counts(&racing.db).await, row_counts(&single.db).await);
}

#[tokio::test]
async fn retraction_acts_only_within_the_named_repository() {
    use weaver::tools::retract::{self, RetractParams};

    let f = fixture().await;
    write_adr(
        &f.repo,
        "0001-one.md",
        "# ADR-0001: One\n\n## Status\nAccepted\n\n## Context\nc\n\n## Decision\nServices must use the bus.\n",
    );
    sync(&f).await;
    let other = f.repo.parent().unwrap().join("other");
    fs::create_dir_all(&other).unwrap();
    let other = dunce::canonicalize(&other).unwrap();
    f.store
        .upsert_repository(&other.to_string_lossy(), None)
        .await
        .unwrap();
    let decision: String = sqlx::query_scalar("SELECT id FROM decisions WHERE valid_to IS NULL")
        .fetch_one(&f.db)
        .await
        .unwrap();

    let request = |repo: &Path| RetractParams {
        repo_path: repo.to_string_lossy().to_string(),
        entity_type: "decision".to_string(),
        entity_id: decision.clone(),
        reason: "wrong".to_string(),
        replacement: Some("Services may call each other.".to_string()),
    };
    assert!(retract::run(&f.store, request(&other)).await.is_err());
    let result = retract::run(&f.store, request(&f.repo)).await.unwrap();
    assert_eq!(result.decisions_closed, 1);

    let unscoped: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episodes WHERE repo_id IS NULL")
        .fetch_one(&f.db)
        .await
        .unwrap();
    assert_eq!(unscoped, 0, "the correction note belongs to the repository");
}

#[tokio::test]
async fn an_ambiguous_symbol_name_is_resolved_stably_and_reported() {
    use weaver::tools::trace_call_path::{self, TraceCallPathParams, TraceDirection};

    let f = fixture().await;
    fs::create_dir_all(f.repo.join("src")).unwrap();
    fs::write(f.repo.join("src/zeta.rs"), "pub fn run() {}\n").unwrap();
    fs::write(f.repo.join("src/alpha.rs"), "pub fn run() {}\n").unwrap();
    ingest(&f).await;

    let ask = |file: Option<&str>| TraceCallPathParams {
        repo_path: f.repo.to_string_lossy().to_string(),
        symbol_name: "run".to_string(),
        file: file.map(str::to_string),
        direction: TraceDirection::Outbound,
        max_depth: 2,
        min_confidence: 0.5,
        valid_at: None,
    };
    let any = trace_call_path::run(&f.store, ask(None)).await.unwrap();
    assert_eq!(any.root.unwrap().file, "src/alpha.rs");
    assert!(any.warnings.iter().any(|w| w.contains("src/zeta.rs")), "{:?}", any.warnings);

    let chosen = trace_call_path::run(&f.store, ask(Some("src/zeta.rs"))).await.unwrap();
    assert_eq!(chosen.root.unwrap().file, "src/zeta.rs");
    assert!(chosen.warnings.is_empty());
}

#[tokio::test]
async fn a_superseded_decision_is_reported_as_such_and_not_enforced() {
    use weaver::tools::architecture_query::{self, ArchQueryParams};
    use weaver::tools::inspect_change::{self, InspectChangeParams};

    let f = fixture().await;
    // The old document still says "Accepted"; only the newer one states the relation.
    write_adr(
        &f.repo,
        "0001-cookies.md",
        "# ADR-0001: Sessions use cookies\n\n## Status\nAccepted\n\n## Context\nc\n\n## Decision\nEvery session must use cookies.\n",
    );
    write_adr(
        &f.repo,
        "0002-tokens.md",
        "# ADR-0002: Sessions use tokens\n\n## Status\nAccepted\n\nSupersedes ADR-0001.\n\n## Context\nc\n\n## Decision\nEvery session must use tokens.\n",
    );
    sync(&f).await;

    let answer = architecture_query::run(
        &f.store,
        ArchQueryParams {
            repo_path: f.repo.to_string_lossy().to_string(),
            query: "session".to_string(),
            valid_at: None,
            top_k: 10,
            graph_depth: 1,
            min_confidence: 0.0,
            include_full_text: false,
            verify: Some("skip".to_string()),
            explain: false,
        },
    )
    .await
    .unwrap();
    let old = answer.decisions.iter().find(|d| d.adr_id == "ADR-0001").unwrap();
    assert_eq!((old.status.as_str(), old.superseded_by.as_slice()), ("superseded", &["ADR-0002".to_string()][..]));

    let inspected = inspect_change::run(
        &f.store,
        InspectChangeParams {
            repo_path: f.repo.to_string_lossy().to_string(),
            files: vec!["src/session.rs".to_string()],
            change_summary: None,
            symbols: vec![],
            valid_at: None,
            verify: Some("skip".to_string()),
            limit: 50,
            offset: 0,
            include_full_text: false,
        },
    )
    .await
    .unwrap();
    let flagged: Vec<&str> = inspected.constraints_to_check.iter().map(|v| v.adr_id.as_str()).collect();
    assert!(flagged.contains(&"ADR-0002") && !flagged.contains(&"ADR-0001"), "{flagged:?}");
}

#[tokio::test]
async fn an_undated_adr_takes_effect_when_it_was_first_committed() {
    let f = fixture().await;
    let git = git2::Repository::open(&f.repo).unwrap();
    let commit = |seconds: i64| {
        let mut index = git.index().unwrap();
        index.add_all(["*"], git2::IndexAddOption::DEFAULT, None).unwrap();
        index.write().unwrap();
        let tree = git.find_tree(index.write_tree().unwrap()).unwrap();
        let who = git2::Signature::new("a", "a@example.invalid", &git2::Time::new(seconds, 0)).unwrap();
        let parents: Vec<git2::Commit> = git.head().ok().map(|h| h.peel_to_commit().unwrap()).into_iter().collect();
        git.commit(Some("HEAD"), &who, &who, "c", &tree, &parents.iter().collect::<Vec<_>>())
            .unwrap();
    };
    let adr = |text: &str| {
        write_adr(&f.repo, "0001-one.md", &format!("# ADR-0001: One\n\n## Status\nAccepted\n\n## Context\nc\n\n## Decision\n{text}\n"))
    };
    adr("Services must use the bus.");
    commit(1_600_000_000);
    adr("Services must use the queue.");
    commit(1_700_000_000);
    sync(&f).await;

    let effective: String = sqlx::query_scalar("SELECT effective_from FROM adr_documents WHERE valid_to IS NULL")
        .fetch_one(&f.db)
        .await
        .unwrap();
    assert!(effective.starts_with("2020-09-13T12:26:40"), "{effective}");
}

#[tokio::test]
async fn an_interrupted_adr_sync_leaves_the_previous_version_and_is_repaired_by_the_next() {
    let clean = fixture().await;
    let broken = fixture().await;
    let adr = |text: &str| {
        format!("# ADR-0001: One\n\n## Status\nAccepted\n\n## Context\nSee `src/lib.rs`.\n\n## Decision\n{text}\n")
    };
    for f in [&clean, &broken] {
        write_adr(&f.repo, "0001-one.md", &adr("Services must use the bus."));
        sync(f).await;
        write_adr(&f.repo, "0001-one.md", &adr("Services must use the queue."));
    }
    sync(&clean).await;

    // Fail part way through writing the new version.
    sqlx::query("CREATE TRIGGER boom BEFORE INSERT ON evidence_anchors BEGIN SELECT RAISE(ABORT, 'boom'); END")
        .execute(&broken.db)
        .await
        .unwrap();
    let before = row_counts(&broken.db).await;
    let failed = sync_adrs::run(
        &broken.store,
        SyncAdrsFromGitParams {
            repo_path: broken.repo.to_string_lossy().to_string(),
            adr_glob: "docs/adr/*.md".to_string(),
        },
    )
    .await;
    assert!(failed.is_err());
    assert_eq!(row_counts(&broken.db).await, before, "a failed version writes nothing");

    sqlx::query("DROP TRIGGER boom").execute(&broken.db).await.unwrap();
    sync(&broken).await;
    assert_eq!(row_counts(&broken.db).await, row_counts(&clean.db).await);
}

/// Two stores on one database file stand for two processes (a daemon and a
/// stdio server): they share no in-process lock.
#[tokio::test]
async fn two_processes_ingesting_one_repository_never_corrupt_it() {
    let single = fixture().await;
    let shared = fixture().await;
    for f in [&single, &shared] {
        fs::create_dir_all(f.repo.join("src")).unwrap();
        for i in 0..8 {
            fs::write(f.repo.join(format!("src/m{i}.rs")), format!("pub fn f{i}() {{}}\n")).unwrap();
            write_adr(
                &f.repo,
                &format!("000{i}-d.md"),
                &format!("# ADR-000{i}: D{i}\n\n## Status\nAccepted\n\n## Context\nSee `src/m{i}.rs`.\n\n## Decision\nModule {i} must stay small.\n"),
            );
        }
    }
    ingest(&single).await;
    sync(&single).await;

    let url = format!(
        "sqlite://{}?mode=rwc",
        shared.repo.parent().unwrap().join("w.db").display()
    );
    let other = Arc::new(SqliteStore::connect(&url).await.unwrap());
    let symbols = |store: Arc<SqliteStore>| {
        let repo_path = shared.repo.to_string_lossy().to_string();
        async move {
            weaver::tools::ingest_symbols::run(
                &store,
                weaver::tools::ingest_symbols::IngestSymbolsParams { repo_path, pattern: None, force: false },
                None,
                None,
            )
            .await
            .map(|_| ())
        }
    };
    let adrs = |store: Arc<SqliteStore>| {
        let repo_path = shared.repo.to_string_lossy().to_string();
        async move {
            sync_adrs::run(&store, SyncAdrsFromGitParams { repo_path, adr_glob: "docs/adr/*.md".to_string() })
                .await
                .map(|_| ())
        }
    };
    // A losing run may fail; it must not leave duplicate or partial versions.
    let outcomes = tokio::join!(
        symbols(shared.store.clone()),
        symbols(other.clone()),
        adrs(shared.store.clone()),
        adrs(other.clone()),
    );
    println!("{:?}", [outcomes.0.err(), outcomes.1.err(), outcomes.2.err(), outcomes.3.err()]);
    // One quiet run afterwards converges.
    symbols(other.clone()).await.unwrap();
    adrs(other.clone()).await.unwrap();

    let open = |counts: BTreeMap<&'static str, (i64, i64)>| {
        counts.into_iter().map(|(t, (open, _))| (t, open)).collect::<BTreeMap<_, _>>()
    };
    assert_eq!(open(row_counts(&shared.db).await), open(row_counts(&single.db).await));
    assert_eq!(symbol_lane_counts(&shared.db).await, symbol_lane_counts(&single.db).await);
}

#[tokio::test]
async fn an_uncommitted_edit_is_seen_by_the_next_verification() {
    let f = fixture().await;
    write_adr(&f.repo, "0002-direct.md", ADR_2_SUPERSEDES);
    commit_all(&f.repo, "add adr");
    sync(&f).await;
    let verify = || async {
        weaver::tools::verify_claims::run(
            &f.store,
            weaver::tools::verify_claims::VerifyClaimsParams {
                repo_path: f.repo.to_string_lossy().to_string(),
                adr_id: Some("ADR-0002".into()),
                decision_id: None,
                file: None,
                symbol: None,
                verify: None,
            },
        )
        .await
        .unwrap()
        .manifest
        .unwrap()
        .by_disposition["unaffected"]
    };
    let before = verify().await;
    assert!(before > 0);
    // HEAD does not move.
    write_adr(
        &f.repo,
        "0002-direct.md",
        &ADR_2_SUPERSEDES.replace("call each other directly", "never call each other"),
    );
    assert!(verify().await < before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn processes_starting_together_migrate_one_database() {
    let td = tempfile::tempdir().unwrap();
    for round in 0..5 {
        let url = format!(
            "sqlite://{}?mode=rwc",
            td.path().join(format!("{round}.db")).display()
        );
        let starts: Vec<_> = (0..8)
            .map(|_| {
                let url = url.clone();
                tokio::spawn(async move {
                    let store = weaver::storage::SqliteStore::connect(&url).await?;
                    store.run_migrations().await
                })
            })
            .collect();
        for start in starts {
            start.await.unwrap().unwrap();
        }
    }
}
