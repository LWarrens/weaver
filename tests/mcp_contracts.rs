//! The agent-facing surface over a real stdio MCP session: the built binary, a
//! fresh database and a small git repository.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

struct Session {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next_id: u64,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Session {
    fn start(db: &Path, surface: &str) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_weaver"));
        for (name, _) in std::env::vars().filter(|(n, _)| n.starts_with("WEAVER_")) {
            command.env_remove(name);
        }
        let mut child = command
            .arg("--db")
            .arg(db)
            .args(["--surface", surface])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start weaver");
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut session = Self { child, input, output, next_id: 0 };
        session.request(
            "initialize",
            json!({"protocolVersion": "2025-03-26", "capabilities": {},
                   "clientInfo": {"name": "contract", "version": "0"}}),
        );
        session.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        session
    }

    fn send(&mut self, message: Value) {
        writeln!(self.input, "{message}").unwrap();
        self.input.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let mut line = String::new();
            assert!(self.output.read_line(&mut line).unwrap() > 0, "server exited");
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == id {
                return reply;
            }
        }
    }

    /// A tool's JSON result, or the JSON-RPC error.
    fn call(&mut self, tool: &str, arguments: Value) -> Result<Value, Value> {
        let reply = self.request("tools/call", json!({"name": tool, "arguments": arguments}));
        if !reply["error"].is_null() {
            return Err(reply["error"].clone());
        }
        let text = reply["result"]["content"][0]["text"].as_str().expect("text content");
        Ok(serde_json::from_str(text).expect("every tool answers in JSON"))
    }

    fn ok(&mut self, tool: &str, arguments: Value) -> Value {
        self.call(tool, arguments)
            .unwrap_or_else(|e| panic!("{tool}: {e}"))
    }
}

const ADR: &str = "# ADR-0001: Cache every read\n\n## Status\nAccepted\n\n## Context\nLatency.\n\n## Decision\nReads go through the cache in `src/cache.rs`. A reader must never\nbypass the cache.\n";

fn repository(root: &Path) {
    fs::create_dir_all(root.join("docs/adr")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("docs/adr/0001-cache.md"), ADR).unwrap();
    fs::write(
        root.join("src/cache.rs"),
        "pub fn read() -> u32 { load() }\nfn load() -> u32 { 1 }\n",
    )
    .unwrap();
    let git = git2::Repository::init(root).unwrap();
    let mut index = git.index().unwrap();
    index
        .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    index.write().unwrap();
    let tree = git.find_tree(index.write_tree().unwrap()).unwrap();
    let who = git2::Signature::now("t", "t@test.invalid").unwrap();
    git.commit(Some("HEAD"), &who, &who, "Add the cache (ADR-0001)", &tree, &[])
        .unwrap();
}

#[test]
fn an_agent_indexes_asks_changes_records_and_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    repository(&root);
    let mut s = Session::start(&dir.path().join("weaver.db"), "full");
    let repo = root.to_str().unwrap();

    let unknown = s.call("get_architecture", json!({"repo_path": repo}));
    assert_eq!(unknown.unwrap_err()["code"], -32602, "reads do not register repositories");

    let adrs = s.ok("sync_adrs_from_git", json!({"repo_path": repo, "adr_glob": "docs/adr/*.md"}));
    assert_eq!(adrs["synced"], 1);
    s.ok("sync_commits_from_git", json!({"repo_path": repo}));
    let job = s.ok("ingest_symbols", json!({"repo_path": repo}))["job_id"].clone();
    let mut waited = 0;
    loop {
        let status = s.ok("job_status", json!({"job_id": job}));
        if status["status"] != "running" {
            assert_eq!(status["status"], "done", "{status}");
            break;
        }
        waited += 1;
        assert!(waited < 600, "ingest did not finish");
        std::thread::sleep(Duration::from_millis(100));
    }

    let answer = s.ok("query", json!({"repo_path": repo, "query": "why do reads use a cache?"}));
    assert_eq!(answer["decisions"][0]["adr_id"], "ADR-0001");
    assert_eq!(answer["constraints"][0]["text"], "A reader must never bypass the cache.");
    assert!(answer.get("confidence").is_none());

    let change = s.ok(
        "inspect_change_against_decisions",
        json!({"repo_path": repo, "files": ["src/cache.rs"]}),
    );
    assert_eq!(change["constraints_to_check"][0]["basis"], "names_changed_file");
    assert!(change["refused"].is_null(), "{change}");

    // An uncommitted edit of the evidence is seen at once.
    fs::write(
        root.join("docs/adr/0001-cache.md"),
        ADR.replace("never\nbypass", "sometimes\nbypass"),
    )
    .unwrap();
    let drifted = s.ok(
        "inspect_change_against_decisions",
        json!({"repo_path": repo, "files": ["src/cache.rs"]}),
    );
    assert!(!drifted["refused"].is_null(), "{drifted}");

    let calls = s.ok("trace_call_path", json!({"repo_path": repo, "symbol_name": "read"}));
    assert!(calls.to_string().contains("load"), "{calls}");

    let coverage = s.ok("decision_coverage", json!({"repo_path": repo}));
    assert_eq!(coverage["files_named"], 1);

    s.ok(
        "record_observation",
        json!({"repo_path": repo, "source": "meeting", "occurred_at": "2026-01-01T00:00:00Z",
               "content": "Writes skip the cache.",
               "decisions": [{"text": "Writes skip the cache."}]}),
    );
    let refused = s.call("delete_repo", json!({"repo_path": repo})).unwrap_err();
    assert_eq!(refused["code"], -32602);
    let deleted = s.ok("delete_repo", json!({"repo_path": repo, "include_episodes": true}));
    assert_eq!(deleted["deleted"], true);
}

