//! A captured Bazel query, recorded as Bazel states it. The fixture is a
//! trimmed capture of abseil-cpp (`bazel query` and `bazel cquery` outputs,
//! Windows/MSVC, Bazel 8); Weaver never runs Bazel.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use weaver::storage::SqliteStore;
use weaver::tools::{delete_repo, inspect_change, sync_bazel_capture};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bazel-abseil")
}

struct Fixture {
    _td: tempfile::TempDir,
    repo: String,
    url: String,
    store: Arc<SqliteStore>,
}

async fn fixture() -> Fixture {
    let td = tempfile::tempdir().unwrap();
    let repo = td.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let url = format!("sqlite://{}?mode=rwc", td.path().join("w.db").display());
    let store = SqliteStore::connect(&url).await.unwrap();
    store.run_migrations().await.unwrap();
    Fixture { _td: td, repo: repo.to_string_lossy().to_string(), url, store: Arc::new(store) }
}

impl Fixture {
    async fn sync(&self, query: &Path, cquery: Option<&Path>) -> Value {
        let params = serde_json::from_value(json!({
            "repo_path": self.repo,
            "query_output": query,
            "cquery_output": cquery,
        }))
        .unwrap();
        serde_json::to_value(sync_bazel_capture::run(&self.store, params).await.unwrap()).unwrap()
    }

    async fn inspect(&self, files: &[&str]) -> Value {
        let params = serde_json::from_value(json!({"repo_path": self.repo, "files": files, "verify": "skip"})).unwrap();
        serde_json::to_value(inspect_change::run(&self.store, params).await.unwrap()).unwrap()
    }

    async fn count(&self, sql: &str) -> i64 {
        let pool = sqlx::SqlitePool::connect(&self.url).await.unwrap();
        sqlx::query_scalar(sql).fetch_one(&pool).await.unwrap()
    }
}

#[tokio::test]
async fn a_capture_is_recorded_as_bazel_states_it_and_an_unchanged_one_writes_nothing() {
    let f = fixture().await;
    let dir = fixture_dir();
    let first = f.sync(&dir.join("query.jsonl"), Some(&dir.join("cquery.json"))).await;
    assert_eq!(first["targets"], 182, "{first}");
    assert_eq!(first["configurations"], 1, "{first}");
    assert!(first["configured_relations"].as_u64().unwrap() > 0, "{first}");
    // Files named by labels are not in an empty working tree.
    assert!(first["warnings"].to_string().contains("not in the working tree"), "{first}");

    // Labels are Bazel's, files map to repository paths, configurations are kept as identities.
    let label = "//absl/synchronization:synchronization";
    assert_eq!(
        f.count(&format!("SELECT COUNT(*) FROM bazel_targets WHERE label = '{label}' AND rule_class = 'cc_library' AND package = 'absl/synchronization'")).await,
        1
    );
    assert_eq!(
        f.count("SELECT COUNT(*) FROM bazel_relations WHERE to_label = '//absl/strings:string_view' AND attribute = 'deps' AND from_label = '//absl/strings:strings' AND configuration IS NULL").await,
        1
    );
    assert_eq!(
        f.count("SELECT COUNT(*) FROM bazel_configurations WHERE mnemonic = 'x64_windows-fastbuild' AND platform = 'x64_windows'").await,
        1
    );
    let second = f.sync(&dir.join("query.jsonl"), Some(&dir.join("cquery.json"))).await;
    assert_eq!((second["rows_opened"].as_u64(), second["rows_closed"].as_u64()), (Some(0), Some(0)), "{second}");
}

