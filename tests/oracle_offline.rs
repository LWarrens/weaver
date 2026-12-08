//! REQ-058: the integrity oracle's rebuild is offline. This test sets provider
//! variables, which are process-global, so it has a test binary to itself: no
//! concurrently running lane can pick the provider up.

use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tempfile::tempdir;
use weaver::storage::SqliteStore;
use weaver::tools::sync_adrs::{self, SyncAdrsFromGitParams};
use weaver::tools::verify_index_integrity::{run, VerifyIndexIntegrityParams};

async fn store() -> Arc<SqliteStore> {
    let s = SqliteStore::connect("sqlite::memory:").await.unwrap();
    s.run_migrations().await.unwrap();
    Arc::new(s)
}

#[tokio::test]
async fn rebuild_makes_no_embedding_calls() {

    let td = tempdir().unwrap();
    let repo = td.path().join("repo");
    fs::create_dir_all(repo.join("docs/adr")).unwrap();
    git2::Repository::init(&repo).unwrap();
    fs::write(
        repo.join("docs/adr/0001-x.md"),
        "# ADR-0001: X\n\n## Status\nAccepted\n\n## Context\nc\n\n## Decision\nServices must use the bus.\n",
    )
    .unwrap();

    let store = store().await;
    let params = || SyncAdrsFromGitParams {
        repo_path: repo.to_string_lossy().to_string(),
        adr_glob: "docs/adr/*.md".to_string(),
    };
    // The live sync runs with no provider; only the oracle's rebuild is under test.
    sync_adrs::run(&store, params()).await.unwrap();

    // A fake Ollama endpoint that counts connections and drops them.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let connections = Arc::new(AtomicUsize::new(0));
    let counter = connections.clone();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    std::env::set_var("WEAVER_EMBEDDING_PROVIDER", "ollama");
    std::env::set_var("WEAVER_EMBEDDING_URL", &url);

    let res = run(
        &store,
        VerifyIndexIntegrityParams {
            repo_path: repo.to_string_lossy().to_string(),
            adr_glob: "docs/adr/*.md".to_string(),
            symbol_glob: None,
        },
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    std::env::remove_var("WEAVER_EMBEDDING_PROVIDER");
    std::env::remove_var("WEAVER_EMBEDDING_URL");
    server.abort();

    assert!(res.unwrap().consistent);
    assert_eq!(
        connections.load(Ordering::SeqCst),
        0,
        "oracle rebuild called the embedding provider"
    );
}
