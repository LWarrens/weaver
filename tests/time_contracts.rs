//! Time contracts (docs/REFACTOR.md I1, D41): what was in effect, when its
//! source says it happened, and when Weaver came to believe it are separate
//! questions.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};
use weaver::storage::SqliteStore;
use weaver::tools::find_decisions::{self, FindDecisionsForCodeParams};
use weaver::tools::ingest_symbols;
use weaver::tools::trace_symbol_history;
use weaver::tools::record_episode::{self, RecordObservationParams};
use weaver::tools::retract::{self, RetractParams};
use weaver::tools::sync_adrs::{self, SyncAdrsFromGitParams};

struct Fixture {
    _td: tempfile::TempDir,
    repo: PathBuf,
    store: Arc<SqliteStore>,
}

async fn fixture() -> Fixture {
    let td = tempfile::tempdir().unwrap();
    let repo = td.path().join("repo");
    fs::create_dir_all(repo.join("docs/adr")).unwrap();
    git2::Repository::init(&repo).unwrap();
    let url = format!("sqlite://{}?mode=rwc", td.path().join("w.db").display());
    let store = SqliteStore::connect(&url).await.unwrap();
    store.run_migrations().await.unwrap();
    Fixture {
        repo: dunce::canonicalize(&repo).unwrap(),
        _td: td,
        store: Arc::new(store),
    }
}

impl Fixture {
    fn path(&self) -> String {
        self.repo.to_string_lossy().to_string()
    }

