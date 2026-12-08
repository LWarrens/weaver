//! Build topology contracts (docs/REFACTOR.md D46): what the build system
//! declares is recorded as observed, and it qualifies what Weaver infers from
//! source. It never says anything about outcomes.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use weaver::storage::SqliteStore;
use weaver::tools::{
    delete_repo, find_decisions, get_architecture, ingest_symbols, inspect_change, sync_adrs, sync_build_graph,
    trace_call_path,
};

struct Fixture {
    _td: tempfile::TempDir,
    root: std::path::PathBuf,
    path: String,
    url: String,
    store: Arc<SqliteStore>,
}

fn write(root: &Path, file: &str, text: &str) {
    let path = root.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn manifest(name: &str, deps: &[&str]) -> String {
    let deps: String = deps.iter().map(|d| format!("{d} = {{ path = \"../{d}\" }}\n")).collect();
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n{deps}")
}

/// `app` depends on `core`; `tool` depends on nothing, yet calls a function only
/// `core` defines, by a name that matches it.
async fn fixture() -> Fixture {
    let td = tempfile::tempdir().unwrap();
    let root = td.path().join("repo");
    write(&root, "Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n");
    write(&root, "crates/core/Cargo.toml", &manifest("core", &[]));
    write(&root, "crates/core/src/lib.rs", "pub fn load() -> u32 { 1 }\n");
    write(&root, "crates/core/tests/core_it.rs", "#[test]\nfn loads() {}\n");
    write(&root, "crates/app/Cargo.toml", &manifest("app", &["core"]));
    write(&root, "crates/app/src/lib.rs", "pub fn run() -> u32 { load() }\n");
    write(&root, "crates/app/tests/app_it.rs", "#[test]\nfn runs() {}\n");
    write(&root, "crates/tool/Cargo.toml", &manifest("tool", &[]));
    write(&root, "crates/tool/src/lib.rs", "pub fn go() -> u32 { load() }\n");
    write(&root, "docs/notes.md", "# Notes\n");
    write(
        &root,
        "docs/adr/0001-core.md",
        "# ADR-0001: Keep loading in core\n\n## Status\nAccepted\n\n## Context\nLoading is shared.\n\n## Decision\nLoading lives in `crates/core/src/lib.rs`.\n\n## Consequences\nCallers go through core.\n",
    );
    let url = format!("sqlite://{}?mode=rwc", td.path().join("w.db").display());
    let store = SqliteStore::connect(&url).await.unwrap();
    store.run_migrations().await.unwrap();
    let store = Arc::new(store);
    let path = root.to_string_lossy().to_string();
    let f = Fixture { _td: td, root, path, url, store };
    let params = serde_json::from_value(json!({"repo_path": f.path})).unwrap();
    ingest_symbols::run(&f.store, params, None, None).await.unwrap();
    let params = serde_json::from_value(json!({"repo_path": f.path, "adr_glob": "docs/adr/*.md"})).unwrap();
    sync_adrs::run(&f.store, params).await.unwrap();
    f
}

impl Fixture {
    async fn sync_build(&self) -> Value {
        let params = serde_json::from_value(json!({"repo_path": self.path})).unwrap();
        serde_json::to_value(sync_build_graph::run(&self.store, params).await.unwrap()).unwrap()
    }

    /// A past build, as it left dep-info: each crate read its own entry file.
    /// (A real file has a first rule with the outputs, then one empty rule per input.)
    fn observe(&self) {
        for (krate, entry) in [
            ("core", "crates/core/src/lib.rs"),
            ("app", "crates/app/src/lib.rs"),
            ("tool", "crates/tool/src/lib.rs"),
        ] {
            self.dep_info(krate, "0123456789abcdef", &[entry]);
        }
    }

    fn dep_info(&self, krate: &str, hash: &str, inputs: &[&str]) {
        let deps = self.root.join("target/debug/deps");
        std::fs::create_dir_all(&deps).unwrap();
        let text = format!(
            "target/debug/deps/lib{krate}-{hash}.rmeta: {0}

{0}:
",
            inputs.join(" ")
        );
        std::fs::write(deps.join(format!("{krate}-{hash}.d")), text).unwrap();
    }

    async fn ingest(&self, force: bool) {
        let params = serde_json::from_value(json!({"repo_path": self.path, "force": force})).unwrap();
        ingest_symbols::run(&self.store, params, None, None).await.unwrap();
    }

    async fn trace(&self, symbol: &str) -> Value {
        self.trace_at(symbol, None).await
    }

    async fn trace_at(&self, symbol: &str, valid_at: Option<&str>) -> Value {
        let params = serde_json::from_value(json!({
            "repo_path": self.path, "symbol_name": symbol, "direction": "outbound",
            "min_confidence": 0.0, "valid_at": valid_at
        }))
        .unwrap();
        serde_json::to_value(trace_call_path::run(&self.store, params).await.unwrap()).unwrap()
    }

    async fn inspect(&self, files: &[&str]) -> Value {
        let params = serde_json::from_value(json!({
            "repo_path": self.path, "files": files, "verify": "skip"
        }))
        .unwrap();
        serde_json::to_value(inspect_change::run(&self.store, params).await.unwrap()).unwrap()
    }

    async fn decisions_of(&self, target: Value) -> Value {
        let params = serde_json::from_value(json!({
            "repo_path": self.path, "target": target, "verify": "skip"
        }))
        .unwrap();
        serde_json::to_value(find_decisions::run(&self.store, params).await.unwrap()).unwrap()
    }

    async fn pool(&self) -> sqlx::SqlitePool {
        sqlx::SqlitePool::connect(&self.url).await.unwrap()
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.pool().await).await.unwrap()
    }
}

