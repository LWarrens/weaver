//! The build topology lane: packages, the dependencies between them and their
//! build targets, as the repository's build system declares them
//! (docs/REFACTOR.md D46). Belief time only, written the way every lane is:
//! a row that changed is closed and a new one inserted; one that did not is
//! left alone.

use std::collections::{BTreeMap, BTreeSet};

use sqlx::Row;
use uuid::Uuid;

use super::reconcile::{reconcile, Observation, Reconciled, Values};
use super::SqliteStore;
use crate::error::Error;

/// One build target of a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildTarget {
    pub name: String,
    pub kind: String,
    /// Repo-relative entry file.
    pub root: String,
}

/// A package as the build system reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildPackage {
    pub name: String,
    /// Repo-relative, '/'-separated; empty for the repository root.
    pub dir: String,
    pub manifest: String,
    /// sha256 of the manifest as it was read; `None` when it could not be.
    /// The evidence the topology gives is bound to this content.
    pub manifest_hash: Option<String>,
    /// Names of the other packages of the workspace it depends on, by path:
    /// declared in the manifest and resolved to a member of the workspace.
    pub dependencies: BTreeSet<String>,
    pub targets: Vec<BuildTarget>,
}

/// What a compiler read for one compilation unit, as last observed. A unit is
/// what cargo calls one: its dep-info file stem encodes profile, features and
/// dependencies, so the stem within a configuration is the identity and nothing
/// is parsed out of it. Observed membership, not declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildUnit {
    pub package: String,
    /// Cargo's crate name.
    pub target: String,
    /// Where under the target directory the unit was built: `debug`,
    /// `x86_64-pc-windows-msvc/release`.
    pub configuration: String,
    /// Cargo's own id for the unit: the dep-info file stem.
    pub unit: String,
    /// When the compiler wrote the dep-info (event time).
    pub observed_at: String,
    /// Repo-relative paths of the files it read, as it read them then. They
    /// may have changed or gone since; that is a question about the file now,
    /// not about what was observed.
    pub inputs: BTreeSet<String>,
}

impl BuildUnit {
    pub fn key(&self) -> String {
        format!("{}|{}|{}", self.package, self.configuration, self.unit)
    }
}

/// A file the topology was read from besides member manifests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopologyInput {
    pub path: String,
    pub content_hash: String,
}

/// What a recording changed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct BuildRecorded {
    pub packages: usize,
    pub dependencies: usize,
    pub targets: usize,
    /// Compilation units whose dep-info was read this time.
    pub units: usize,
    /// Earlier observations kept though their dep-info is no longer on disk:
    /// the compiler did observe them, whether or not the artifact survives.
    pub retained_units: usize,
    /// Rows closed because they changed or are gone.
    pub closed: usize,
    /// Rows inserted because they are new or changed.
    pub opened: usize,
}

/// A package a change reaches, and why.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AffectedPackage {
    pub name: String,
    pub dir: String,
    /// The changed files that belong to it, and on what basis; empty when it
    /// is reached through a dependency.
    pub changed_files: Vec<OwnedFile>,
    /// When the compiler last built it, if it was observed to compile a changed file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    /// Packages it declares a dependency on that the change reaches; empty
    /// when it owns a changed file. Reach is declared, not proof that the
    /// changed code is used.
    pub through: Vec<String>,
    /// Test targets of the package, by name.
    pub tests: Vec<String>,
    /// Targets whose entry file is itself a changed file.
    pub changed_targets: Vec<String>,
    /// Symbols of the changed files that this package's code refers to, by
    /// settled symbol relationships (at most five). Empty for a package
    /// reached only by a declared dependency: the build allows the use, the
    /// index did not see one. The index misses macro, trait and re-export
    /// uses, so empty is not proof of none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<String>,
}

/// Why a file belongs to a package.
pub const BASIS_DIRECTORY: &str = "directory";
pub const BASIS_OBSERVED: &str = "observed-input";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct OwnedFile {
    pub path: String,
    /// `directory`: a source or manifest under the package directory, by
    /// containment. `observed-input`: the compiler read it for a unit of the
    /// package. `directory+observed-input`: both.
    pub basis: String,
}