/// What an agent receives at discovery, and that the whole of ordinary work needs nothing else.
#[test]
fn the_default_surface_is_small_and_enough_for_ordinary_work() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    repository(&root);
    let mut s = Session::start(&dir.path().join("weaver.db"), "agent");
    let repo = root.to_str().unwrap();

    let listed = s.request("tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    let mut expected = weaver::server::AGENT_TOOLS.to_vec();
    expected.sort();
    assert_eq!(names, expected);
    let discovery = serde_json::to_string(tools).unwrap().len();
    assert!(discovery < 12_000, "tools/list is {discovery} bytes");
    // Tools that are not offered are not callable.
    for tool in ["delete_repo", "ingest_symbols", "sync_adrs_from_git", "verify_claims", "job_status"] {
        assert!(s.call(tool, json!({"repo_path": repo})).is_err(), "{tool} is not on the agent surface");
    }

    // A session: bring the index up to date, ask, check a change, remember, correct.
    let synced = s.ok("sync_incremental", json!({"repo_path": repo}));
    assert_eq!(synced["adrs_synced"], 1, "{synced}");
    let asked = s.ok("query", json!({"repo_path": repo, "query": "why do reads use a cache?"}));
    assert_eq!(asked["decisions"][0]["adr_id"], "ADR-0001");
    let applies = s.ok("find_decisions_for_code", json!({"repo_path": repo, "target": {"file": "src/cache.rs"}}));
    assert_eq!(applies["decisions"][0]["adr_id"], "ADR-0001", "{applies}");
    s.ok("focused_file_brief", json!({"repo_path": repo, "file": "src/cache.rs"}));
    let change = s.ok(
        "inspect_change_against_decisions",
        json!({"repo_path": repo, "files": ["src/cache.rs"]}),
    );
    assert_eq!(change["constraints_to_check"][0]["basis"], "names_changed_file");
    assert!(change.get("build").is_none_or(|b| b.get("run").is_none()), "no generated commands: {change}");

    // Plain words, nothing else supplied, nothing configured.
    let recorded = s.ok(
        "record_observation",
        json!({"repo_path": repo, "content": "Measured: the quokka path skips the cache when the index is cold."}),
    );
    assert!(recorded["warnings"].as_array().unwrap().is_empty(), "{recorded}");
    let found = s.ok("query", json!({"repo_path": repo, "query": "quokka cold index"}));
    assert_eq!(found["passages"][0]["source"], "agent");
    assert!(found["passages"][0]["text"].as_str().unwrap().contains("quokka path"));
    let episode = found["passages"][0]["episode_id"].as_str().unwrap().to_string();

    let retracted = s.ok(
        "retract",
        json!({"repo_path": repo, "entity_type": "episode", "entity_id": episode,
               "reason": "measured on a cold build only", "replacement": "The quokka path is cold-build only."}),
    );
    assert_eq!(retracted["retracted"], true, "{retracted}");
    let after = s.ok("query", json!({"repo_path": repo, "query": "quokka"}));
    let texts: Vec<&str> = after["passages"].as_array().unwrap().iter().map(|p| p["text"].as_str().unwrap()).collect();
    assert!(texts.iter().all(|t| !t.starts_with("Measured")), "the retracted observation is not current: {texts:?}");
    assert!(texts.iter().any(|t| t.contains("cold-build only")), "the correction is found: {texts:?}");
}