fn names(list: &Value) -> Vec<String> {
    list.as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap().to_string()).collect()
}

#[tokio::test]
async fn the_workspace_is_recorded_once_and_an_unchanged_one_writes_nothing() {
    let f = fixture().await;
    let first = f.sync_build().await;
    assert_eq!((first["packages"].as_u64(), first["dependencies"].as_u64()), (Some(3), Some(1)), "{first}");
    assert_eq!(first["rows_closed"], 0);
    assert!(first["targets"].as_u64().unwrap() >= 5, "{first}");
    let second = f.sync_build().await;
    assert_eq!((second["rows_opened"].as_u64(), second["rows_closed"].as_u64()), (Some(0), Some(0)), "{second}");
}

/// The build qualifies a relationship; it never removes one. Directories and a
/// topology recorded now say `tool` has no path to `core`: that is a mark on a
/// relationship the source shows, not evidence the call is not made (a macro,
/// a feature, another unit, a stale record could all explain it).
#[tokio::test]
async fn the_build_marks_a_relationship_and_never_excludes_one() {
    let f = fixture().await;
    let before = f.trace("go").await;
    assert_eq!(before["chain"][0]["name"], "load", "{before}");
    assert!(before["chain"][0]["qualification"].is_null(), "{before}");

    f.sync_build().await;
    let qualified = f.trace("go").await;
    assert_eq!(qualified["chain"][0]["name"], "load", "{qualified}");
    assert_eq!(qualified["chain"][0]["qualification"], "no-declared-dependency", "{qualified}");
    assert!(qualified["unresolved"].is_null(), "{qualified}");
    let rel = f.inspect(&["crates/tool/src/lib.rs"]).await["build"]["relationships"].clone();
    assert_eq!(rel, json!({"qualified": 1}), "{rel}");

    // Compilers observed on both files change nothing about what is walked.
    f.observe();
    f.sync_build().await;
    let observed = f.trace("go").await;
    assert_eq!(observed["chain"][0]["name"], "load", "{observed}");
    assert_eq!(observed["chain"][0]["qualification"], "no-declared-dependency", "{observed}");
    let allowed = f.trace("run").await;
    assert_eq!(allowed["chain"][0]["name"], "load", "app declares core: {allowed}");
    assert!(allowed["chain"][0]["qualification"].is_null(), "{allowed}");
    assert_eq!(f.count("SELECT COUNT(*) FROM symbol_edges WHERE to_name = 'load' AND to_id IS NOT NULL").await, 2);
}

