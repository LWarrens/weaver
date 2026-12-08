//! A captured Bazel query, recorded as Bazel states it (docs/REFACTOR.md D48).
//! Targets are named by label, membership and dependencies are relations
//! between labels, and a configuration is the identity `cquery` printed. None of
//! it is shaped like a Cargo package. Belief time only, like every lane.
//!
//! A capture covers the targets it describes and no others: recording one
//! closes only what it re-describes, so a narrower capture never reads as the
//! rest of the repository having gone.

use std::collections::{BTreeMap, BTreeSet};

use sqlx::Row;
use uuid::Uuid;

use super::reconcile::{reconcile, Observation, Reconciled, Values};
use super::SqliteStore;
use crate::error::Error;

pub const KIND_TARGET: &str = "target";
pub const KIND_EXTERNAL: &str = "external";
pub const KIND_UNKNOWN: &str = "unknown";

/// Attributes whose labels are files or targets a target is made of.
pub const MEMBER_ATTRIBUTES: &[&str] = &["srcs", "hdrs", "textual_hdrs", "data"];
/// Attributes whose labels are targets a target depends on.
pub const DEPENDENCY_ATTRIBUTES: &[&str] = &["deps", "implementation_deps"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BazelTarget {
    pub label: String,
    pub rule_class: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct BazelRelation {
    pub from: String,
    pub attribute: String,
    pub to: String,
    /// What the label is known to be: [`KIND_TARGET`] when the capture
    /// describes it as a rule, [`KIND_EXTERNAL`] for another repository's,
    /// otherwise [`KIND_UNKNOWN`]: a source file, a generated file, or a
    /// target outside what was captured. Not guessed.
    pub to_kind: String,
    /// Repo-relative path a label of unknown kind would have as a file of this
    /// repository, in a membership attribute.
    pub to_path: Option<String>,
    /// `None`: declared by `query`. `Some`: resolved by `cquery` under that configuration.
    pub configuration: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BazelConfiguration {
    pub checksum: String,
    pub mnemonic: String,
    pub platform: String,
}

#[derive(Debug, Clone, Default)]
pub struct BazelCapture {
    pub targets: Vec<BazelTarget>,
    pub relations: BTreeSet<BazelRelation>,
    /// Targets `cquery` described: the only ones whose configured relations
    /// this capture speaks for.
    pub configured_targets: BTreeSet<String>,
    pub configurations: Vec<BazelConfiguration>,
    pub query_hash: String,
    pub cquery_hash: Option<String>,
    pub captured_at: String,
}

#[derive(Debug, Default, Clone, Copy, serde::Serialize)]
pub struct BazelRecorded {
    pub opened: usize,
    pub closed: usize,
}

/// A target that has a changed file among its members.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BazelAffected {
    pub label: String,
    pub rule_class: String,
    pub files: Vec<crate::storage::sqlite::OwnedFile>,
    /// Configurations (mnemonic) under which the file was resolved as a member.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub configurations: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct BazelImpact {
    pub captured_at: String,
    pub targets: Vec<BazelAffected>,
    /// Targets that declare a dependency on one of the above, within what was
    /// captured, directly or not.
    pub dependents: Vec<String>,
    pub total_dependents: usize,
    /// The test targets among the dependents and the owners.
    pub tests: Vec<String>,
    pub unattributed: Vec<String>,
}

impl SqliteStore {
    /// Record a capture: re-describe the targets it describes (see the module
    /// note). The capture itself and the configurations it names are
    /// observations that happened, so they are kept, never closed.
    pub async fn record_bazel_capture(
        &self,
        repo_id: Uuid,
        capture: &BazelCapture,
        at: &str,
    ) -> Result<BazelRecorded, Error> {
        let repo = repo_id.to_string();
        let mut tx = self.begin_write().await?;
        let mut out = BazelRecorded::default();
        let mut note = |r: Reconciled| {
            out.opened += r.opened;
            out.closed += r.closed;
        };
        let s = |v: &str| Some(v.to_string());
        let never = |_: &Values| false;
        let obs = Observation { repo: &repo, system: None, at };

        let wanted = BTreeSet::from([vec![s(&capture.query_hash), capture.cquery_hash.clone(), s(&capture.captured_at)]]);
        note(reconcile(&mut tx, "bazel_captures", &["query_hash", "cquery_hash", "captured_at"], obs, &wanted, never).await?);

        let labels: BTreeSet<&str> = capture.targets.iter().map(|t| t.label.as_str()).collect();
        let wanted: BTreeSet<Values> = capture
            .targets
            .iter()
            .map(|t| {
                let package = t.label.trim_start_matches("//").split(':').next().unwrap_or_default();
                vec![s(&t.label), s(&t.rule_class), s(package)]
            })
            .collect();
        note(
            reconcile(&mut tx, "bazel_targets", &["label", "rule_class", "package"], obs, &wanted, |v| {
                v[0].as_deref().is_some_and(|l| labels.contains(l))
            })
            .await?,
        );

        // A relation is spoken for when its target was described; a configured
        // one only when `cquery` described it.
        let wanted: BTreeSet<Values> = capture
            .relations
            .iter()
            .map(|r| {
                vec![s(&r.from), s(&r.attribute), s(&r.to), s(&r.to_kind), r.to_path.clone(), r.configuration.clone()]
            })
            .collect();
        note(
            reconcile(
                &mut tx,
                "bazel_relations",
                &["from_label", "attribute", "to_label", "to_kind", "to_path", "configuration"],
                obs,
                &wanted,
                |v| {
                    let from = v[0].as_deref().unwrap_or_default();
                    if v[5].is_some() { capture.configured_targets.contains(from) } else { labels.contains(from) }
                },
            )
            .await?,
        );

        let wanted: BTreeSet<Values> = capture
            .configurations
            .iter()
            .map(|c| vec![s(&c.checksum), s(&c.mnemonic), s(&c.platform)])
            .collect();
        note(reconcile(&mut tx, "bazel_configurations", &["checksum", "mnemonic", "platform"], obs, &wanted, never).await?);

        tx.commit().await?;
        Ok(out)
    }

    /// The targets whose members include `files`, and what depends on them.
    /// `None` when no capture is recorded.
    pub async fn bazel_impact(&self, repo_id: Uuid, files: &[String]) -> Result<Option<BazelImpact>, Error> {
        let repo = repo_id.to_string();
        let Some(captured_at) = sqlx::query_scalar::<_, Option<String>>(
            "SELECT MAX(captured_at) FROM bazel_captures WHERE repo_id = ? AND valid_to IS NULL",
        )
        .bind(&repo)
        .fetch_one(&self.pool)
        .await?
        else {
            return Ok(None);
        };
        let wanted = serde_json::to_string(files).expect("strings serialize");
        let rows = sqlx::query(
            "SELECT r.from_label, t.rule_class, r.to_path, r.configuration, c.mnemonic
             FROM bazel_relations r
             JOIN bazel_targets t ON t.repo_id = r.repo_id AND t.label = r.from_label AND t.valid_to IS NULL
             LEFT JOIN bazel_configurations c ON c.repo_id = r.repo_id AND c.checksum = r.configuration AND c.valid_to IS NULL
             WHERE r.repo_id = ? AND r.valid_to IS NULL AND r.to_path IN (SELECT value FROM json_each(?))
               AND r.attribute IN ('srcs', 'hdrs', 'textual_hdrs', 'data')
             ORDER BY r.from_label, r.to_path",
        )
        .bind(&repo)
        .bind(&wanted)
        .fetch_all(&self.pool)
        .await?;
        // label -> (rule class, path -> (declared, configured), configurations)
        type Members = (String, BTreeMap<String, (bool, bool)>, BTreeSet<String>);
        let mut by_target: BTreeMap<String, Members> = BTreeMap::new();
        for r in rows {
            let entry = by_target
                .entry(r.get("from_label"))
                .or_insert_with(|| (r.get("rule_class"), BTreeMap::new(), BTreeSet::new()));
            let flags = entry.1.entry(r.get("to_path")).or_default();
            if r.get::<Option<String>, _>("configuration").is_some() {
                flags.1 = true;
                if let Some(m) = r.get::<Option<String>, _>("mnemonic") {
                    entry.2.insert(m);
                }
            } else {
                flags.0 = true;
            }
        }
        let attributed: BTreeSet<&String> = by_target.values().flat_map(|(_, files, _)| files.keys()).collect();
        let unattributed = files.iter().filter(|f| !attributed.contains(f)).cloned().collect();
        let roots: Vec<&String> = by_target.keys().collect();
        let mut dependents: Vec<(String, String)> = if roots.is_empty() {
            vec![]
        } else {
            sqlx::query(
                "WITH RECURSIVE rd(label) AS (
                     SELECT value FROM json_each(?2)
                     UNION
                     SELECT r.from_label FROM bazel_relations r JOIN rd ON r.to_label = rd.label
                     WHERE r.repo_id = ?1 AND r.valid_to IS NULL AND r.configuration IS NULL
                       AND r.attribute IN ('deps', 'implementation_deps')
                 )
                 SELECT t.label, t.rule_class FROM rd JOIN bazel_targets t
                   ON t.repo_id = ?1 AND t.label = rd.label AND t.valid_to IS NULL
                 ORDER BY t.label",
            )
            .bind(&repo)
            .bind(serde_json::to_string(&roots).expect("strings serialize"))
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| (r.get("label"), r.get("rule_class")))
            .collect()
        };
        let mut tests: Vec<String> = dependents
            .iter()
            .filter(|(_, class)| class.ends_with("_test"))
            .map(|(label, _)| label.clone())
            .collect();
        tests.truncate(20);
        let owners: BTreeSet<&String> = by_target.keys().collect();
        dependents.retain(|(label, _)| !owners.contains(label));
        let total_dependents = dependents.len();
        let targets = by_target
            .into_iter()
            .map(|(label, (rule_class, files, configurations))| BazelAffected {
                label,
                rule_class,
                files: files
                    .into_iter()
                    .map(|(path, (declared, configured))| crate::storage::sqlite::OwnedFile {
                        path,
                        basis: match (declared, configured) {
                            (true, true) => "declared-target+configured-target",
                            (_, true) => "configured-target",
                            _ => "declared-target",
                        }
                        .to_string(),
                    })
                    .collect(),
                configurations: configurations.into_iter().collect(),
            })
            .collect();
        Ok(Some(BazelImpact {
            captured_at,
            targets,
            dependents: dependents.into_iter().map(|(l, _)| l).take(20).collect(),
            total_dependents,
            tests,
            unattributed,
        }))
    }
}
