//! Symbol relationship contracts (docs/REFACTOR.md D42): a name that does not
//! settle on one symbol is never walked as fact, and never silently dropped.

use std::fs;
use std::sync::Arc;

use serde_json::{json, Value};
use weaver::storage::SqliteStore;
use weaver::tools::{focused_file_brief, ingest_symbols, inspect_change, trace_call_path};

struct Fixture {
    _td: tempfile::TempDir,
    path: String,
    url: String,
    store: Arc<SqliteStore>,
}

async fn fixture() -> Fixture {
    let td = tempfile::tempdir().unwrap();
    let repo = td.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("src/types.rs"),
        "pub struct A;
impl A {
    pub fn make() {}
}
pub struct B;
impl B {
    pub fn make() {}
}
pub fn near() {
    make();
}
",
    )
    .unwrap();
    fs::write(
        repo.join("src/user.rs"),
        "pub fn far() {
    make();
    elsewhere();
}
",
    )
    .unwrap();
    let url = format!("sqlite://{}?mode=rwc", td.path().join("w.db").display());
    let store = SqliteStore::connect(&url).await.unwrap();
    store.run_migrations().await.unwrap();
    let store = Arc::new(store);
    let path = repo.to_string_lossy().to_string();
    let params = serde_json::from_value(json!({"repo_path": path})).unwrap();
    ingest_symbols::run(&store, params, None, None).await.unwrap();
    Fixture { _td: td, path, url, store }
}

impl Fixture {
    async fn trace(&self, symbol: &str, direction: &str) -> Value {
        let params = serde_json::from_value(json!({
            "repo_path": self.path, "symbol_name": symbol, "direction": direction,
            "min_confidence": 0.0
        }))
        .unwrap();
        serde_json::to_value(trace_call_path::run(&self.store, params).await.unwrap()).unwrap()
    }
}

fn relation<'a>(report: &'a Value, caller: &str) -> &'a Value {
    report["names"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["callers"].to_string().contains(caller))
        .unwrap_or_else(|| panic!("no unresolved relation from {caller}: {report}"))
}

#[tokio::test]
async fn an_ambiguous_call_is_not_walked_at_any_confidence_and_names_its_candidates() {
    let f = fixture().await;
    for (caller, reason) in [("near", "ambiguous-target"), ("far", "several-definitions")] {
        let traced = f.trace(caller, "outbound").await;
        assert!(traced["chain"].as_array().unwrap().is_empty(), "{traced}");
        let found = relation(&traced["unresolved"], caller);
        assert_eq!(found["reason"], reason, "{traced}");
        assert_eq!(found["to_name"], "make");
        assert_eq!(found["candidates_total"], 2, "{traced}");
    }
    let traced = f.trace("far", "outbound").await;
    assert_eq!(traced["unresolved"]["unindexed"], json!(["elsewhere"]), "{traced}");
}

#[tokio::test]
async fn a_symbol_with_only_unsettled_callers_is_not_reported_as_uncalled() {
    let f = fixture().await;
    let traced = f.trace("make", "inbound").await;
    // Its containing impl is certain; no caller is.
    assert!(traced["chain"].as_array().unwrap().iter().all(|n| n["via_edge"] == "contains"), "{traced}");
    assert_eq!(traced["unresolved"]["total"], 2, "{traced}");
    relation(&traced["unresolved"], "near");
    relation(&traced["unresolved"], "far");

    let params = serde_json::from_value(json!({"repo_path": f.path, "file": "src/types.rs"})).unwrap();
    let brief = serde_json::to_value(focused_file_brief::run(&f.store, params).await.unwrap()).unwrap();
    assert!(brief["callers"].as_array().unwrap().is_empty(), "{brief}");
    relation(&brief["unresolved"], "far");

    let params = serde_json::from_value(json!({"repo_path": f.path, "files": ["src/types.rs"]})).unwrap();
    let inspected = inspect_change::run(&f.store, params).await.unwrap();
    assert!(
        inspected.warnings.iter().any(|w| w.contains("src/user.rs") && w.contains("did not resolve")),
        "{:?}",
        inspected.warnings
    );
}

#[tokio::test]
async fn a_commit_is_ingested_whole_or_not_at_all() {
    let td = tempfile::tempdir().unwrap();
    let repo = td.path().join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    let git = git2::Repository::init(&repo).unwrap();
    fs::write(repo.join("src/a.rs"), "pub fn indent() {}
").unwrap();
    let sig = git2::Signature::now("t", "t@t").unwrap();
    let mut index = git.index().unwrap();
    index.add_path(std::path::Path::new("src/a.rs")).unwrap();
    let tree = git.find_tree(index.write_tree().unwrap()).unwrap();
    git.commit(Some("HEAD"), &sig, &sig, "add", &tree, &[]).unwrap();

    let url = format!("sqlite://{}?mode=rwc", td.path().join("w.db").display());
    let store = SqliteStore::connect(&url).await.unwrap();
    store.run_migrations().await.unwrap();
    let store = Arc::new(store);
    let raw = sqlx::SqlitePool::connect(&url).await.unwrap();
    sqlx::query("CREATE TRIGGER interrupt BEFORE INSERT ON commit_symbol_changes BEGIN SELECT RAISE(ABORT, 'interrupted'); END")
        .execute(&raw)
        .await
        .unwrap();
    let sync = || {
        let params = serde_json::from_value(json!({"repo_path": repo.to_string_lossy()})).unwrap();
        weaver::tools::sync_commits::run(&store, params)
    };
    assert!(sync().await.is_err());
    sqlx::query("DROP TRIGGER interrupt").execute(&raw).await.unwrap();

    let again = sync().await.unwrap();
    assert_eq!((again.commits_ingested, again.symbols_added), (1, 1));
}

#[tokio::test]
async fn a_graph_left_behind_by_an_interrupted_ingest_is_announced() {
    let f = fixture().await;
    let raw = sqlx::SqlitePool::connect(&f.url).await.unwrap();
    sqlx::query("CREATE TRIGGER interrupt BEFORE INSERT ON symbol_edges BEGIN SELECT RAISE(ABORT, 'interrupted'); END")
        .execute(&raw)
        .await
        .unwrap();
    fs::write(f.path.clone() + "/src/user.rs", "pub fn far() {
    near();
}
").unwrap();
    let ingest = || {
        let params = serde_json::from_value(json!({"repo_path": f.path})).unwrap();
        ingest_symbols::run(&f.store, params, None, None)
    };
    assert!(ingest().await.is_err());
    let traced = f.trace("far", "outbound").await;
    assert!(traced["warnings"].to_string().contains("did not finish"), "{traced}");

    sqlx::query("DROP TRIGGER interrupt").execute(&raw).await.unwrap();
    ingest().await.unwrap();
    let traced = f.trace("far", "outbound").await;
    assert_eq!(traced["chain"][0]["name"], "near", "{traced}");
    assert!(!traced["warnings"].to_string().contains("did not finish"), "{traced}");
}