#[tokio::test]
async fn a_dependency_declared_later_lifts_the_mark_and_history_is_kept() {
    let f = fixture().await;
    f.sync_build().await;
    let marked = |v: &Value| v["chain"][0]["qualification"] == "no-declared-dependency";
    assert!(marked(&f.trace("go").await));

    write(&f.root, "crates/tool/Cargo.toml", &manifest("tool", &["core"]));
    let changed = f.sync_build().await;
    // The dependency, and the package row whose manifest content changed.
    assert_eq!((changed["rows_opened"].as_u64(), changed["rows_closed"].as_u64()), (Some(2), Some(1)), "{changed}");
    let lifted = f.trace("go").await;
    assert_eq!(lifted["chain"][0]["name"], "load");
    assert!(!marked(&lifted), "{lifted}");

    // And back: the earlier declaration is closed, not erased.
    write(&f.root, "crates/tool/Cargo.toml", &manifest("tool", &[]));
    let reverted = f.sync_build().await;
    assert_eq!((reverted["rows_opened"].as_u64(), reverted["rows_closed"].as_u64()), (Some(1), Some(2)), "{reverted}");
    assert_eq!(
        f.count("SELECT COUNT(*) FROM build_dependencies WHERE from_package = 'tool'").await,
        1,
        "one closed row remains as history"
    );
    assert!(marked(&f.trace("go").await));
}

#[tokio::test]
async fn a_change_names_the_packages_and_tests_it_reaches_and_what_the_build_does_not_know() {
    let f = fixture().await;
    let unrecorded = f.inspect(&["crates/core/src/lib.rs"]).await;
    assert!(unrecorded["build"].is_null(), "{unrecorded}");
    assert!(unrecorded["warnings"].to_string().contains("sync_build_graph"), "{unrecorded}");

    f.sync_build().await;
    let result = f.inspect(&["crates/core/src/lib.rs", "docs/notes.md"]).await;
    let build = &result["build"];
    assert_eq!(names(&build["packages"]), ["core", "app"], "{build}");
    assert_eq!(
        build["packages"][0]["changed_files"],
        json!([{"path": "crates/core/src/lib.rs", "basis": "directory"}])
    );
    assert_eq!(build["packages"][0]["tests"], json!(["core_it"]));
    assert_eq!(build["packages"][1]["through"], json!(["core"]));
    assert_eq!(build["packages"][1]["tests"], json!(["app_it"]));
    assert_eq!(build["unattributed"], json!(["docs/notes.md"]), "{build}");
    // What the change reaches is reported; which command verifies it is the caller's to choose.
    assert!(build.get("run").is_none(), "{build}");
    // `tool` shares only a name; the build says it does not depend on core.
    assert!(!build.to_string().contains("tool"), "{build}");

    // A change to a test file reaches that test target and nothing above it.
    let test_only = f.inspect(&["crates/app/tests/app_it.rs"]).await;
    let packages = &test_only["build"]["packages"];
    assert_eq!(names(packages), ["app"], "{test_only}");
    assert_eq!(packages[0]["changed_targets"], json!(["test app_it"]));
}

#[tokio::test]
async fn decisions_apply_to_a_package_and_optionally_to_what_it_depends_on() {
    let f = fixture().await;
    let unknown = f.decisions_of(json!({"package": "app"})).await;
    assert!(unknown["warnings"].to_string().contains("sync_build_graph"), "{unknown}");

    f.sync_build().await;
    let own = f.decisions_of(json!({"package": "app"})).await;
    assert!(own["decisions"].as_array().unwrap().is_empty(), "app's own files are linked to none: {own}");
    let closure = f.decisions_of(json!({"package": "app", "with_dependencies": true})).await;
    assert_eq!(closure["decisions"].as_array().unwrap().len(), 1, "{closure}");
    let core = f.decisions_of(json!({"package": "core"})).await;
    assert_eq!(core["decisions"].as_array().unwrap().len(), 1, "{core}");
}

