//! The HTTP daemon end to end: the built binary, several MCP sessions, and
//! reads running while other sessions ingest.

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

struct Daemon {
    child: Child,
    /// Every tool (`/admin/mcp`).
    url: String,
    /// The agent surface (`/mcp`).
    agent_url: String,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn daemon(db: &Path) -> Daemon {
    // A port that was free a moment ago.
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let bind = format!("127.0.0.1:{port}");
    let mut command = Command::new(env!("CARGO_BIN_EXE_weaver"));
    for (name, _) in std::env::vars().filter(|(n, _)| n.starts_with("WEAVER_")) {
        command.env_remove(name);
    }
    let child = command
        .arg("--db")
        .arg(db)
        .args(["--daemon", "--bind", &bind])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start weaver");
    let daemon = Daemon {
        child,
        url: format!("http://{bind}/admin/mcp"),
        agent_url: format!("http://{bind}/mcp"),
    };
    for _ in 0..300 {
        if std::net::TcpStream::connect(&bind).is_ok() {
            return daemon;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("daemon did not listen on {bind}");
}

struct Session {
    http: reqwest::Client,
    url: String,
    id: String,
    next_id: u64,
}

impl Session {
    async fn open(url: &str) -> Self {
        let mut session = Self {
            http: reqwest::Client::new(),
            url: url.to_string(),
            id: String::new(),
            next_id: 0,
        };
        session
            .request(
                "initialize",
                json!({"protocolVersion": "2025-03-26", "capabilities": {},
                       "clientInfo": {"name": "contract", "version": "0"}}),
            )
            .await;
        assert!(!session.id.is_empty(), "no session id");
        session
            .post(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        session
    }

    async fn post(&mut self, message: Value) -> String {
        let mut request = self
            .http
            .post(&self.url)
            .header("Accept", "application/json, text/event-stream")
            .timeout(Duration::from_secs(60))
            .json(&message);
        if !self.id.is_empty() {
            request = request.header("mcp-session-id", &self.id);
        }
        let response = request.send().await.expect("daemon answers");
        let status = response.status();
        if let Some(id) = response.headers().get("mcp-session-id") {
            self.id = id.to_str().unwrap().to_string();
        }
        let body = response.text().await.unwrap();
        assert!(status.is_success(), "{status}: {body}");
        body
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let body = self
            .post(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        body.lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .chain(std::iter::once(body.as_str()))
            .filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
            .find(|reply| reply["id"] == id)
            .unwrap_or_else(|| panic!("no reply to {method}: {body}"))
    }

    async fn call(&mut self, tool: &str, arguments: Value) -> Result<Value, Value> {
        let reply = self
            .request("tools/call", json!({"name": tool, "arguments": arguments}))
            .await;
        if !reply["error"].is_null() {
            return Err(reply["error"].clone());
        }
        let text = reply["result"]["content"][0]["text"].as_str().expect("text content");
        Ok(serde_json::from_str(text).expect("every tool answers in JSON"))
    }

    async fn ok(&mut self, tool: &str, arguments: Value) -> Value {
        self.call(tool, arguments)
            .await
            .unwrap_or_else(|e| panic!("{tool}: {e}"))
    }

    async fn ingest(&mut self, repo: &str) {
        let job = self.ok("ingest_symbols", json!({"repo_path": repo})).await["job_id"].clone();
        for _ in 0..600 {
            let status = self.ok("job_status", json!({"job_id": job})).await;
            if status["status"] != "running" {
                assert_eq!(status["status"], "done", "{status}");
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("ingest did not finish");
    }
}

fn write_adr(root: &Path, version: u32) {
    fs::write(
        root.join("docs/adr/0001-cache.md"),
        format!("# ADR-0001: Cache every read\n\n## Status\nAccepted\n\n## Context\nLatency.\n\n## Decision\nReads go through cache {version} in `src/cache.rs`.\n\n## Consequences\nA reader must use cache {version}.\n"),
    )
    .unwrap();
}

fn write_source(root: &Path, version: u32) {
    fs::write(
        root.join("src/cache.rs"),
        format!("pub fn read() -> u32 {{ load() }}\nfn load() -> u32 {{ {version} }}\npub fn extra_{version}() {{}}\n"),
    )
    .unwrap();
}

fn repository(root: &Path) -> PathBuf {
    fs::create_dir_all(root.join("docs/adr")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    write_adr(root, 0);
    write_source(root, 0);
    git2::Repository::init(root).unwrap();
    root.to_path_buf()
}

/// Every answer shows one whole version of the ADR: its decision with its own
/// constraint, never neither, both versions, or a mixture.
fn one_whole_version(answer: &Value, tool: &str) {
    let decisions = answer["decisions"].as_array().cloned().unwrap_or_default();
    let constraints = answer["constraints"].as_array().cloned().unwrap_or_default();
    assert_eq!((decisions.len(), constraints.len()), (1, 1), "{tool}: {answer}");
    let number = |text: &Value| {
        let text = text.as_str().unwrap_or_default();
        let after = text.split("cache ").nth(1).unwrap_or_default();
        after.chars().take_while(char::is_ascii_digit).collect::<String>()
    };
    assert_eq!(number(&decisions[0]["text"]), number(&constraints[0]["text"]), "{tool}: {answer}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sessions_read_whole_versions_while_others_ingest() {
    let dir = tempfile::tempdir().unwrap();
    let root = repository(&dir.path().join("repo"));
    let repo = root.to_string_lossy().to_string();
    let daemon = daemon(&dir.path().join("weaver.db")).await;

    let mut writer = Session::open(&daemon.url).await;
    let tools = writer.request("tools/list", json!({})).await;
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"find_decisions_for_code") && !names.contains(&"synthesize_adr_leads"));
    assert!(names.contains(&"get_architecture") && names.len() > 7, "the admin endpoint offers every tool");

    // The agent endpoint offers the small surface, and refuses the rest by name.
    let mut agent = Session::open(&daemon.agent_url).await;
    let listed = agent.request("tools/list", json!({})).await;
    let mut agent_names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    agent_names.sort();
    let mut expected = weaver::server::AGENT_TOOLS.to_vec();
    expected.sort();
    assert_eq!(agent_names, expected);
    let refused = agent.call("delete_repo", json!({"repo_path": repo})).await.unwrap_err();
    assert!(refused.to_string().contains("not found"), "{refused}");
    let unknown = writer.call("get_architecture", json!({"repo_path": repo})).await;
    assert_eq!(unknown.unwrap_err()["code"], -32602);

    writer
        .ok("sync_adrs_from_git", json!({"repo_path": repo, "adr_glob": "docs/adr/*.md"}))
        .await;
    writer.ingest(&repo).await;

    let done = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..3)
        .map(|_| {
            let (url, repo, done) = (daemon.url.clone(), repo.clone(), done.clone());
            tokio::spawn(async move {
                let mut reader = Session::open(&url).await;
                let mut reads = 0u32;
                while !done.load(Ordering::Relaxed) {
                    let found = reader
                        .ok(
                            "find_decisions_for_code",
                            json!({"repo_path": repo, "target": {"file": "src/cache.rs"}, "verify": "skip"}),
                        )
                        .await;
                    one_whole_version(&found, "find_decisions_for_code");
                    let asked = reader
                        .ok("query", json!({"repo_path": repo, "query": "reads cache", "verify": "skip"}))
                        .await;
                    one_whole_version(&asked, "query");
                    let calls = reader
                        .ok("trace_call_path", json!({"repo_path": repo, "symbol_name": "read"}))
                        .await;
                    // The call graph follows the files; a gap is announced.
                    assert!(
                        calls["chain"][0]["name"] == "load"
                            || calls["warnings"].to_string().contains("symbol ingest is running"),
                        "{calls}"
                    );
                    reads += 1;
                }
                reads
            })
        })
        .collect();

    // A second session records episodes while the first re-syncs.
    let recorder = {
        let (url, repo, done) = (daemon.url.clone(), repo.clone(), done.clone());
        tokio::spawn(async move {
            let mut session = Session::open(&url).await;
            let mut recorded = 0u32;
            while !done.load(Ordering::Relaxed) {
                session
                    .ok(
                        "record_observation",
                        json!({"repo_path": repo, "source": "meeting",
                               "occurred_at": "2026-01-01T00:00:00Z",
                               "content": format!("note {recorded}"),
                               "decisions": [{"text": format!("Unrelated note {recorded}.")}]}),
                    )
                    .await;
                recorded += 1;
            }
            recorded
        })
    };

    for version in 1..=25 {
        write_adr(&root, version);
        write_source(&root, version);
        writer.ok("sync_incremental", json!({"repo_path": repo})).await;
    }
    done.store(true, Ordering::Relaxed);
    for reader in readers {
        assert!(reader.await.expect("reader saw only whole versions") > 0);
    }
    assert!(recorder.await.expect("episodes recorded") > 0);

    let last = writer
        .ok("find_decisions_for_code", json!({"repo_path": repo, "target": {"file": "src/cache.rs"}}))
        .await;
    one_whole_version(&last, "after");
    assert!(last["decisions"][0]["text"].as_str().unwrap().contains("cache 25"), "{last}");

    let episodes = writer.ok("get_architecture", json!({"repo_path": repo})).await;
    assert!(episodes.is_object());
}
