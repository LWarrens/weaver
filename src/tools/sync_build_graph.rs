//! Record what the repository's build system says it contains: the packages of
//! a Cargo workspace, their dependencies on each other, and their targets.
//!
//! Weaver consumes `cargo metadata`; it resolves nothing itself. Only the
//! packages the workspace declares are read (`--no-deps`, `--offline`), so
//! nothing is fetched and no build script runs. The command does read the
//! repository's own Cargo configuration and toolchain file, as any `cargo`
//! run there would: call this tool for repositories you would build.
//!
//! What it records is kept apart by how it is known:
//! - ownership: a package's directory contains a source file or manifest;
//! - declared dependency: a manifest names another member by `path`;
//! - target: an entry file the manifest declares;
//! - observed input: a file a compiler read, from the dep-info a past build
//!   left in the target directory. Nothing is built, only read.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::storage::sqlite::{BuildPackage, BuildRecorded, BuildTarget, BuildUnit, TopologyInput};
use crate::storage::SqliteStore;

const SYSTEM: &str = "cargo";
const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SyncBuildGraphParams {
    /// Absolute path to the repository root. Its `Cargo.toml` names the workspace.
    pub repo_path: String,
}

#[derive(Debug, Serialize)]
pub struct SyncBuildGraphResult {
    pub system: &'static str,
    pub packages: usize,
    /// Dependencies of one package on another of the workspace.
    pub dependencies: usize,
    pub targets: usize,
    /// Compilation units whose inputs a past build left readable.
    pub observed_units: usize,
    /// Earlier observations whose dep-info is gone, kept as observations.
    pub retained_units: usize,
    /// Rows written this time: zero when nothing changed.
    pub rows_opened: usize,
    pub rows_closed: usize,
    pub warnings: Vec<String>,
}

pub async fn run(
    store: &Arc<SqliteStore>,
    params: SyncBuildGraphParams,
) -> Result<SyncBuildGraphResult, Error> {
    let repo_path = dunce::canonicalize(&params.repo_path).map_err(|_| Error::InvalidInput {
        field: "repo_path",
        reason: format!("path does not exist or is not accessible: {}", params.repo_path),
    })?;
    let repo_str = repo_path.to_str().ok_or_else(|| Error::InvalidInput {
        field: "repo_path",
        reason: "path contains non-UTF-8 characters".to_string(),
    })?;

    let mut warnings = Vec::new();
    let mut topology_inputs = Vec::new();
    let (packages, units) = if repo_path.join("Cargo.toml").is_file() {
        let json = cargo_metadata(&repo_path).await?;
        let (mut packages, target_dir, skipped) = parse_metadata(&json, &repo_path)?;
        warnings.extend(skipped);
        for p in &mut packages {
            p.manifest_hash = std::fs::read_to_string(repo_path.join(&p.manifest))
                .ok()
                .map(|content| crate::tools::ingest_symbols::sha256_hex(&content));
            if p.manifest_hash.is_none() {
                warnings.push(format!("could not read {}: the topology is recorded without its content hash", p.manifest));
            }
        }
        let units = target_dir.map(|dir| observed_units(&dir, &repo_path, &packages)).unwrap_or_default();
        topology_inputs = topology_inputs_of(&repo_path, &packages);
        (packages, units)
    } else {
        warnings.push("no Cargo.toml at the repository root: nothing is recorded, and any earlier record is closed".to_string());
        (Vec::new(), Vec::new())
    };

    let repo = store.upsert_repository(repo_str, None).await?;
    let _writer = store.lock_repository(repo.id).await?;
    let recorded: BuildRecorded = store
        .record_build_graph(repo.id, SYSTEM, &packages, &units, &topology_inputs, &Utc::now().to_rfc3339())
        .await?;
    crate::tools::freshness::record_lane(store, repo.id, &repo_path, "build", "ok").await;

    Ok(SyncBuildGraphResult {
        system: SYSTEM,
        packages: recorded.packages,
        dependencies: recorded.dependencies,
        targets: recorded.targets,
        observed_units: recorded.units,
        retained_units: recorded.retained_units,
        rows_opened: recorded.opened,
        rows_closed: recorded.closed,
        warnings,
    })
}