#[tokio::test]
async fn orientation_lists_the_declared_packages_as_they_were_believed_at_a_time() {
    let f = fixture().await;
    let ask = |at: Option<&str>| {
        let params = serde_json::from_value(json!({"repo_path": f.path, "valid_at": at})).unwrap();
        get_architecture::run(&f.store, params)
    };
    let unrecorded = serde_json::to_value(ask(None).await.unwrap()).unwrap();
    assert!(unrecorded["packages"].is_null() && unrecorded["total_packages"] == 0, "{unrecorded}");

    f.sync_build().await;
    let now = serde_json::to_value(ask(None).await.unwrap()).unwrap();
    assert_eq!(names(&now["packages"]), ["app", "core", "tool"], "{now}");
    assert_eq!(now["packages"][0]["depends_on"], json!(["core"]));
    assert_eq!(now["packages"][1]["test_targets"], 1);

    let earlier = serde_json::to_value(ask(Some("2000-01-01T00:00:00Z")).await.unwrap()).unwrap();
    assert_eq!(earlier["total_packages"], 0, "belief time: nothing was recorded then: {earlier}");
}

#[tokio::test]
async fn a_file_belongs_to_a_package_by_the_same_rule_in_sql_and_in_code() {
    let f = fixture().await;
    f.sync_build().await;
    let owned: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT f.path, (SELECT o.package FROM build_file_owner o WHERE o.file_id = f.id) FROM files f
         WHERE f.valid_to IS NULL ORDER BY f.path",
    )
    .fetch_all(&f.pool().await)
    .await
    .unwrap();
    assert!(owned.len() >= 3);
    for (path, package) in owned {
        let expected = weaver::storage::sqlite::is_attributed(&path)
            .then(|| ["core", "app", "tool"].into_iter().find(|p| path.starts_with(&format!("crates/{p}/"))))
            .flatten();
        assert_eq!(package.as_deref(), expected, "{path}");
    }
}

#[tokio::test]
async fn deleting_the_repository_removes_its_build_record() {
    let f = fixture().await;
    f.sync_build().await;
    assert!(f.count("SELECT COUNT(*) FROM build_packages").await > 0);
    let params = serde_json::from_value(json!({"repo_path": f.path, "include_episodes": true})).unwrap();
    delete_repo::run(&f.store, params).await.unwrap();
    for table in ["build_packages", "build_dependencies", "build_targets", "build_units", "build_inputs", "build_topology_inputs"] {
        assert_eq!(f.count(&format!("SELECT COUNT(*) FROM {table}")).await, 0, "{table}");
    }
}

/// A record that may be stale is said to be, and changes nothing about the walk.
#[tokio::test]
async fn a_record_that_may_be_stale_is_flagged_and_the_walk_is_unchanged() {
    let f = fixture().await;
    f.sync_build().await;
    let walked = |v: &Value| v["chain"][0]["name"] == "load";
    assert!(walked(&f.trace("go").await));
    write(&f.root, "crates/tool/Cargo.toml", &manifest("tool", &["core"]));
    f.ingest(false).await;
    assert!(walked(&f.trace("go").await));
    let inspected = f.inspect(&["crates/tool/src/lib.rs"]).await;
    assert!(inspected["warnings"].to_string().contains("differ on disk"), "{inspected}");
}

/// The workspace manifest can declare members and inherited dependencies, so
/// the topology depends on it as on a member manifest.
#[tokio::test]
async fn the_workspace_manifest_the_topology_was_read_from_must_still_be_what_it_was() {
    let f = fixture().await;
    f.sync_build().await;
    assert_eq!(f.count("SELECT COUNT(*) FROM build_topology_inputs WHERE path = 'Cargo.toml'").await, 1);

    // Edited and indexed, not re-read: the record may no longer apply.
    write(&f.root, "Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n# changed\n");
    f.ingest(false).await;
    assert_eq!(f.trace("go").await["chain"][0]["name"], "load");
    let inspected = f.inspect(&["crates/tool/src/lib.rs"]).await;
    assert!(inspected["warnings"].to_string().contains("differ on disk"), "{inspected}");

    // A file the index never holds is checked against disk by content.
    f.sync_build().await;
    write(&f.root, ".cargo/config.toml", "[build]\nrustflags = []\n");
    let inspected = f.inspect(&["crates/tool/src/lib.rs"]).await;
    assert!(!inspected["warnings"].to_string().contains(".cargo"), "not part of the record yet: {inspected}");
    f.sync_build().await;
    write(&f.root, ".cargo/config.toml", "[build]\nrustflags = [\"-Dwarnings\"]\n");
    let inspected = f.inspect(&["crates/tool/src/lib.rs"]).await;
    assert!(inspected["warnings"].to_string().contains(".cargo/config.toml"), "{inspected}");
}

