//! Ownership contracts (docs/REFACTOR.md D22): rows rebuilt from one source
//! must not hold what only another source can supply.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sqlx::sqlite::SqlitePoolOptions;
use sqlx::SqlitePool;
use weaver::storage::SqliteStore;
use weaver::tools::delete_repo::{self, DeleteRepoParams};
use weaver::tools::find_stale_decisions::{self, FindStaleDecisionsParams};
use weaver::tools::retract::{self, RetractParams};
use weaver::tools::verify_claims::{self, VerifyClaimsParams};
use weaver::tools::ingest_symbols::{self, IngestSymbolsParams};
use weaver::tools::record_episode::{self, EpisodeDecision, RecordObservationParams};
use weaver::tools::sync_adrs::{self, SyncAdrsFromGitParams};
use weaver::tools::sync_incremental::{self, SyncIncrementalParams};
use weaver::tools::sync_prs::{self, SyncPrsFromGitParams};

struct Fixture {
    _td: tempfile::TempDir,
    repo: PathBuf,
    store: Arc<SqliteStore>,
    db: SqlitePool,
}

impl Fixture {
    fn path(&self) -> String {
        self.repo.to_string_lossy().to_string()
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.db).await.unwrap()
    }
}

async fn fixture() -> Fixture {
    let td = tempfile::tempdir().unwrap();
    let repo = td.path().join("repo");
    fs::create_dir_all(repo.join("docs/adr")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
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

const TOKENS: &str = "Services must authenticate with opaque session tokens.";

fn adr(repo: &Path, file: &str, body: &str) {
    fs::write(repo.join("docs/adr").join(file), body).unwrap();
}

fn tokens_adr(title: &str) -> String {
    format!("# ADR-0001: {title}\n\n## Status\nAccepted\n\n## Context\nc\n\n## Decision\n{TOKENS}\n")
}

async fn sync(f: &Fixture) {
    sync_adrs::run(
        &f.store,
        SyncAdrsFromGitParams { repo_path: f.path(), adr_glob: "docs/adr/*.md".into() },
    )
    .await
    .unwrap();
}

async fn episode(f: &Fixture, text: &str, constraint: &str) {
    record_episode::run(
        &f.store,
        RecordObservationParams {
            repo_path: f.path(),
            source: "meeting:design".into(),
            source_uri: None,
            occurred_at: "2026-01-01T00:00:00Z".into(),
            content: format!("{text} {constraint}"),
            decisions: Some(vec![EpisodeDecision {
                title: None,
                text: text.into(),
                constraints: vec![constraint.into()],
                affected_files: vec![],
                entities: vec![],
            }]),
        },
    )
    .await
    .unwrap();
}

fn commit_all(repo: &Path, message: &str) {
    let git = git2::Repository::open(repo).unwrap();
    let mut index = git.index().unwrap();
    index.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None).unwrap();
    index.write().unwrap();
    let tree = git.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = git2::Signature::now("t", "t@example.com").unwrap();
    let parent = git.head().ok().and_then(|h| h.peel_to_commit().ok());
    let parents: Vec<&git2::Commit> = parent.iter().collect();
    git.commit(Some("HEAD"), &sig, &sig, message, &tree, &parents).unwrap();
}

async fn ingest(f: &Fixture) {
    ingest_symbols::run(
        &f.store,
        IngestSymbolsParams { repo_path: f.path(), pattern: None, force: false },
        None,
        None,
    )
    .await
    .unwrap();
}

async fn withdraw(f: &Fixture, entity_type: &str, entity_id: String) {
    retract::run(
        &f.store,
        RetractParams {
            repo_path: f.path(),
            entity_type: entity_type.into(),
            entity_id,
            reason: "wrong".into(),
            replacement: None,
        },
    )
    .await
    .unwrap();
}

async fn sync_prs(f: &Fixture) {
    sync_prs::run(
        &f.store,
        SyncPrsFromGitParams {
            repo_path: f.path(),
            branch: None,
            since: None,
            limit: 100,
            enrich: Some(false),
            mine_decisions: Some(false),
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn an_episodes_constraint_survives_edits_of_the_adr_it_repeats() {
    let f = fixture().await;
    adr(&f.repo, "0001-t.md", &tokens_adr("Tokens"));
    sync(&f).await;
    episode(&f, TOKENS, "All writes must go through one connection.").await;
    adr(&f.repo, "0001-t.md", &tokens_adr("Session tokens"));
    sync(&f).await;

    let open = f
        .count("SELECT COUNT(*) FROM constraints WHERE valid_to IS NULL AND text LIKE 'All writes%'")
        .await;
    assert_eq!(open, 1);
    let supports = f
        .count(
            "SELECT COUNT(*) FROM temporal_edges e JOIN decisions d ON d.id = e.target_id
             WHERE e.edge_type = 'supports' AND e.valid_to IS NULL AND d.valid_to IS NULL
               AND d.adr_id IS NOT NULL",
        )
        .await;
    assert_eq!(supports, 1, "the corroboration follows the unchanged decision text");
}

#[tokio::test]
async fn an_episode_never_merges_into_a_superseded_decision() {
    let f = fixture().await;
    adr(&f.repo, "0001-t.md", &tokens_adr("Tokens"));
    adr(
        &f.repo,
        "0002-j.md",
        "# ADR-0002: JWT\n\n## Status\nAccepted\n\nSupersedes ADR-0001.\n\n## Context\nc\n\n## Decision\nServices must authenticate with JWT.\n",
    );
    sync(&f).await;
    episode(&f, TOKENS, "Services must not issue JWT.").await;

    let owned = f
        .count(
            "SELECT COUNT(*) FROM constraints c JOIN decisions d ON d.id = c.decision_id
             WHERE c.text LIKE '%not issue JWT%' AND c.valid_to IS NULL AND d.episode_id IS NOT NULL",
        )
        .await;
    assert_eq!(owned, 1);
}

#[tokio::test]
async fn pull_request_links_follow_an_edited_adr_and_keyword_matches_are_not_evidence() {
    let f = fixture().await;
    adr(&f.repo, "0001-t.md", &tokens_adr("Opaque session tokens"));
    commit_all(&f.repo, "add adr");
    fs::write(f.repo.join("src/a.rs"), "pub fn a() {}\n").unwrap();
    commit_all(&f.repo, "Check tokens per ADR-0001 (#12)");
    fs::write(f.repo.join("src/b.rs"), "pub fn b() {}\n").unwrap();
    commit_all(&f.repo, "Tidy session tokens logging (#13)");
    sync(&f).await;
    sync_prs(&f).await;

    let links = "SELECT COUNT(*) FROM decision_git_links WHERE ref_type = 'pr' AND valid_to IS NULL";
    assert_eq!(f.count(links).await, 2);
    // Naming an ADR relates the pull request to it; it is not evidence.
    let anchors = "SELECT COUNT(*) FROM evidence_anchors WHERE source_kind IN ('pr', 'commit')";
    assert_eq!(f.count(anchors).await, 0);
    let explicit = "SELECT COUNT(*) FROM decision_git_links WHERE confidence > 0.9 AND ref_type = 'pr' AND valid_to IS NULL";
    assert_eq!(f.count(explicit).await, 1);

    adr(&f.repo, "0001-t.md", &tokens_adr("Opaque session tokens only"));
    sync(&f).await;
    assert_eq!(f.count(links).await, 2);
    assert_eq!(f.count(anchors).await, 0);
}

#[tokio::test]
async fn incremental_sync_notices_a_reverted_edit() {
    let f = fixture().await;
    fs::write(f.repo.join("src/a.rs"), "pub fn stable() {}\n").unwrap();
    commit_all(&f.repo, "a");
    let run = || async {
        sync_incremental::run(
            &f.store,
            SyncIncrementalParams { repo_path: f.path(), adr_glob: None },
        )
        .await
        .unwrap()
    };
    run().await;
    fs::write(f.repo.join("src/a.rs"), "pub fn experimental() {}\n").unwrap();
    run().await;
    fs::write(f.repo.join("src/a.rs"), "pub fn stable() {}\n").unwrap();
    run().await;

    let open = "SELECT COUNT(*) FROM symbols WHERE valid_to IS NULL AND name = ";
    assert_eq!(f.count(&format!("{open}'experimental'")).await, 0);
    assert_eq!(f.count(&format!("{open}'stable'")).await, 1);
}

#[tokio::test]
async fn a_file_that_can_no_longer_be_read_loses_its_symbols() {
    let f = fixture().await;
    fs::write(f.repo.join("src/a.rs"), "pub fn a() {}\n").unwrap();
    let run = || async {
        ingest_symbols::run(
            &f.store,
            IngestSymbolsParams { repo_path: f.path(), pattern: None, force: false },
            None,
            None,
        )
        .await
        .unwrap()
    };
    run().await;
    fs::write(f.repo.join("src/a.rs"), [0xff, 0xfe, 0x00, 0x80]).unwrap();
    run().await;
    assert_eq!(f.count("SELECT COUNT(*) FROM symbols WHERE valid_to IS NULL").await, 0);
}

#[tokio::test]
async fn a_successor_not_yet_in_effect_supersedes_nothing() {
    let f = fixture().await;
    adr(&f.repo, "0001-t.md", &tokens_adr("Tokens"));
    adr(
        &f.repo,
        "0002-j.md",
        "# ADR-0002: JWT\n\n## Status\nAccepted\nDate: 2999-01-01\n\nSupersedes ADR-0001.\n\n## Context\nc\n\n## Decision\nServices must authenticate with JWT.\n",
    );
    sync(&f).await;
    let repo = f.store.lookup_repository(&f.path()).await.unwrap().unwrap();
    assert!(f.store.supersessions(repo.id, None, None).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_episode_is_recorded_whole_or_not_at_all() {
    let f = fixture().await;
    sqlx::query(
        "CREATE TRIGGER fail_constraint BEFORE INSERT ON constraints
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .execute(&f.db)
    .await
    .unwrap();
    let result = record_episode::run(
        &f.store,
        RecordObservationParams {
            repo_path: f.path(),
            source: "meeting:design".into(),
            source_uri: None,
            occurred_at: "2026-01-01T00:00:00Z".into(),
            content: "c".into(),
            decisions: Some(vec![EpisodeDecision {
                title: None,
                text: "Services authenticate.".into(),
                constraints: vec![TOKENS.into()],
                affected_files: vec!["src/a.rs".into()],
                entities: vec!["auth".into()],
            }]),
        },
    )
    .await;
    assert!(result.is_err());
    for table in ["episodes", "decisions", "claims", "evidence_anchors", "temporal_edges", "entity_nodes"] {
        assert_eq!(f.count(&format!("SELECT COUNT(*) FROM {table}")).await, 0, "{table}");
    }
}

async fn claims_by_disposition(f: &Fixture) -> (usize, usize) {
    let manifest = verify_claims::run(
        &f.store,
        VerifyClaimsParams {
            repo_path: f.path(),
            adr_id: Some("ADR-0001".into()),
            decision_id: None,
            file: None,
            symbol: None,
            verify: None,
        },
    )
    .await
    .unwrap()
    .manifest
    .unwrap();
    (manifest.by_disposition["unaffected"], manifest.anchors_total)
}

#[tokio::test]
async fn evidence_just_synced_verifies_in_every_section() {
    let f = fixture().await;
    adr(
        &f.repo,
        "0001-t.md",
        "# ADR-0001: T\n\n## Status\nAccepted\n\n## Context\nc\n\n## Decision\nServices must\nauthenticate.\n\n## Consequences\nCallers must\nretry.\n\n## Constraints\n\n- Opaque tokens only,\n  never JWT.\n- Rotate daily.\n",
    );
    commit_all(&f.repo, "adr");
    sync(&f).await;
    let (unaffected, anchors) = claims_by_disposition(&f).await;
    assert_eq!(anchors, 5);
    assert_eq!(unaffected, 5);
}

#[tokio::test]
async fn staleness_sees_code_that_changed_since_anything_last_verified_it() {
    let f = fixture().await;
    fs::write(f.repo.join("src/a.rs"), "pub fn authenticate() -> u32 {\n    1\n}\n").unwrap();
    commit_all(&f.repo, "code");
    ingest(&f).await;
    record_episode::run(
        &f.store,
        RecordObservationParams {
            repo_path: f.path(),
            source: "meeting".into(),
            source_uri: None,
            occurred_at: "2026-01-01T00:00:00Z".into(),
            content: "c".into(),
            decisions: Some(vec![EpisodeDecision {
                title: None,
                text: "Authentication is constant.".into(),
                constraints: vec![],
                affected_files: vec![],
                entities: vec!["authenticate".into()],
            }]),
        },
    )
    .await
    .unwrap();
    fs::write(f.repo.join("src/a.rs"), "pub fn authenticate() -> String {\n    todo!()\n}\n").unwrap();
    ingest(&f).await;

    let stale = find_stale_decisions::run(
        &f.store,
        FindStaleDecisionsParams { repo_path: f.path(), since: None, min_confidence: None },
    )
    .await
    .unwrap();
    assert!(stale
        .stale_decisions
        .iter()
        .any(|d| d.signals.iter().any(|s| s.kind == "drifted_evidence")));
}

#[tokio::test]
async fn a_retraction_holds_while_the_retracted_statement_is_unchanged() {
    let f = fixture().await;
    let body = |title: &str| {
        format!("# ADR-0001: {title}\n\n## Status\nAccepted\n\n## Context\nc\n\n## Decision\n{TOKENS}\n\n## Consequences\nCallers must retry.\n")
    };
    adr(&f.repo, "0001-t.md", &body("Tokens"));
    sync(&f).await;
    let constraint: String = sqlx::query_scalar(
        "SELECT id FROM constraints WHERE text = 'Callers must retry.' AND valid_to IS NULL",
    )
    .fetch_one(&f.db)
    .await
    .unwrap();
    withdraw(&f, "constraint", constraint).await;
    let open = "SELECT COUNT(*) FROM constraints WHERE text = 'Callers must retry.' AND valid_to IS NULL";

    adr(&f.repo, "0001-t.md", &body("Session tokens"));
    sync(&f).await;
    adr(&f.repo, "0001-t.md", &body("Session tokens again"));
    sync(&f).await;
    assert_eq!(f.count(open).await, 0);

    let decision: String = sqlx::query_scalar("SELECT id FROM decisions WHERE valid_to IS NULL")
        .fetch_one(&f.db)
        .await
        .unwrap();
    withdraw(&f, "decision", decision).await;
    adr(&f.repo, "0001-t.md", &body("Tokens once more"));
    sync(&f).await;
    assert_eq!(f.count("SELECT COUNT(*) FROM decisions WHERE valid_to IS NULL").await, 0);

    // A reworded statement is a new statement.
    adr(&f.repo, "0001-t.md", &body("Tokens").replace("opaque", "signed"));
    sync(&f).await;
    assert_eq!(f.count("SELECT COUNT(*) FROM decisions WHERE valid_to IS NULL").await, 1);
}

#[tokio::test]
async fn repeating_an_episode_adds_no_decision() {
    let f = fixture().await;
    adr(&f.repo, "0001-t.md", &tokens_adr("Tokens"));
    sync(&f).await;
    for _ in 0..3 {
        episode(&f, TOKENS, "Tokens expire hourly.").await;
    }
    assert_eq!(f.count("SELECT COUNT(*) FROM decisions WHERE valid_to IS NULL").await, 2);
    assert_eq!(
        f.count("SELECT COUNT(*) FROM constraints WHERE valid_to IS NULL AND text = 'Tokens expire hourly.'").await,
        1
    );
}

#[tokio::test]
async fn code_quoted_in_an_adr_is_not_a_constraint() {
    let f = fixture().await;
    adr(
        &f.repo,
        "0001-t.md",
        "# ADR-0001: T\n\n## Status\nAccepted\n\n## Context\nc\n\n## Decision\nExample:\n\n```rust\n// callers must never do this: `src/bad.rs`\n```\n\nCallers must retry.\n",
    );
    sync(&f).await;
    assert_eq!(f.count("SELECT COUNT(*) FROM constraints").await, 1);
    assert_eq!(f.count("SELECT COUNT(*) FROM decision_code_links").await, 0);
}

#[tokio::test]
async fn mined_episodes_do_not_block_deletion() {
    let f = fixture().await;
    commit_all(&f.repo, "Add the cache (#4)");
    sync_adrs::run(
        &f.store,
        SyncAdrsFromGitParams { repo_path: f.path(), adr_glob: "docs/adr/*.md".into() },
    )
    .await
    .unwrap();
    sync_prs::run(
        &f.store,
        SyncPrsFromGitParams {
            repo_path: f.path(),
            branch: None,
            since: None,
            limit: 10,
            enrich: Some(false),
            mine_decisions: Some(true),
        },
    )
    .await
    .unwrap();
    assert_eq!(f.count("SELECT COUNT(*) FROM episodes").await, 1);
    let deleted = delete_repo::run(
        &f.store,
        DeleteRepoParams { repo_path: f.path(), include_episodes: false },
    )
    .await
    .unwrap();
    assert!(deleted.deleted);
}

#[tokio::test]
async fn observations_stored_by_removed_synthesis_are_kept_and_retractable() {
    let f = fixture().await;
    sync(&f).await;
    let repo: String = sqlx::query_scalar("SELECT id FROM repositories").fetch_one(&f.db).await.unwrap();
    let episode = "55555555-5555-5555-5555-555555555555";
    let t = "2026-01-01T00:00:00Z";
    sqlx::raw_sql(&format!(
        "INSERT INTO episodes (id, repo_id, source, content, occurred_at, ingested_at)
           VALUES ('{episode}', '{repo}', 'synthetic:llm', 'observed', '{t}', '{t}');
         INSERT INTO claims (id, repo_id, kind, subject_type, subject_id, text, evidence_grade, valid_from, ingested_at)
           VALUES ('66666666-6666-6666-6666-666666666666', '{repo}', 'observation', 'adr_lead', '{episode}', 'observed', 'partial', '{t}', '{t}');"
    ))
    .execute(&f.db)
    .await
    .unwrap();

    let refused = delete_repo::run(&f.store, DeleteRepoParams { repo_path: f.path(), include_episodes: false }).await;
    assert!(refused.is_err(), "a stored observation cannot be re-derived");
    withdraw(&f, "episode", episode.into()).await;
    assert_eq!(f.count("SELECT COUNT(*) FROM claims WHERE valid_to IS NULL").await, 0);
    assert_eq!(f.count("SELECT COUNT(*) FROM episodes WHERE content = 'observed'").await, 1);
}

/// Record one decision as a distinct observation; returns the episode id.
async fn stated(f: &Fixture, when: &str, text: &str, constraint: &str, file: &str) -> String {
    let response = record_episode::run(
        &f.store,
        RecordObservationParams {
            repo_path: f.path(),
            source: format!("meeting:{when}"),
            source_uri: None,
            occurred_at: format!("{when}T00:00:00Z"),
            content: format!("{text} {constraint}"),
            decisions: Some(vec![EpisodeDecision {
                title: None,
                text: text.into(),
                constraints: vec![constraint.into()],
                affected_files: vec![file.into()],
                entities: vec![],
            }]),
        },
    )
    .await
    .unwrap();
    sqlx::query_scalar("SELECT episode_id FROM decisions WHERE id = ?")
        .bind(&response.decisions[0].id)
        .fetch_optional(&f.db)
        .await
        .unwrap()
        .flatten()
        .unwrap_or_default()
}

/// Open constraint texts and file links of open decisions.
async fn standing(f: &Fixture) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT c.text FROM constraints c JOIN decisions d ON d.id = c.decision_id
         WHERE c.valid_to IS NULL AND d.valid_to IS NULL
         UNION SELECT l.file_path FROM decision_code_links l JOIN decisions d ON d.id = l.decision_id
         WHERE l.valid_to IS NULL AND d.valid_to IS NULL
         ORDER BY 1",
    )
    .fetch_all(&f.db)
    .await
    .unwrap()
}

#[tokio::test]
async fn retracting_one_of_two_episodes_withdraws_only_what_it_stated() {
    for (retracted, left) in [(0, ["b.rs", "rule b"]), (1, ["a.rs", "rule a"])] {
        let f = fixture().await;
        let episodes = [
            stated(&f, "2026-01-01", TOKENS, "rule a", "a.rs").await,
            stated(&f, "2026-01-02", TOKENS, "rule b", "b.rs").await,
        ];
        withdraw(&f, "episode", episodes[retracted].clone()).await;
        assert_eq!(standing(&f).await, left, "retracted episode {retracted}");
    }
}

#[tokio::test]
async fn what_an_episode_stated_stays_when_the_adr_saying_the_same_changes() {
    let f = fixture().await;
    adr(&f.repo, "0001-t.md", &tokens_adr("Tokens"));
    sync(&f).await;
    plain_episode(&f, TOKENS).await;
    adr(&f.repo, "0001-t.md", &tokens_adr("Tokens").replace("opaque", "signed"));
    sync(&f).await;
    let open = f
        .count("SELECT COUNT(*) FROM decisions WHERE valid_to IS NULL AND text LIKE '%opaque%'")
        .await;
    assert_eq!(open, 1);
}

#[tokio::test]
async fn recording_the_same_observation_again_writes_nothing() {
    let f = fixture().await;
    let first = stated(&f, "2026-01-01", TOKENS, "rule a", "a.rs").await;
    let rows = "SELECT (SELECT COUNT(*) FROM episodes) + (SELECT COUNT(*) FROM decisions)
                 + (SELECT COUNT(*) FROM constraints) + (SELECT COUNT(*) FROM temporal_edges)";
    let before = f.count(rows).await;
    assert_eq!(stated(&f, "2026-01-01", TOKENS, "rule a", "a.rs").await, first);
    assert_eq!(f.count(rows).await, before);

    withdraw(&f, "episode", first.clone()).await;
    assert_ne!(stated(&f, "2026-01-01", TOKENS, "rule a", "a.rs").await, first);
    assert_eq!(standing(&f).await, ["a.rs", "rule a"]);
}

#[tokio::test]
async fn a_retraction_outlasts_rewording_and_restoring_the_statement() {
    let f = fixture().await;
    let body = |rule: &str| format!("{}\n## Consequences\n{rule}\n", tokens_adr("Tokens"));
    adr(&f.repo, "0001-t.md", &body("Callers must retry."));
    sync(&f).await;
    let constraint: String = sqlx::query_scalar("SELECT id FROM constraints WHERE text = 'Callers must retry.'")
        .fetch_one(&f.db)
        .await
        .unwrap();
    withdraw(&f, "constraint", constraint).await;
    adr(&f.repo, "0001-t.md", &body("Callers must back off."));
    sync(&f).await;
    adr(&f.repo, "0001-t.md", &body("Callers must retry."));
    sync(&f).await;
    assert_eq!(
        f.count("SELECT COUNT(*) FROM constraints WHERE text = 'Callers must retry.' AND valid_to IS NULL").await,
        0
    );
}

async fn plain_episode(f: &Fixture, text: &str) {
    record_episode::run(
        &f.store,
        RecordObservationParams {
            repo_path: f.path(),
            source: "meeting:plain".into(),
            source_uri: None,
            occurred_at: "2026-01-01T00:00:00Z".into(),
            content: text.into(),
            decisions: Some(vec![EpisodeDecision {
                title: None,
                text: text.into(),
                constraints: vec![],
                affected_files: vec![],
                entities: vec![],
            }]),
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_link_of_unknown_origin_follows_the_edited_adr() {
    let f = fixture().await;
    adr(&f.repo, "0001-t.md", &tokens_adr("Tokens"));
    sync(&f).await;
    sqlx::query(
        "INSERT INTO decision_code_links (id, decision_id, file_path, link_type, link_source, valid_from, ingested_at)
         SELECT 'u', id, 'orphan.rs', 'mentions', 'unattributed', valid_from, ingested_at FROM decisions",
    )
    .execute(&f.db)
    .await
    .unwrap();
    adr(&f.repo, "0001-t.md", &tokens_adr("Session tokens"));
    sync(&f).await;
    assert_eq!(
        f.count(
            "SELECT COUNT(*) FROM decision_code_links l JOIN decisions d ON d.id = l.decision_id
             WHERE l.file_path = 'orphan.rs' AND l.link_source = 'unattributed'
               AND l.valid_to IS NULL AND d.valid_to IS NULL"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn retracting_an_adr_decision_leaves_what_episodes_stated_and_says_so() {
    let f = fixture().await;
    adr(&f.repo, "0001-t.md", &tokens_adr("Tokens"));
    sync(&f).await;
    plain_episode(&f, TOKENS).await;
    let decision: String = sqlx::query_scalar("SELECT id FROM decisions WHERE adr_id IS NOT NULL")
        .fetch_one(&f.db)
        .await
        .unwrap();
    let result = retract::run(
        &f.store,
        RetractParams {
            repo_path: f.path(),
            entity_type: "decision".into(),
            entity_id: decision,
            reason: "wrong".into(),
            replacement: None,
        },
    )
    .await
    .unwrap();
    assert!(result.warnings.iter().any(|w| w.contains("state this too")));
    sync(&f).await;
    assert_eq!(f.count("SELECT COUNT(*) FROM decisions WHERE valid_to IS NULL AND episode_id IS NOT NULL").await, 1);
    assert_eq!(f.count("SELECT COUNT(*) FROM decisions WHERE valid_to IS NULL AND adr_id IS NOT NULL").await, 0);
}

#[tokio::test]
async fn a_reference_adds_no_evidence() {
    let f = fixture().await;
    fs::write(f.repo.join("src/a.rs"), "pub fn authenticate() -> u32 {
    1
}
").unwrap();
    adr(
        &f.repo,
        "0001-t.md",
        &format!("{}
## Consequences
Tokens in `src/a.rs` must never be logged.
", tokens_adr("Tokens")),
    );
    commit_all(&f.repo, "code and adr");
    ingest(&f).await;
    sync(&f).await;
    let before = claims_by_disposition(&f).await;

    fs::write(f.repo.join("src/a.rs"), "pub fn authenticate() -> u32 {
    log_token();
    1
}
").unwrap();
    commit_all(&f.repo, "Log tokens, complies with ADR-0001");
    sync_commits(&f).await;
    assert_eq!(claims_by_disposition(&f).await, before);
    assert_eq!(
        f.count("SELECT COUNT(*) FROM decision_git_links WHERE valid_to IS NULL").await,
        1,
        "the relationship is recorded"
    );
}

async fn sync_commits(f: &Fixture) {
    weaver::tools::sync_commits::run(
        &f.store,
        weaver::tools::sync_commits::SyncCommitsFromGitParams {
            repo_path: f.path(),
            branch: None,
            since: None,
            limit: 100,
        },
    )
    .await
    .unwrap();
}