async fn cargo_metadata(repo: &Path) -> Result<String, Error> {
    let output = tokio::time::timeout(
        TIMEOUT,
        tokio::process::Command::new("cargo")
            .args(["metadata", "--format-version", "1", "--no-deps", "--offline"])
            .current_dir(repo)
            // A pinned toolchain the machine lacks is a failure here, not a download.
            .env("RUSTUP_AUTO_INSTALL", "0")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| Error::InvalidInput {
        field: "repo_path",
        reason: format!("`cargo metadata` did not finish within {}s", TIMEOUT.as_secs()),
    })?
    .map_err(|e| Error::InvalidInput {
        field: "repo_path",
        reason: format!("could not run `cargo metadata`: {e}"),
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first: String = stderr.lines().take(3).collect::<Vec<_>>().join(" | ");
        return Err(Error::InvalidInput {
            field: "repo_path",
            reason: format!("`cargo metadata` failed: {first}"),
        });
    }
    String::from_utf8(output.stdout).map_err(|_| Error::InvalidInput {
        field: "repo_path",
        reason: "`cargo metadata` printed non-UTF-8".to_string(),
    })
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    target_directory: Option<String>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    manifest_path: String,
    dependencies: Vec<Dependency>,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Dependency {
    /// Set for a dependency given by path: the one kind that names a member.
    path: Option<String>,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
    src_path: String,
}

/// The workspace's packages, as repo-relative records, and what was left out.
/// What `cargo metadata` said: the packages, the target directory, what was left out.
type Parsed = (Vec<BuildPackage>, Option<PathBuf>, Vec<String>);

fn parse_metadata(json: &str, repo: &Path) -> Result<Parsed, Error> {
    let meta: Metadata = serde_json::from_str(json).map_err(|e| Error::InvalidInput {
        field: "repo_path",
        reason: format!("`cargo metadata` printed something unreadable: {e}"),
    })?;
    let relative = |path: &str| -> Option<String> {
        let path = dunce::simplified(Path::new(path));
        path.strip_prefix(repo)
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
    };
    let mut skipped = Vec::new();
    // A dependency is on a member when it is given by the path of that member:
    // a registry dependency that happens to share a member's name is not.
    let member_dirs: BTreeMap<String, &str> = meta
        .packages
        .iter()
        .filter_map(|p| {
            let manifest = relative(&p.manifest_path)?;
            let dir = manifest.strip_suffix("Cargo.toml").unwrap_or("").trim_end_matches('/').to_string();
            Some((dir, p.name.as_str()))
        })
        .collect();
    let mut out: BTreeMap<String, BuildPackage> = BTreeMap::new();
    for package in &meta.packages {
        let Some(manifest) = relative(&package.manifest_path) else {
            skipped.push(format!(
                "package '{}' lives outside the repository ({}) and was not recorded",
                package.name, package.manifest_path
            ));
            continue;
        };
        let dir = manifest.strip_suffix("Cargo.toml").unwrap_or("").trim_end_matches('/').to_string();
        let targets = package
            .targets
            .iter()
            .filter_map(|t| {
                Some(BuildTarget {
                    name: t.name.clone(),
                    kind: t.kind.first()?.clone(),
                    root: relative(&t.src_path)?,
                })
            })
            .collect();
        out.insert(
            package.name.clone(),
            BuildPackage {
                name: package.name.clone(),
                dir,
                manifest,
                manifest_hash: None,
                dependencies: package
                    .dependencies
                    .iter()
                    .filter_map(|d| member_dirs.get(&relative(d.path.as_deref()?)?).copied())
                    .filter(|name| *name != package.name)
                    .map(str::to_string)
                    .collect(),
                targets,
            },
        );
    }
    // A dependency on a package left out is not a dependency between recorded ones.
    let kept: BTreeSet<String> = out.keys().cloned().collect();
    for p in out.values_mut() {
        p.dependencies.retain(|d| kept.contains(d));
    }
    let target_dir = meta.target_directory.map(PathBuf::from);
    Ok((out.into_values().collect(), target_dir, skipped))
}

/// Every unit under the target directory whose crate belongs to exactly one
/// recorded package. A unit is cargo's own: configuration plus the dep-info
/// file stem, which encodes profile, features and dependencies; nothing is
/// parsed out of it, so two units cannot be merged. A crate name two packages
/// share is attributed to neither. Inputs are what the compiler read then; the
/// files may have changed since, which is for the reader of an input to check.
fn observed_units(target_dir: &Path, repo: &Path, packages: &[BuildPackage]) -> Vec<BuildUnit> {
    let mut package_of: BTreeMap<String, Option<&str>> = BTreeMap::new();
    for p in packages {
        for t in &p.targets {
            package_of
                .entry(t.name.replace('-', "_"))
                .and_modify(|owner| {
                    if *owner != Some(p.name.as_str()) {
                        *owner = None;
                    }
                })
                .or_insert(Some(p.name.as_str()));
        }
    }
    let mut units = Vec::new();
    for (configuration, deps) in profile_dirs(target_dir) {
        let Ok(entries) = std::fs::read_dir(&deps) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(stem) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".d")) else {
                continue;
            };
            let Some((krate, _)) = split_unit(stem) else { continue };
            let Some(Some(package)) = package_of.get(krate) else { continue };
            let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else { continue };
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            units.push(BuildUnit {
                package: package.to_string(),
                target: krate.to_string(),
                configuration: configuration.clone(),
                unit: stem.to_string(),
                observed_at: chrono::DateTime::<Utc>::from(modified).to_rfc3339(),
                inputs: parse_dep_info(&text, repo),
            });
        }
    }
    units
}

