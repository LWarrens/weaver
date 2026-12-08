//! Contracts for retrieving what an episode said, whether or not decisions were extracted from it
//! (an earlier evaluation found `query` did not search episode content).

use std::fs;
use std::sync::Arc;

use weaver::storage::SqliteStore;
use weaver::tools::architecture_query::{self, ArchQueryParams};
use weaver::tools::record_episode::{self, EpisodeDecision, RecordObservationParams};
use weaver::tools::retract::{self, RetractParams};

struct Fixture {
    _td: tempfile::TempDir,
    repo: String,
    store: Arc<SqliteStore>,
    db: sqlx::SqlitePool,
}

async fn fixture() -> Fixture {
    let td = tempfile::tempdir().unwrap();
    let repo = td.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git2::Repository::init(&repo).unwrap();
    let url = format!("sqlite://{}?mode=rwc", td.path().join("w.db").display());
    let store = SqliteStore::connect(&url).await.unwrap();
    store.run_migrations().await.unwrap();
    let db = sqlx::sqlite::SqlitePoolOptions::new().connect(&url).await.unwrap();
    Fixture {
        db,
        repo: dunce::canonicalize(&repo).unwrap().to_string_lossy().to_string(),
        store: Arc::new(store),
        _td: td,
    }
}

async fn record(
    f: &Fixture,
    source: &str,
    uri: Option<&str>,
    content: &str,
    decisions: Option<Vec<EpisodeDecision>>,
) -> String {
    record_episode::run(
        &f.store,
        RecordObservationParams {
            repo_path: f.repo.clone(),
            source: source.to_string(),
            source_uri: uri.map(str::to_string),
            occurred_at: "2026-01-01T00:00:00Z".to_string(),
            content: content.to_string(),
            decisions,
        },
    )
    .await
    .unwrap();
    sqlx::query_scalar("SELECT id FROM episodes WHERE source = ?")
        .bind(source)
        .fetch_one(&f.db)
        .await
        .unwrap()
}

fn q(f: &Fixture, query: &str, valid_at: Option<&str>) -> ArchQueryParams {
    ArchQueryParams {
        repo_path: f.repo.clone(),
        query: query.to_string(),
        valid_at: valid_at.map(str::to_string),
        top_k: 10,
        graph_depth: 1,
        min_confidence: 0.0,
        include_full_text: false,
        verify: Some("skip".to_string()),
        explain: false,
    }
}

const NOTES: &str = "# Session notes\n\nWe looked at storage for a while.\n\n## Capture\n\nThe capture was partial because the libpfm fetch failed offline.\nUse the keep-going flag only in that sandbox.\n\n## Other\n\nNothing else of note.\n";

#[tokio::test]
async fn text_that_was_never_decomposed_is_found_verbatim_with_its_provenance() {
    let f = fixture().await;
    record(&f, "notes:s1", Some("docs/notes.md#capture"), NOTES, None).await;

    let r = architecture_query::run(&f.store, q(&f, "libpfm fetch offline", None))
        .await
        .unwrap();
    assert!(r.decisions.is_empty() && r.constraints.is_empty(), "a passage is not a decision");
    assert_eq!(r.passages.len(), 1, "{:?}", r.passages);
    let p = &r.passages[0];
    assert_eq!(p.source, "notes:s1");
    assert_eq!(p.source_uri.as_deref(), Some("docs/notes.md#capture"));
    assert_eq!(p.heading.as_deref(), Some("Capture"));
    assert!(p.text.contains("libpfm fetch failed offline"));
    assert!(NOTES.contains(&p.text), "quoted as recorded");
    let lines: Vec<&str> = NOTES.lines().collect();
    assert_eq!(lines[p.start_line - 1..p.end_line].join("\n"), p.text);
    assert!(r.answer.unwrap().contains("passage"));
}

#[tokio::test]
async fn a_large_observation_yields_bounded_relevant_passages() {
    let f = fixture().await;
    let mut big = String::new();
    for i in 0..400 {
        big.push_str(&format!("Paragraph {i} discusses unrelated topic number {i} at length.\n\n"));
    }
    big.push_str("The zebra migration must finish before the quartz index is rebuilt.\n");
    record(&f, "log:big", None, &big, None).await;

    let r = architecture_query::run(&f.store, q(&f, "zebra quartz", None)).await.unwrap();
    assert_eq!(r.passages.len(), 1);
    assert!(r.passages[0].text.contains("zebra migration"));
    let supplied: usize = r.passages.iter().map(|p| p.text.len()).sum();
    assert!(supplied <= 1200, "{supplied} bytes of a {} byte observation", big.len());
}