/// How many symbol relationships touching some files the recorded topology
/// gives no dependency path: marked, and still walked.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct BuildRelationships {
    pub qualified: usize,
}

/// A package with the packages it depends on directly.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PackageOverview {
    pub name: String,
    pub dir: String,
    pub depends_on: Vec<String>,
    pub test_targets: usize,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct BuildImpact {
    /// Packages owning a changed file first, then the ones that depend on them.
    pub packages: Vec<AffectedPackage>,
    /// Changed files no recorded package claims.
    pub unattributed: Vec<String>,
}

/// Whether a package's own files include this path: Rust sources, manifests
/// and the lock file. Mirrors the `build_file_owner` view; a test keeps the
/// two the same.
pub fn is_attributed(path: &str) -> bool {
    path.ends_with(".rs")
        || path == "Cargo.toml"
        || path.ends_with("/Cargo.toml")
        || path == "Cargo.lock"
}

fn contains_path(dir: &str, path: &str) -> bool {
    dir.is_empty() || path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}

fn some(s: &str) -> Option<String> {
    Some(s.to_string())
}

impl SqliteStore {
    /// Record what `sync_build_graph` observed. The topology (packages,
    /// dependencies, targets, topology inputs) is a whole-workspace report, so
    /// each is made equal to it. Compilation units are observations of single
    /// artifacts: one observed again is made equal to what was seen, one not
    /// observed this time is kept, since the compiler did see it.
    pub async fn record_build_graph(
        &self,
        repo_id: Uuid,
        system: &str,
        packages: &[BuildPackage],
        units: &[BuildUnit],
        topology_inputs: &[TopologyInput],
        at: &str,
    ) -> Result<BuildRecorded, Error> {
        let repo = repo_id.to_string();
        let mut tx = self.begin_write().await?;
        let mut out = BuildRecorded {
            packages: packages.len(),
            dependencies: packages.iter().map(|p| p.dependencies.len()).sum(),
            targets: packages.iter().map(|p| p.targets.len()).sum(),
            units: units.len(),
            ..Default::default()
        };
        let mut note = |r: Reconciled| {
            out.opened += r.opened;
            out.closed += r.closed;
        };
        let all = |_: &Values| true;
        let obs = Observation { repo: &repo, system: Some(system), at };

        let wanted: BTreeSet<Values> = packages
            .iter()
            .map(|p| vec![some(&p.name), some(&p.dir), some(&p.manifest), p.manifest_hash.clone()])
            .collect();
        note(reconcile(&mut tx, "build_packages", &["name", "dir", "manifest", "manifest_hash"], obs, &wanted, all).await?);

        let wanted: BTreeSet<Values> = packages
            .iter()
            .flat_map(|p| p.dependencies.iter().map(|d| vec![some(&p.name), some(d)]))
            .collect();
        note(reconcile(&mut tx, "build_dependencies", &["from_package", "to_package"], obs, &wanted, all).await?);

        let wanted: BTreeSet<Values> = packages
            .iter()
            .flat_map(|p| p.targets.iter().map(|t| vec![some(&p.name), some(&t.kind), some(&t.name), some(&t.root)]))
            .collect();
        note(reconcile(&mut tx, "build_targets", &["package", "kind", "name", "root"], obs, &wanted, all).await?);

        let wanted: BTreeSet<Values> =
            topology_inputs.iter().map(|t| vec![some(&t.path), some(&t.content_hash)]).collect();
        note(reconcile(&mut tx, "build_topology_inputs", &["path", "content_hash"], obs, &wanted, all).await?);

        // Units. A row is in scope when this observation saw the same unit
        // again (its dep-info is newer) or its package left the workspace.
        let present: BTreeSet<&str> = packages.iter().map(|p| p.name.as_str()).collect();
        let seen: BTreeSet<String> = units.iter().map(BuildUnit::key).collect();
        let wanted: BTreeSet<Values> = units
            .iter()
            .map(|u| {
                vec![some(&u.key()), some(&u.package), some(&u.target), some(&u.configuration), some(&u.unit), some(&u.observed_at)]
            })
            .collect();
        let r = reconcile(
            &mut tx,
            "build_units",
            &["unit_key", "package", "target", "configuration", "unit", "observed_at"],
            obs,
            &wanted,
            |v| {
                v[0].as_deref().is_some_and(|k| seen.contains(k))
                    || v[1].as_deref().is_some_and(|p| !present.contains(p))
            },
        )
        .await?;
        out.retained_units = r.kept;
        note(r);

        let wanted: BTreeSet<Values> = units
            .iter()
            .flat_map(|u| u.inputs.iter().map(|path| vec![some(&u.key()), some(&u.package), some(path)]))
            .collect();
        note(
            reconcile(
                &mut tx,
                "build_inputs",
                &["unit_key", "package", "path"],
                obs,
                &wanted,
                |v| {
                    v[0].as_deref().is_some_and(|k| seen.contains(k))
                        || v[1].as_deref().is_some_and(|p| !present.contains(p))
                },
            )
            .await?,
        );

        tx.commit().await?;
        Ok(out)
    }