/// Weaver keeps the topology as recorded, with the time it was recorded; it
/// cannot say what the topology was before. A question about an earlier time is
/// answered without build qualification, and says so.
#[tokio::test]
async fn a_question_about_a_time_before_the_topology_was_recorded_gets_no_qualification_and_says_so() {
    let f = fixture().await;
    let pool = f.pool().await;
    let seen: String = sqlx::query_scalar("SELECT MIN(valid_from) FROM symbol_edges WHERE to_name = 'load'")
        .fetch_one(&pool)
        .await
        .unwrap();
    f.sync_build().await;
    let recorded: String = sqlx::query_scalar("SELECT MIN(valid_from) FROM build_packages").fetch_one(&pool).await.unwrap();
    assert!(seen < recorded);
    let between = {
        let (a, b) = (
            chrono::DateTime::parse_from_rfc3339(&seen).unwrap(),
            chrono::DateTime::parse_from_rfc3339(&recorded).unwrap(),
        );
        (a + (b - a) / 2).to_rfc3339()
    };
    let earlier = f.trace_at("go", Some(&between)).await;
    assert_eq!(earlier["chain"][0]["name"], "load", "{earlier}");
    assert!(earlier["chain"][0]["qualification"].is_null(), "{earlier}");
    assert!(earlier["warnings"].to_string().contains("before the build topology was recorded"), "{earlier}");
    let now = f.trace("go").await;
    assert_eq!(now["chain"][0]["qualification"], "no-declared-dependency", "{now}");
    assert!(!now["warnings"].to_string().contains("before the build topology"), "{now}");
}

/// What the compiler read is observed membership: a SQL migration a library
/// includes belongs to it though no directory rule attributes it; a file two
/// packages compile belongs to both.
#[tokio::test]
async fn compiler_inputs_are_observed_membership_kept_apart_from_ownership() {
    let f = fixture().await;
    write(&f.root, "crates/core/migrations/0001.sql", "create table t(x);\n");
    f.sync_build().await;
    let unobserved = f.inspect(&["crates/core/migrations/0001.sql"]).await;
    assert_eq!(unobserved["build"]["unattributed"], json!(["crates/core/migrations/0001.sql"]), "{unobserved}");

    f.dep_info("core", "0123456789abcdef", &["crates/core/src/lib.rs", "crates/core/migrations/0001.sql"]);
    let synced = f.sync_build().await;
    assert_eq!(synced["observed_units"], 1, "{synced}");
    assert_eq!(synced["rows_opened"].as_u64(), Some(1 + 2), "{synced}");
    assert_eq!(f.sync_build().await["rows_opened"], 0, "an unchanged build leaves no new rows");

    let observed = f.inspect(&["crates/core/migrations/0001.sql", "crates/core/src/lib.rs"]).await;
    let core = &observed["build"]["packages"][0];
    assert_eq!(core["name"], "core", "{observed}");
    assert_eq!(
        core["changed_files"],
        json!([
            {"path": "crates/core/migrations/0001.sql", "basis": "observed-input"},
            {"path": "crates/core/src/lib.rs", "basis": "directory+observed-input"}
        ])
    );
    assert!(core["observed_at"].is_string(), "{core}");
    assert!(names(&observed["build"]["packages"]).contains(&"app".to_string()), "declared dependents follow");
    // `app` declares core and was seen calling `load`: the build allows it, the index saw it.
    let app = observed["build"]["packages"].as_array().unwrap().iter().find(|p| p["name"] == "app").unwrap();
    assert_eq!(app["references"], json!(["load"]), "{app}");
    assert_eq!(observed["build"]["unattributed"], json!([]), "{observed}");

    // `tool` observed compiling core's source (say by `include!`) is still
    // marked: the mark states what the declared topology gives, nothing more.
    f.dep_info("tool", "0123456789abcdef", &["crates/tool/src/lib.rs", "crates/core/src/lib.rs"]);
    f.sync_build().await;
    assert_eq!(f.trace("go").await["chain"][0]["name"], "load");
    let rel = f.inspect(&["crates/tool/src/lib.rs"]).await["build"]["relationships"].clone();
    assert_eq!(rel, json!({"qualified": 1}), "{rel}");
}