    /// Write and sync an ADR dated 2025-01-01 about `src/a.rs`; returns an
    /// instant after Weaver came to believe it.
    async fn adr(&self, rule: &str) -> String {
        fs::write(
            self.repo.join("docs/adr/0001-a.md"),
            format!("# ADR-0001: A\n\n## Status\nAccepted. Date: 2025-01-01\n\n## Context\nc\n\n## Decision\nUse {rule} in `src/a.rs`.\n\n## Consequences\nCallers must use {rule}.\n"),
        )
        .unwrap();
        sync_adrs::run(
            &self.store,
            SyncAdrsFromGitParams { repo_path: self.path(), adr_glob: "docs/adr/*.md".into() },
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let now = chrono::Utc::now().to_rfc3339();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        now
    }

    async fn find(&self, target: Value, times: Value) -> Value {
        let mut params = json!({"repo_path": self.path(), "target": target});
        for (k, v) in times.as_object().unwrap() {
            params[k] = v.clone();
        }
        let params: FindDecisionsForCodeParams = serde_json::from_value(params).unwrap();
        serde_json::to_value(find_decisions::run(&self.store, params).await.unwrap()).unwrap()
    }

    /// Texts of the constraints returned for `src/a.rs`.
    async fn rules(&self, times: Value) -> Vec<String> {
        let found = self.find(json!({"file": "src/a.rs"}), times).await;
        let mut rules: Vec<String> = found["constraints"]
            .as_array()
            .map(|a| a.iter().map(|c| c["text"].as_str().unwrap().to_string()).collect())
            .unwrap_or_default();
        rules.sort();
        assert_eq!(
            found["decisions"].as_array().map_or(0, Vec::len),
            rules.len(),
            "one decision, one rule: {found}"
        );
        rules
    }
}

#[tokio::test]
async fn effective_time_and_belief_time_are_asked_separately_or_together() {
    let f = fixture().await;
    let believed_tabs = f.adr("tabs").await;
    f.adr("spaces").await;
    let (tabs, spaces) = (vec!["Callers must use tabs.".to_string()], vec!["Callers must use spaces.".to_string()]);

    // Effective time: what we now believe was in effect then.
    assert_eq!(f.rules(json!({"effective_at": "2025-06-01T00:00:00Z"})).await, spaces);
    assert!(f.rules(json!({"effective_at": "2024-06-01T00:00:00Z"})).await.is_empty());
    // Belief time: what Weaver held then.
    assert_eq!(f.rules(json!({"known_at": believed_tabs})).await, tabs);
    // Both.
    assert_eq!(
        f.rules(json!({"known_at": believed_tabs, "effective_at": "2025-06-01T00:00:00Z"})).await,
        tabs
    );
    assert!(f
        .rules(json!({"known_at": believed_tabs, "effective_at": "2024-06-01T00:00:00Z"}))
        .await
        .is_empty());
    // Offsets denote instants, not strings.
    assert_eq!(f.rules(json!({"effective_at": "2025-01-01T02:00:00+01:00"})).await, spaces);
    assert!(f.rules(json!({"effective_at": "2025-01-01T00:30:00+01:00"})).await.is_empty());
}

#[tokio::test]
async fn a_retracted_constraint_is_gone_now_and_still_known_then() {
    let f = fixture().await;
    let before = f.adr("tabs").await;
    let found = f.find(json!({"file": "src/a.rs"}), json!({})).await;
    retract::run(
        &f.store,
        RetractParams {
            repo_path: f.path(),
            entity_type: "constraint".into(),
            entity_id: found["constraints"][0]["id"].as_str().unwrap().into(),
            reason: "wrong".into(),
            replacement: None,
        },
    )
    .await
    .unwrap();
    for times in [json!({}), json!({"effective_at": "2025-06-01T00:00:00Z"})] {
        let found = f.find(json!({"file": "src/a.rs"}), times).await;
        assert!(found["constraints"].as_array().is_none_or(Vec::is_empty), "{found}");
    }
    assert_eq!(f.rules(json!({"known_at": before})).await.len(), 1);
}

#[tokio::test]
async fn when_it_happened_is_not_when_it_was_learned() {
    let f = fixture().await;
    let before = chrono::Utc::now().to_rfc3339();
    let params: RecordObservationParams = serde_json::from_value(json!({
        "repo_path": f.path(), "source": "meeting", "occurred_at": "2025-03-01T00:00:00Z",
        "content": "c",
        "decisions": [{"text": "Use tabs.", "constraints": ["Callers must use tabs."],
                       "affected_files": ["src/a.rs"]}],
    }))
    .unwrap();
    record_episode::run(&f.store, params).await.unwrap();

    assert_eq!(f.rules(json!({"effective_at": "2025-06-01T00:00:00Z"})).await.len(), 1);
    assert!(f.rules(json!({"effective_at": "2025-02-01T00:00:00Z"})).await.is_empty());
    assert!(f.rules(json!({"known_at": before})).await.is_empty());
}

#[test]
fn the_former_time_parameters_are_refused_not_ignored() {
    let old = json!({"repo_path": "/r", "target": {"file": "a"}, "valid_at": "2025-01-01T00:00:00Z"});
    assert!(serde_json::from_value::<FindDecisionsForCodeParams>(old).is_err());
}

#[tokio::test]
async fn a_timeline_says_which_clock_dates_each_event() {
    let f = fixture().await;
    fs::create_dir_all(f.repo.join("src")).unwrap();
    fs::write(f.repo.join("src/a.rs"), "pub fn indent() {}
").unwrap();
    let params = serde_json::from_value(json!({"repo_path": f.path()})).unwrap();
    ingest_symbols::run(&f.store, params, None, None).await.unwrap();
    f.adr("tabs").await;
    f.adr("spaces").await;
    let params = serde_json::from_value(json!({"repo_path": f.path(), "symbol": "indent"})).unwrap();
    let history = serde_json::to_value(trace_symbol_history::run(&f.store, params).await.unwrap()).unwrap();
    let events = history["timeline"].as_array().unwrap();
    let of = |kind: &str| events.iter().filter(|e| e["event_type"] == kind).collect::<Vec<_>>();
    // Both versions became current once; only the first was closed.
    assert_eq!(of("decision_activated").len(), 2, "{history}");
    assert_eq!(of("decision_superseded").len(), 1, "{history}");
    assert!(events.iter().all(|e| e["clock"] == "recorded"), "{history}");
}
