//! Upgrading a database that holds data (docs/REFACTOR.md D22): nothing that
//! cannot be rebuilt from the repository may be lost.

use std::borrow::Cow;

use sqlx::migrate::Migrator;
use sqlx::sqlite::SqlitePoolOptions;
use weaver::storage::SqliteStore;

const REPO: &str = "11111111-1111-1111-1111-111111111111";
const DOC: &str = "22222222-2222-2222-2222-222222222222";
const LEAKED_DOC: &str = "22222222-2222-2222-2222-222222222223";
const DECISION: &str = "33333333-3333-3333-3333-333333333333";
const LEAKED: &str = "33333333-3333-3333-3333-333333333334";
const RETRACTED: &str = "33333333-3333-3333-3333-333333333335";
const LEAD: &str = "33333333-3333-3333-3333-333333333336";
const EPISODE: &str = "44444444-4444-4444-4444-444444444444";

#[tokio::test]
async fn upgrading_keeps_what_only_the_database_knows() {
    let td = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", td.path().join("w.db").display());
    let db = SqlitePoolOptions::new().max_connections(1).connect(&url).await.unwrap();

    // The schema as released before the refactor.
    let all = sqlx::migrate!("./migrations");
    let released = Migrator {
        migrations: Cow::Owned(all.migrations.iter().filter(|m| m.version <= 21).cloned().collect()),
        ..all
    };
    released.run(&db).await.unwrap();

    let t = "2026-01-01T00:00:00Z";
    let mut sql = format!(
        "INSERT INTO repositories (id, path, name, ingested_at) VALUES ('{REPO}', '/r', 'r', '{t}');
         INSERT INTO episodes (id, repo_id, source, content, occurred_at, ingested_at)
           VALUES ('{EPISODE}', '{REPO}', 'meeting', 'c', '{t}', '{t}');"
    );
    // A current document, and one closed document whose decision leaked open.
    for (id, adr, valid_to) in [(DOC, "ADR-0001", "NULL"), (LEAKED_DOC, "ADR-0002", "'2026-02-01T00:00:00Z'")] {
        sql += &format!(
            "INSERT INTO adr_documents (id, repo_id, adr_id, title, status, source_uri, valid_from, valid_to, ingested_at)
               VALUES ('{id}', '{REPO}', '{adr}', 't', 'accepted', 'docs/adr/{adr}.md', '{t}', {valid_to}, '{t}');"
        );
    }
    for (id, doc, valid_to) in [
        (DECISION, DOC, "NULL"),
        (LEAKED, LEAKED_DOC, "NULL"),
        (RETRACTED, DOC, "'2026-03-01T00:00:00Z'"),
    ] {
        sql += &format!(
            "INSERT INTO decisions (id, adr_id, text, source_uri, valid_from, valid_to, ingested_at)
               VALUES ('{id}', '{doc}', 'd', 'docs', '{t}', {valid_to}, '{t}');"
        );
    }
    // An episode merged into the current ADR decision, the old way.
    sql += &format!(
        "INSERT INTO constraints (id, decision_id, text, source_uri, valid_from, ingested_at)
           VALUES ('c1', '{DECISION}', 'one writer', 'episode:{EPISODE}', '{t}', '{t}');
         INSERT INTO temporal_edges (id, edge_type, source_id, source_type, target_id, target_type, valid_from, ingested_at)
           VALUES ('e1', 'supports', '{EPISODE}', 'episode', '{DECISION}', 'decision', '{t}', '{t}');"
    );
    // A second episode that added only a file link, written at its own instant,
    // and a link no episode's instant accounts for.
    let (second, at, orphan) = ("e-second", "2026-01-02T00:00:00Z", "2026-01-03T00:00:00Z");
    sql += &format!(
        "INSERT INTO episodes (id, repo_id, source, content, occurred_at, ingested_at)
           VALUES ('{second}', '{REPO}', 'meeting', 'c2', '{at}', '{at}');
         INSERT INTO temporal_edges (id, edge_type, source_id, source_type, target_id, target_type, valid_from, ingested_at)
           VALUES ('e2', 'supports', '{second}', 'episode', '{DECISION}', 'decision', '{at}', '{at}');
         INSERT INTO decision_code_links (id, decision_id, file_path, link_type, link_source, valid_from, ingested_at)
           VALUES ('l-known', '{DECISION}', 'known.rs', 'mentions', 'inferred', '{at}', '{at}'),
                  ('l-orphan', '{DECISION}', 'orphan.rs', 'mentions', 'inferred', '{orphan}', '{orphan}');"
    );
    // A pull request reference stored as evidence on the decision's claim.
    sql += &format!(
        "INSERT INTO claims (id, repo_id, kind, subject_type, subject_id, text, evidence_grade, valid_from, ingested_at)
           VALUES ('cl', '{REPO}', 'decision', 'decision', '{DECISION}', 'd', 'proven', '{t}', '{t}');
         INSERT INTO evidence_anchors (id, repo_id, claim_id, source_kind, source_uri, locator, anchored_text, content_hash, ingested_at)
           VALUES ('an', '{REPO}', 'cl', 'pr', 'pr:1', '{{}}', 'x', 'h', '{t}');
         INSERT INTO evidence_verifications (id, anchor_id, checked_at, repo_ref, repo_commit, edit_class, freshness)
           VALUES ('v', 'an', '{t}', 'HEAD', 'abc', 'unchanged', 'fresh');"
    );
    // A lead that synthesis recorded as a decision.
    sql += &format!(
        "INSERT INTO episodes (id, repo_id, source, content, occurred_at, ingested_at)
           VALUES ('e-lead', '{REPO}', 'synthetic:llm', 'c', '{t}', '{t}');
         INSERT INTO decisions (id, episode_id, text, source_uri, valid_from, ingested_at)
           VALUES ('{LEAD}', 'e-lead', 'guess', 'episode:e-lead', '{t}', '{t}');"
    );
    sqlx::raw_sql(&sql).execute(&db).await.unwrap();

    let store = SqliteStore::connect(&url).await.unwrap();
    store.run_migrations().await.unwrap();

    let one = |sql: String| {
        let db = db.clone();
        async move { sqlx::query_scalar::<_, i64>(&sql).fetch_one(&db).await.unwrap() }
    };
    let owned = one(format!(
        "SELECT COUNT(*) FROM constraints c JOIN decisions d ON d.id = c.decision_id
         WHERE c.id = 'c1' AND c.valid_to IS NULL AND d.valid_to IS NULL
           AND d.episode_id = '{EPISODE}' AND length(d.id) = 36"
    ))
    .await;
    assert_eq!(owned, 1, "the episode's constraint moves to a decision it owns");
    let open = |id: &str| one(format!("SELECT COUNT(*) FROM decisions WHERE id = '{id}' AND valid_to IS NULL"));
    assert_eq!(open(DECISION).await, 1);
    assert_eq!(open(LEAKED).await, 0);
    assert_eq!(open(RETRACTED).await, 0);
    assert_eq!(open(LEAD).await, 0, "model output is not a decision");
    let writer = one(format!(
        "SELECT COUNT(*) FROM decision_code_links l JOIN decisions d ON d.id = l.decision_id
         WHERE l.id = 'l-known' AND l.link_source = 'inferred' AND d.episode_id = '{second}'"
    ))
    .await;
    assert_eq!(writer, 1, "a link goes to the episode that demonstrably wrote it");
    let unknown = one(format!(
        "SELECT COUNT(*) FROM decision_code_links
         WHERE id = 'l-orphan' AND link_source = 'unattributed' AND decision_id = '{DECISION}'
           AND valid_to IS NULL"
    ))
    .await;
    assert_eq!(unknown, 1, "an unknown writer is recorded as unknown, not invented");
    assert_eq!(one("SELECT COUNT(*) FROM decisions".into()).await, 6, "history is kept");
    assert_eq!(one("SELECT COUNT(*) FROM evidence_anchors".into()).await, 0, "a reference is not evidence");
}