    /// The packages as recorded at `at` (belief time), with their direct
    /// dependencies on each other and their number of test targets.
    pub async fn build_overview(&self, repo_id: Uuid, at: &str) -> Result<Vec<PackageOverview>, Error> {
        let repo = repo_id.to_string();
        let live = "valid_from <= ?2 AND (valid_to IS NULL OR valid_to > ?2)";
        let mut out: BTreeMap<String, PackageOverview> = sqlx::query(&format!(
            "SELECT name, dir FROM build_packages WHERE repo_id = ?1 AND {live}"
        ))
        .bind(&repo)
        .bind(at)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|r| {
            let name: String = r.get("name");
            (name.clone(), PackageOverview { name, dir: r.get("dir"), depends_on: vec![], test_targets: 0 })
        })
        .collect();
        for r in sqlx::query(&format!(
            "SELECT from_package, to_package FROM build_dependencies
             WHERE repo_id = ?1 AND {live} ORDER BY to_package"
        ))
        .bind(&repo)
        .bind(at)
        .fetch_all(&self.pool)
        .await?
        {
            if let Some(p) = out.get_mut(&r.get::<String, _>("from_package")) {
                p.depends_on.push(r.get("to_package"));
            }
        }
        for r in sqlx::query(&format!(
            "SELECT package, COUNT(*) AS n FROM build_targets
             WHERE repo_id = ?1 AND kind = 'test' AND {live} GROUP BY package"
        ))
        .bind(&repo)
        .bind(at)
        .fetch_all(&self.pool)
        .await?
        {
            if let Some(p) = out.get_mut(&r.get::<String, _>("package")) {
                p.test_targets = r.get::<i64, _>("n") as usize;
            }
        }
        Ok(out.into_values().collect())
    }

    /// The open packages with their manifests, by name.
    pub async fn recorded_packages(&self, repo_id: Uuid) -> Result<Vec<(String, String, String)>, Error> {
        Ok(sqlx::query(
            "SELECT name, dir, manifest FROM build_packages
             WHERE repo_id = ? AND valid_to IS NULL ORDER BY name",
        )
        .bind(repo_id.to_string())
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|r| (r.get("name"), r.get("dir"), r.get("manifest")))
        .collect())
    }

    /// The open build rows as comparable facts, for the integrity audit. Units
    /// and their inputs are included only for `units` when given: an
    /// observation whose dep-info is gone is legitimately retained, so the live
    /// record may hold more of them than a rebuild can see. Returns the facts
    /// and the identities of every open unit.
    pub async fn build_projection(
        &self,
        repo_id: Uuid,
        units: Option<&BTreeSet<String>>,
    ) -> Result<(BTreeMap<String, usize>, BTreeSet<String>), Error> {
        let repo = repo_id.to_string();
        let mut facts: BTreeMap<String, usize> = BTreeMap::new();
        let mut add = |fact: String| *facts.entry(fact).or_default() += 1;
        for r in sqlx::query("SELECT name, dir, manifest, manifest_hash FROM build_packages WHERE repo_id = ? AND valid_to IS NULL")
            .bind(&repo).fetch_all(&self.pool).await?
        {
            add(format!(
                "package {} {} {} {}",
                r.get::<String, _>("name"), r.get::<String, _>("dir"), r.get::<String, _>("manifest"),
                r.get::<Option<String>, _>("manifest_hash").unwrap_or_default()
            ));
        }
        for r in sqlx::query("SELECT from_package, to_package FROM build_dependencies WHERE repo_id = ? AND valid_to IS NULL")
            .bind(&repo).fetch_all(&self.pool).await?
        {
            add(format!("dependency {}->{}", r.get::<String, _>("from_package"), r.get::<String, _>("to_package")));
        }
        for r in sqlx::query("SELECT package, kind, name, root FROM build_targets WHERE repo_id = ? AND valid_to IS NULL")
            .bind(&repo).fetch_all(&self.pool).await?
        {
            add(format!(
                "target {} {} {} {}",
                r.get::<String, _>("package"), r.get::<String, _>("kind"), r.get::<String, _>("name"), r.get::<String, _>("root")
            ));
        }
        for r in sqlx::query("SELECT path, content_hash FROM build_topology_inputs WHERE repo_id = ? AND valid_to IS NULL")
            .bind(&repo).fetch_all(&self.pool).await?
        {
            add(format!("topology {} {}", r.get::<String, _>("path"), r.get::<String, _>("content_hash")));
        }
        let mut keys = BTreeSet::new();
        for r in sqlx::query("SELECT unit_key, unit, observed_at FROM build_units WHERE repo_id = ? AND valid_to IS NULL")
            .bind(&repo).fetch_all(&self.pool).await?
        {
            let key: String = r.get("unit_key");
            if units.is_none_or(|u| u.contains(&key)) {
                add(format!("unit {key} {} {}", r.get::<String, _>("unit"), r.get::<String, _>("observed_at")));
            }
            keys.insert(key);
        }
        for r in sqlx::query("SELECT unit_key, path FROM build_inputs WHERE repo_id = ? AND valid_to IS NULL")
            .bind(&repo).fetch_all(&self.pool).await?
        {
            let key: String = r.get("unit_key");
            if units.is_none_or(|u| u.contains(&key)) {
                add(format!("input {key} {}", r.get::<String, _>("path")));
            }
        }
        Ok((facts, keys))
    }

    /// Every file the recorded topology was read from, with the content hash
    /// it had: member manifests and the other inputs. For a check against disk.
    pub async fn build_recorded_hashes(&self, repo_id: Uuid) -> Result<Vec<(String, String)>, Error> {
        Ok(sqlx::query(
            "SELECT manifest AS path, manifest_hash AS hash FROM build_packages
              WHERE repo_id = ?1 AND valid_to IS NULL AND manifest_hash IS NOT NULL
             UNION
             SELECT path, content_hash FROM build_topology_inputs WHERE repo_id = ?1 AND valid_to IS NULL
             ORDER BY 1",
        )
        .bind(repo_id.to_string())
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|r| (r.get("path"), r.get("hash")))
        .collect())
    }

    /// The packages a change reaches: the ones owning `files`, then every
    /// package that depends on one of them, directly or not.
    pub async fn build_impact(&self, repo_id: Uuid, files: &[String]) -> Result<BuildImpact, Error> {
        let packages = self.recorded_packages(repo_id).await?;
        // package -> file -> (by directory, observed)
        let mut basis: BTreeMap<String, BTreeMap<String, (bool, bool)>> = BTreeMap::new();
        let mut unattributed = Vec::new();
        let wanted = serde_json::to_string(files).expect("strings serialize");
        let observed = sqlx::query(
            "SELECT bi.package, bi.path, MAX(u.observed_at) AS seen FROM build_inputs bi
             JOIN build_units u ON u.repo_id = bi.repo_id AND u.system = bi.system AND u.unit_key = bi.unit_key
             WHERE bi.repo_id = ? AND bi.valid_to IS NULL AND u.valid_to IS NULL
               AND bi.path IN (SELECT value FROM json_each(?))
             GROUP BY bi.package, bi.path",
        )
        .bind(repo_id.to_string())
        .bind(wanted)
        .fetch_all(&self.pool)
        .await?;
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        for r in observed {
            let (package, path): (String, String) = (r.get("package"), r.get("path"));
            basis.entry(package.clone()).or_default().entry(path).or_default().1 = true;
            let at: String = r.get("seen");
            let latest = seen.entry(package).or_default();
            if at > *latest {
                *latest = at;
            }
        }
        for file in files {
            let owner = is_attributed(file)
                .then(|| {
                    packages
                        .iter()
                        .filter(|(_, dir, _)| contains_path(dir, file))
                        .max_by_key(|(_, dir, _)| dir.len())
                })
                .flatten();
            if let Some((name, _, _)) = owner {
                basis.entry(name.clone()).or_default().entry(file.clone()).or_default().0 = true;
            }
            if !basis.values().any(|f| f.contains_key(file)) {
                unattributed.push(file.clone());
            }
        }
        let owned: BTreeMap<String, Vec<OwnedFile>> = basis
            .into_iter()
            .map(|(package, files)| {
                let files = files
                    .into_iter()
                    .map(|(path, (dir, obs))| OwnedFile {
                        path,
                        basis: match (dir, obs) {
                            (true, true) => format!("{BASIS_DIRECTORY}+{BASIS_OBSERVED}"),
                            (true, false) => BASIS_DIRECTORY.to_string(),
                            _ => BASIS_OBSERVED.to_string(),
                        },
                    })
                    .collect();
                (package, files)
            })
            .collect();
        if owned.is_empty() {
            return Ok(BuildImpact { packages: vec![], unattributed });
        }

        let roots = serde_json::to_string(&owned.keys().collect::<Vec<_>>()).expect("strings serialize");
        let dependents = sqlx::query(
            "SELECT from_package, to_package FROM build_reach
             WHERE repo_id = ? AND to_package IN (SELECT value FROM json_each(?))
             ORDER BY from_package, to_package",
        )
        .bind(repo_id.to_string())
        .bind(roots)
        .fetch_all(&self.pool)
        .await?;
        let mut through: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for r in dependents {
            let (from, to): (String, String) = (r.get("from_package"), r.get("to_package"));
            if !owned.contains_key(&from) {
                through.entry(from).or_default().push(to);
            }
        }

        let targets = sqlx::query(
            "SELECT package, name, kind, root FROM build_targets
             WHERE repo_id = ? AND valid_to IS NULL ORDER BY package, kind, name",
        )
        .bind(repo_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut tests: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut changed_targets: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for r in targets {
            let (package, name, kind, root): (String, String, String, String) =
                (r.get("package"), r.get("name"), r.get("kind"), r.get("root"));
            if kind == "test" {
                tests.entry(package.clone()).or_default().push(name.clone());
            }
            if owned.get(&package).is_some_and(|f| f.iter().any(|o| o.path == root)) {
                changed_targets.entry(package).or_default().push(format!("{kind} {name}"));
            }
        }

        let mut references: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for r in sqlx::query(
            "SELECT fo.package, ts.name AS symbol
             FROM resolved_symbol_edges se
             JOIN symbols ts ON ts.id = se.to_id
             JOIN files tf ON tf.id = ts.file_id
             JOIN symbols fs ON fs.id = se.from_id
             JOIN build_file_owner fo ON fo.file_id = fs.file_id
             WHERE tf.repo_id = ? AND tf.valid_to IS NULL AND se.valid_to IS NULL
               AND tf.path IN (SELECT value FROM json_each(?))
             GROUP BY fo.package, ts.name ORDER BY fo.package, COUNT(*) DESC, ts.name",
        )
        .bind(repo_id.to_string())
        .bind(serde_json::to_string(files).expect("strings serialize"))
        .fetch_all(&self.pool)
        .await?
        {
            let list = references.entry(r.get("package")).or_default();
            if list.len() < 5 {
                list.push(r.get("symbol"));
            }
        }

        let dir_of = |name: &str| {
            packages
                .iter()
                .find(|(n, _, _)| n == name)
                .map(|(_, d, _)| d.clone())
                .unwrap_or_default()
        };
        let affected = |name: String, changed_files: Vec<OwnedFile>, through: Vec<String>| AffectedPackage {
            dir: dir_of(&name),
            references: references.get(&name).cloned().unwrap_or_default(),
            observed_at: changed_files
                .iter()
                .any(|f| f.basis.contains(BASIS_OBSERVED))
                .then(|| seen.get(&name).cloned())
                .flatten(),
            tests: tests.get(&name).cloned().unwrap_or_default(),
            changed_targets: changed_targets.get(&name).cloned().unwrap_or_default(),
            name,
            changed_files,
            through,
        };
        let mut out: Vec<AffectedPackage> = owned
            .into_iter()
            .map(|(name, files)| affected(name, files, vec![]))
            .collect();
        let mut dependents: Vec<AffectedPackage> =
            through.into_iter().map(|(name, via)| affected(name, vec![], via)).collect();
        // The ones whose code was seen to use the change first.
        dependents.sort_by_key(|p| p.references.is_empty());
        out.extend(dependents);
        Ok(BuildImpact { packages: out, unattributed })
    }

    /// The package and, when asked, every package it depends on: names, and
    /// the repo-relative paths of the current files each owns.
    pub async fn package_files(
        &self,
        repo_id: Uuid,
        package: &str,
        with_dependencies: bool,
    ) -> Result<Option<(Vec<String>, Vec<String>)>, Error> {
        let known = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM build_packages WHERE repo_id = ? AND name = ? AND valid_to IS NULL",
        )
        .bind(repo_id.to_string())
        .bind(package)
        .fetch_one(&self.pool)
        .await?;
        if known == 0 {
            return Ok(None);
        }
        let mut names = vec![package.to_string()];
        if with_dependencies {
            names.extend(
                sqlx::query_scalar::<_, String>(
                    "SELECT to_package FROM build_reach WHERE repo_id = ? AND from_package = ?
                     ORDER BY to_package",
                )
                .bind(repo_id.to_string())
                .bind(package)
                .fetch_all(&self.pool)
                .await?,
            );
        }
        let wanted = serde_json::to_string(&names).expect("strings serialize");
        let files = sqlx::query_scalar::<_, String>(
            "SELECT f.path FROM build_file_owner o JOIN files f ON f.id = o.file_id
             WHERE o.repo_id = ?1 AND f.valid_to IS NULL
               AND o.package IN (SELECT value FROM json_each(?2))
             UNION
             SELECT f.path FROM build_inputs bi JOIN files f ON f.repo_id = bi.repo_id AND f.path = bi.path
             WHERE bi.repo_id = ?1 AND bi.valid_to IS NULL AND f.valid_to IS NULL
               AND bi.package IN (SELECT value FROM json_each(?2))
             ORDER BY 1",
        )
        .bind(repo_id.to_string())
        .bind(wanted)
        .fetch_all(&self.pool)
        .await?;
        Ok(Some((names, files)))
    }

    /// How many symbol relationships of `files` (either end) the recorded
    /// topology gives no dependency path.
    pub async fn build_relationships(
        &self,
        repo_id: Uuid,
        files: &[String],
    ) -> Result<BuildRelationships, Error> {
        let wanted = serde_json::to_string(files).expect("strings serialize");
        let qualified = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM build_qualified q
             JOIN symbol_edges se ON se.id = q.edge_id
             JOIN symbols a ON a.id = se.from_id JOIN files fa ON fa.id = a.file_id
             JOIN symbols b ON b.id = se.to_id JOIN files fb ON fb.id = b.file_id
             WHERE se.valid_to IS NULL AND fa.repo_id = ?1
               AND (fa.path IN (SELECT value FROM json_each(?2))
                 OR fb.path IN (SELECT value FROM json_each(?2)))",
        )
        .bind(repo_id.to_string())
        .bind(wanted)
        .fetch_one(&self.pool)
        .await?;
        Ok(BuildRelationships { qualified: qualified as usize })
    }
}