/// Declared membership is not configured membership, and neither is liveness:
/// both platform-specific waiters are `srcs` of the target under the Windows
/// configuration too (each `#ifdef`s itself away).
#[tokio::test]
async fn a_changed_file_names_the_targets_that_declare_it_and_the_tests_that_depend_on_them() {
    let f = fixture().await;
    let dir = fixture_dir();
    f.sync(&dir.join("query.jsonl"), Some(&dir.join("cquery.json"))).await;

    let out = f
        .inspect(&[
            "absl/synchronization/internal/win32_waiter.cc",
            "absl/synchronization/internal/pthread_waiter.cc",
            "absl/base/internal/raw_logging.cc",
            "README.md",
        ])
        .await;
    assert!(out["build"].is_null(), "no Cargo workspace here: {out}");
    let bazel = &out["bazel"];
    let sync = bazel["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["label"] == "//absl/synchronization:synchronization")
        .unwrap_or_else(|| panic!("{bazel}"));
    assert_eq!(
        sync["files"],
        json!([
            {"path": "absl/synchronization/internal/pthread_waiter.cc", "basis": "declared-target+configured-target"},
            {"path": "absl/synchronization/internal/win32_waiter.cc", "basis": "declared-target+configured-target"}
        ]),
        "{sync}"
    );
    assert_eq!(sync["configurations"], json!(["x64_windows-fastbuild"]));
    // A target the cquery did not cover is only declared.
    let base = bazel["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["files"][0]["path"] == "absl/base/internal/raw_logging.cc")
        .unwrap();
    assert_eq!(base["files"][0]["basis"], "declared-target", "{base}");
    assert_eq!(bazel["unattributed"], json!(["README.md"]), "{bazel}");
    assert!(bazel["total_dependents"].as_u64().unwrap() > 0, "{bazel}");
    let tests = bazel["tests"].as_array().unwrap();
    assert!(!tests.is_empty() && tests.iter().all(|t| t.as_str().unwrap().ends_with("_test")), "{bazel}");
}

#[tokio::test]
async fn a_narrower_capture_does_not_say_the_rest_is_gone_and_a_redescription_is_closed_and_reopened() {
    let f = fixture().await;
    let dir = fixture_dir();
    f.sync(&dir.join("query.jsonl"), None).await;
    assert_eq!(f.count("SELECT COUNT(*) FROM bazel_configurations").await, 0, "no cquery, no configuration identity");
    let open = f.count("SELECT COUNT(*) FROM bazel_targets WHERE valid_to IS NULL").await;

    // A later capture of one target: the others are not described, so not closed.
    let text = std::fs::read_to_string(dir.join("query.jsonl")).unwrap();
    let line = text.lines().find(|l| l.contains("\"name\":\"//absl/base:config\"")).unwrap();
    assert!(line.contains("\"ruleClass\":\"cc_library\""), "{line}");
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("query.jsonl");
    std::fs::write(&path, format!("{}
", line.replace("\"ruleClass\":\"cc_library\"", "\"ruleClass\":\"cc_binary\""))).unwrap();
    let narrower = f.sync(&path, None).await;
    assert_eq!(narrower["targets"], 1);
    assert_eq!(f.count("SELECT COUNT(*) FROM bazel_targets WHERE valid_to IS NULL").await, open, "nothing else closed");
    assert_eq!(
        f.count("SELECT COUNT(*) FROM bazel_targets WHERE label = '//absl/base:config' AND rule_class = 'cc_library' AND valid_to IS NOT NULL").await,
        1,
        "the redescribed target was closed, not updated"
    );
    assert_eq!(f.count("SELECT COUNT(*) FROM bazel_targets WHERE label = '//absl/base:config' AND rule_class = 'cc_binary' AND valid_to IS NULL").await, 1);
    assert_eq!(f.count("SELECT COUNT(*) FROM bazel_captures WHERE valid_to IS NULL").await, 2, "captures are observations that happened");
    // The relations of targets this capture did not describe are still believed.
    assert!(f.count("SELECT COUNT(*) FROM bazel_relations WHERE from_label != '//absl/base:config' AND valid_to IS NULL").await > 0);
}

#[tokio::test]
async fn a_label_the_capture_does_not_describe_is_recorded_as_unknown_not_guessed() {
    let f = fixture().await;
    f.sync(&fixture_dir().join("query.jsonl"), None).await;
    for kind in ["target", "unknown", "external"] {
        let n = f.count(&format!("SELECT COUNT(*) FROM bazel_relations WHERE to_kind = '{kind}' AND valid_to IS NULL")).await;
        assert!(n > 0 || kind == "external", "{kind}");
    }
    // Every membership file path comes from an unknown label, never from a target.
    assert_eq!(f.count("SELECT COUNT(*) FROM bazel_relations WHERE to_path IS NOT NULL AND to_kind != 'unknown'").await, 0);
}

#[tokio::test]
async fn output_that_is_not_a_query_capture_is_refused_and_deleting_the_repository_clears_the_lane() {
    let f = fixture().await;
    let td = tempfile::tempdir().unwrap();
    let junk = td.path().join("junk.jsonl");
    std::fs::write(&junk, "not json\n").unwrap();
    let params = serde_json::from_value(json!({"repo_path": f.repo, "query_output": junk})).unwrap();
    assert!(sync_bazel_capture::run(&f.store, params).await.is_err());

    let dir = fixture_dir();
    f.sync(&dir.join("query.jsonl"), Some(&dir.join("cquery.json"))).await;
    let params = serde_json::from_value(json!({"repo_path": f.repo, "include_episodes": true})).unwrap();
    delete_repo::run(&f.store, params).await.unwrap();
    for table in ["bazel_captures", "bazel_targets", "bazel_relations", "bazel_configurations"] {
        assert_eq!(f.count(&format!("SELECT COUNT(*) FROM {table}")).await, 0, "{table}");
    }
}