/// A crate name and a profile do not identify what was compiled. Cargo's own
/// unit identity (the dep-info file stem, within a configuration) does, and it
/// is all that is used: with no fingerprint to read, units are still distinct.
#[tokio::test]
async fn units_are_told_apart_by_the_name_cargo_gives_them() {
    let f = fixture().await;
    f.dep_info("core", "1111111111111111", &["crates/core/src/lib.rs"]);
    f.dep_info("core", "2222222222222222", &["crates/core/src/lib.rs", "crates/core/tests/core_it.rs"]);
    f.dep_info("core", "3333333333333333", &["crates/core/src/lib.rs"]);
    let synced = f.sync_build().await;
    assert_eq!(synced["observed_units"], 3, "{synced}");
    let units: Vec<(String, String)> = sqlx::query_as("SELECT configuration, unit FROM build_units ORDER BY unit")
        .fetch_all(&f.pool().await)
        .await
        .unwrap();
    assert_eq!(
        units,
        [
            ("debug".to_string(), "core-1111111111111111".to_string()),
            ("debug".to_string(), "core-2222222222222222".to_string()),
            ("debug".to_string(), "core-3333333333333333".to_string()),
        ]
    );
    // The same stem under another configuration is another unit.
    let other = f.root.join("target/x86_64-pc-windows-msvc/debug/deps");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::copy(
        f.root.join("target/debug/deps/core-1111111111111111.d"),
        other.join("core-1111111111111111.d"),
    )
    .unwrap();
    assert_eq!(f.sync_build().await["observed_units"], 4);
}

/// An observation is a fact of its time; the artifact that showed it may be
/// cleaned away without un-observing it.
#[tokio::test]
async fn an_observation_outlives_the_artifact_that_showed_it() {
    let f = fixture().await;
    write(&f.root, "crates/core/migrations/0001.sql", "create table t(x);\n");
    f.dep_info("core", "0123456789abcdef", &["crates/core/src/lib.rs", "crates/core/migrations/0001.sql"]);
    f.sync_build().await;
    std::fs::remove_dir_all(f.root.join("target")).unwrap();
    let after = f.sync_build().await;
    assert_eq!((after["observed_units"].as_u64(), after["retained_units"].as_u64()), (Some(0), Some(1)), "{after}");
    assert_eq!(after["rows_closed"], 0, "{after}");
    let inspected = f.inspect(&["crates/core/migrations/0001.sql"]).await;
    assert_eq!(inspected["build"]["packages"][0]["name"], "core", "{inspected}");
    // What the compiler read stays what it read when the file later changes or
    // goes: whether the file is still the same is a question about the file.
    write(&f.root, "crates/core/migrations/0001.sql", "create table t(y);\n");
    let changed = f.sync_build().await;
    assert!(changed["warnings"].as_array().unwrap().is_empty(), "{changed}");
    std::fs::remove_file(f.root.join("crates/core/migrations/0001.sql")).unwrap();
    let removed = f.inspect(&["crates/core/migrations/0001.sql"]).await;
    assert_eq!(removed["build"]["packages"][0]["name"], "core", "{removed}");
    assert_eq!(removed["build"]["unattributed"], json!([]), "{removed}");
    assert_eq!(f.count("SELECT COUNT(*) FROM build_inputs WHERE path = 'crates/core/migrations/0001.sql' AND valid_to IS NULL").await, 1);
}

#[tokio::test]
async fn a_dependency_given_by_registry_name_is_not_a_dependency_on_the_member() {
    let f = fixture().await;
    // Same name as a member, but no `path`: cargo resolves it from the registry.
    write(&f.root, "crates/tool/Cargo.toml", "[package]\nname = \"tool\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncore = \"1\"\n");
    let synced = f.sync_build().await;
    assert_eq!(synced["dependencies"], 1, "only app -> core: {synced}");
}