/// Files the topology depends on that are not member manifests: the workspace
/// manifest (which can declare members and inherited dependencies), the lock
/// file, cargo configuration and the toolchain file. Absent ones are skipped.
pub(crate) const TOPOLOGY_INPUT_PATHS: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    ".cargo/config.toml",
    ".cargo/config",
    "rust-toolchain.toml",
    "rust-toolchain",
];

fn topology_inputs_of(repo: &Path, packages: &[BuildPackage]) -> Vec<TopologyInput> {
    TOPOLOGY_INPUT_PATHS
        .iter()
        .filter(|path| !packages.iter().any(|p| p.manifest == **path))
        .filter_map(|path| {
            let content = std::fs::read_to_string(repo.join(path)).ok()?;
            Some(TopologyInput { path: path.to_string(), content_hash: crate::tools::ingest_symbols::sha256_hex(&content) })
        })
        .collect()
}

/// `<crate>-<16 hex digits>`: cargo's unit file stem.
fn split_unit(stem: &str) -> Option<(&str, &str)> {
    let (krate, hash) = stem.rsplit_once('-')?;
    (hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some((krate, hash))
}

/// Every `deps` directory under the target directory, named by its profile:
/// `debug`, or `<triple>/debug` when cross-compiled.
fn profile_dirs(target_dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(target_dir) else { return out };
    for entry in entries.flatten() {
        let (name, dir) = (entry.file_name().to_string_lossy().to_string(), entry.path());
        if dir.join("deps").is_dir() {
            out.push((name.clone(), dir.join("deps")));
        } else if let Ok(inner) = std::fs::read_dir(&dir) {
            for sub in inner.flatten() {
                if sub.path().join("deps").is_dir() {
                    out.push((format!("{name}/{}", sub.file_name().to_string_lossy()), sub.path().join("deps")));
                }
            }
        }
    }
    out
}

/// The files named by the first rule of a dep-info file that lie in the
/// repository, outside its target directory, repo-relative.
fn parse_dep_info(text: &str, repo: &Path) -> BTreeSet<String> {
    let Some(line) = text.lines().next() else { return BTreeSet::new() };
    let Some((_, inputs)) = line.split_once(": ") else { return BTreeSet::new() };
    let inputs = inputs.replace("\\ ", "\u{1}");
    inputs
        .split(' ')
        .filter(|t| !t.is_empty())
        .filter_map(|token| {
            let token = token.replace('\u{1}', " ");
            let path = dunce::simplified(Path::new(&token)).to_path_buf();
            let relative = match path.strip_prefix(repo) {
                Ok(inside) => inside.to_path_buf(),
                Err(_) if path.has_root() || path.is_absolute() => return None,
                Err(_) => path,
            };
            let relative = relative.to_string_lossy().replace('\\', "/");
            // `src/../x.toml` is `x.toml` under the crate: `include_str!("../x")`.
            let mut parts: Vec<&str> = Vec::new();
            for part in relative.split('/').filter(|p| !p.is_empty() && *p != ".") {
                if part == ".." {
                    parts.pop()?;
                } else {
                    parts.push(part);
                }
            }
            let relative = parts.join("/");
            (!relative.starts_with("target/")).then_some(relative)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_becomes_repo_relative_packages() {
        let repo = Path::new("/work/repo");
        let json = r#"{"packages":[
          {"name":"app","manifest_path":"/work/repo/crates/app/Cargo.toml",
           "dependencies":[{"name":"core","path":"/work/repo/crates/core"},{"name":"serde"},{"name":"app","path":"/work/repo/crates/app"},{"name":"far","path":"/elsewhere/far"}],
           "targets":[{"name":"app","kind":["lib"],"src_path":"/work/repo/crates/app/src/lib.rs"},
                      {"name":"smoke","kind":["test"],"src_path":"/work/repo/crates/app/tests/smoke.rs"}]},
          {"name":"core","manifest_path":"/work/repo/crates/core/Cargo.toml","dependencies":[],"targets":[]},
          {"name":"far","manifest_path":"/elsewhere/far/Cargo.toml","dependencies":[{"name":"core"}],"targets":[]}
        ]}"#;
        let (packages, _, skipped) = parse_metadata(json, repo).unwrap();
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        let app = packages.iter().find(|p| p.name == "app").unwrap();
        assert_eq!((app.dir.as_str(), app.manifest.as_str()), ("crates/app", "crates/app/Cargo.toml"));
        // Other workspace members only: not `serde`, not itself.
        assert_eq!(app.dependencies.iter().collect::<Vec<_>>(), ["core"]);
        assert_eq!(app.targets[1], BuildTarget {
            name: "smoke".into(),
            kind: "test".into(),
            root: "crates/app/tests/smoke.rs".into(),
        });
        assert!(packages.iter().all(|p| p.name != "far"));
    }

    #[test]
    fn a_registry_dependency_sharing_a_members_name_is_not_that_member() {
        let repo = Path::new("/work/repo");
        let json = r#"{"packages":[
          {"name":"app","manifest_path":"/work/repo/app/Cargo.toml","dependencies":[{"name":"core"}],"targets":[]},
          {"name":"core","manifest_path":"/work/repo/core/Cargo.toml","dependencies":[],"targets":[]}
        ]}"#;
        let (packages, _, _) = parse_metadata(json, repo).unwrap();
        assert!(packages.iter().find(|p| p.name == "app").unwrap().dependencies.is_empty());
    }

    #[test]
    fn dep_info_inputs_are_the_repo_files_the_compiler_read() {
        let repo = Path::new("/work/repo");
        let text = "/work/repo/target/debug/deps/lib-0123456789abcdef.d: src/lib.rs ./migrations/0001.sql /work/repo/src/a.rs src/x/../b.rs /home/u/.cargo/registry/x.rs target/debug/build/out.rs\n\nsrc/lib.rs:\n";
        let inputs = parse_dep_info(text, repo);
        assert_eq!(
            inputs.iter().map(String::as_str).collect::<Vec<_>>(),
            ["migrations/0001.sql", "src/a.rs", "src/b.rs", "src/lib.rs"]
        );
        assert_eq!(split_unit("lib-0123456789abcdef"), Some(("lib", "0123456789abcdef")));
        assert_eq!(split_unit("libweaver"), None);
    }
}