#[tokio::test]
async fn retracting_an_episode_ends_it_but_history_still_answers() {
    let f = fixture().await;
    let id = record(&f, "notes:s1", None, NOTES, None).await;
    let before = chrono::Utc::now().to_rfc3339();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let out = retract::run(
        &f.store,
        RetractParams {
            repo_path: f.repo.clone(),
            entity_type: "episode".to_string(),
            entity_id: id,
            reason: "recorded in error".to_string(),
            replacement: None,
        },
    )
    .await
    .unwrap();
    assert!(out.retracted, "an episode with no decisions is still retracted: {:?}", out.warnings);

    let now = architecture_query::run(&f.store, q(&f, "libpfm", None)).await.unwrap();
    assert!(now.passages.is_empty(), "a retracted observation is not offered as current");
    let then = architecture_query::run(&f.store, q(&f, "libpfm", Some(&before))).await.unwrap();
    assert_eq!(then.passages.len(), 1, "as of before the retraction it was there");
}

#[tokio::test]
async fn a_retracted_decision_travels_with_the_passage_that_stated_it() {
    let f = fixture().await;
    let content = "## OCR engine\n\nUse ocrs, not Tesseract, for OCR.\n";
    record(
        &f,
        "doc:decisions",
        Some("docs/08.md#ocr"),
        content,
        Some(vec![EpisodeDecision {
            title: Some("OCR engine: ocrs".to_string()),
            text: "Use ocrs, not Tesseract, for OCR.".to_string(),
            constraints: vec![],
            affected_files: vec![],
            entities: vec![],
        }]),
    )
    .await;
    let decision_id = architecture_query::run(&f.store, q(&f, "OCR engine ocrs", None))
        .await
        .unwrap()
        .decisions[0]
        .id
        .clone();
    retract::run(
        &f.store,
        RetractParams {
            repo_path: f.repo.clone(),
            entity_type: "decision".to_string(),
            entity_id: decision_id.clone(),
            reason: "owner reversed".to_string(),
            replacement: Some("Tesseract is back.".to_string()),
        },
    )
    .await
    .unwrap();

    let r = architecture_query::run(&f.store, q(&f, "which OCR engine", None)).await.unwrap();
    assert!(r.decisions.is_empty(), "the closed decision is not current");
    let stated = r.passages.iter().find(|p| p.text.contains("ocrs")).expect("original text kept");
    assert_eq!(stated.retractions.len(), 1, "the retraction is not lost behind the text");
    assert_eq!(stated.retractions[0].decision_id, decision_id);
    assert!(stated.retractions[0].correction_episode_id.is_some());
    assert!(
        r.passages.iter().any(|p| p.text.contains("Tesseract is back")),
        "the correction is itself retrievable: {:?}",
        r.passages.iter().map(|p| &p.text).collect::<Vec<_>>()
    );
}

/// A retraction and its correction note are one change: when the note cannot be written, nothing
/// is closed, so the caller can retry with the same arguments (docs/REFACTOR.md D52).
#[tokio::test]
async fn a_retraction_whose_note_fails_changes_nothing() {
    let f = fixture().await;
    let id = record(
        &f,
        "doc:decisions",
        None,
        "## OCR engine\n\nUse ocrs, not Tesseract, for OCR.\n",
        Some(vec![EpisodeDecision {
            title: Some("OCR engine: ocrs".to_string()),
            text: "Use ocrs, not Tesseract, for OCR.".to_string(),
            constraints: vec!["must not call Tesseract".to_string()],
            affected_files: vec![],
            entities: vec![],
        }]),
    )
    .await;
    sqlx::query(
        "CREATE TRIGGER no_notes BEFORE INSERT ON episodes WHEN NEW.source LIKE 'retraction:%'
         BEGIN SELECT RAISE(ABORT, 'note refused'); END",
    )
    .execute(&f.db)
    .await
    .unwrap();

    let out = retract::run(
        &f.store,
        RetractParams {
            repo_path: f.repo.clone(),
            entity_type: "episode".to_string(),
            entity_id: id.clone(),
            reason: "wrong".to_string(),
            replacement: Some("Use Tesseract.".to_string()),
        },
    )
    .await;
    assert!(out.is_err(), "the note could not be written");

    let open = |sql: &'static str| {
        let db = f.db.clone();
        async move { sqlx::query_scalar::<_, i64>(sql).fetch_one(&db).await.unwrap() }
    };
    assert_eq!(open("SELECT COUNT(*) FROM decisions WHERE valid_to IS NOT NULL").await, 0, "decision still open");
    assert_eq!(open("SELECT COUNT(*) FROM constraints WHERE valid_to IS NOT NULL").await, 0, "constraint still open");
    assert_eq!(open("SELECT COUNT(*) FROM episodes WHERE valid_to IS NOT NULL").await, 0, "episode still current");
}
