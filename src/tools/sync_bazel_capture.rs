//! Record what a captured Bazel query says about the repository. Weaver never
//! runs Bazel: the caller captures the output of the native tools and names the
//! files.
//!
//! - `bazel query '<scope>' --output=streamed_jsonproto > query.jsonl`
//!   declares targets, their membership (`srcs`, `hdrs`, ...) and dependencies.
//!   It is blind to configuration: a `select()` shows every branch.
//! - `bazel cquery '<targets>' --output=jsonproto > cquery.json` (optional)
//!   gives the same for a target under one configuration, with that
//!   configuration's identity.
//!
//! Labels are kept as Bazel states them. Nothing here is a package, a crate or
//! a Cargo concept; what it shares with the Cargo lane is only how a changed
//! file is reported (see `inspect_change_against_decisions`).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use chrono::Utc;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::storage::sqlite::{
    BazelCapture, BazelConfiguration, BazelRelation, BazelTarget, DEPENDENCY_ATTRIBUTES, KIND_EXTERNAL, KIND_TARGET,
    KIND_UNKNOWN, MEMBER_ATTRIBUTES,
};
use crate::storage::SqliteStore;
use crate::tools::ingest_symbols::sha256_hex;

const MAX_CAPTURE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SyncBazelCaptureParams {
    /// Absolute path to the repository root the labels are relative to.
    pub repo_path: String,
    /// Absolute path to the captured output of
    /// `bazel query ... --output=streamed_jsonproto`.
    pub query_output: String,
    /// Absolute path to the captured output of
    /// `bazel cquery ... --output=jsonproto`, for configuration identity and
    /// configured membership.
    #[serde(default)]
    pub cquery_output: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SyncBazelCaptureResult {
    pub targets: usize,
    pub relations: usize,
    /// Relations resolved under a configuration (from `cquery`).
    pub configured_relations: usize,
    pub configurations: usize,
    pub rows_opened: usize,
    pub rows_closed: usize,
    pub warnings: Vec<String>,
}

pub async fn run(
    store: &Arc<SqliteStore>,
    params: SyncBazelCaptureParams,
) -> Result<SyncBazelCaptureResult, Error> {
    let repo_path = dunce::canonicalize(&params.repo_path).map_err(|_| Error::InvalidInput {
        field: "repo_path",
        reason: format!("path does not exist or is not accessible: {}", params.repo_path),
    })?;
    let repo_str = repo_path.to_str().ok_or_else(|| Error::InvalidInput {
        field: "repo_path",
        reason: "path contains non-UTF-8 characters".to_string(),
    })?;
    let (query_text, captured_at) = read_capture(&params.query_output, "query_output")?;
    let cquery_text = params
        .cquery_output
        .as_deref()
        .map(|p| read_capture(p, "cquery_output").map(|(t, _)| t))
        .transpose()?;

    let mut warnings = Vec::new();
    let mut capture = parse_query(&query_text)?;
    if let Some(text) = &cquery_text {
        parse_cquery(text, &mut capture)?;
    }
    capture.query_hash = sha256_hex(&query_text);
    capture.cquery_hash = cquery_text.as_deref().map(sha256_hex);
    capture.captured_at = captured_at;

    let unknown = capture.relations.iter().filter(|r| r.to_kind == KIND_UNKNOWN).map(|r| r.to.as_str()).collect::<BTreeSet<_>>().len();
    if unknown > 0 {
        warnings.push(format!(
            "{unknown} label(s) are of unknown kind: not described by this capture (source files, generated files, or targets outside its scope); recorded as stated"
        ));
    }
    let missing = capture
        .relations
        .iter()
        .filter_map(|r| r.to_path.as_deref())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|p| !repo_path.join(p).exists())
        .count();
    if missing > 0 {
        warnings.push(format!(
            "{missing} file label(s) are not in the working tree: generated outputs, or a capture of another checkout"
        ));
    }

    let repo = store.upsert_repository(repo_str, None).await?;
    let _writer = store.lock_repository(repo.id).await?;
    let recorded = store
        .record_bazel_capture(repo.id, &capture, &Utc::now().to_rfc3339())
        .await?;
    crate::tools::freshness::record_lane(store, repo.id, &repo_path, "build", "ok").await;

    Ok(SyncBazelCaptureResult {
        targets: capture.targets.len(),
        relations: capture.relations.iter().filter(|r| r.configuration.is_none()).count(),
        configured_relations: capture.relations.iter().filter(|r| r.configuration.is_some()).count(),
        configurations: capture.configurations.len(),
        rows_opened: recorded.opened,
        rows_closed: recorded.closed,
        warnings,
    })
}

/// The file's text and when it was written.
fn read_capture(path: &str, field: &'static str) -> Result<(String, String), Error> {
    let bad = |reason: String| Error::InvalidInput { field, reason };
    let meta = std::fs::metadata(Path::new(path)).map_err(|e| bad(format!("cannot read {path}: {e}")))?;
    if meta.len() > MAX_CAPTURE_BYTES {
        return Err(bad(format!("{path} is larger than {} MiB", MAX_CAPTURE_BYTES >> 20)));
    }
    let text = std::fs::read_to_string(path).map_err(|e| bad(format!("cannot read {path}: {e}")))?;
    let at = meta
        .modified()
        .map(|t| chrono::DateTime::<Utc>::from(t).to_rfc3339())
        .unwrap_or_else(|_| Utc::now().to_rfc3339());
    Ok((text, at))
}

#[derive(Deserialize)]
struct Rule {
    name: String,
    #[serde(rename = "ruleClass")]
    rule_class: String,
    #[serde(default)]
    attribute: Vec<Attribute>,
}

#[derive(Deserialize)]
struct Attribute {
    name: String,
    #[serde(rename = "stringListValue", default)]
    list: Vec<String>,
}

#[derive(Deserialize)]
struct Streamed {
    #[serde(rename = "type")]
    kind: String,
    rule: Option<Rule>,
}

fn parse_query(text: &str) -> Result<BazelCapture, Error> {
    let mut rules = Vec::new();
    for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let record: Streamed = serde_json::from_str(line).map_err(|e| Error::InvalidInput {
            field: "query_output",
            reason: format!("line {}: not a streamed_jsonproto target: {e}", n + 1),
        })?;
        if let (true, Some(rule)) = (record.kind == "RULE", record.rule) {
            rules.push(rule);
        }
    }
    if rules.is_empty() {
        return Err(Error::InvalidInput {
            field: "query_output",
            reason: "no rule targets: expected `bazel query ... --output=streamed_jsonproto`".to_string(),
        });
    }
    let known: BTreeSet<&str> = rules.iter().map(|r| r.name.as_str()).collect();
    let mut capture = BazelCapture::default();
    for rule in &rules {
        capture.targets.push(BazelTarget { label: rule.name.clone(), rule_class: rule.rule_class.clone() });
        relations_of(rule, None, &known, &mut capture.relations);
    }
    Ok(capture)
}

#[derive(Deserialize)]
struct Cquery {
    #[serde(default)]
    results: Vec<CqueryResult>,
    #[serde(default)]
    configurations: Vec<CqueryConfiguration>,
}

#[derive(Deserialize)]
struct CqueryResult {
    target: CqueryTarget,
    configuration: Option<Checksum>,
}

#[derive(Deserialize)]
struct CqueryTarget {
    rule: Option<Rule>,
}

#[derive(Deserialize)]
struct Checksum {
    checksum: String,
}

#[derive(Deserialize)]
struct CqueryConfiguration {
    checksum: String,
    #[serde(default)]
    mnemonic: String,
    #[serde(rename = "platformName", default)]
    platform: String,
}

fn parse_cquery(text: &str, capture: &mut BazelCapture) -> Result<(), Error> {
    let parsed: Cquery = serde_json::from_str(text).map_err(|e| Error::InvalidInput {
        field: "cquery_output",
        reason: format!("not `bazel cquery --output=jsonproto`: {e}"),
    })?;
    let known: BTreeSet<String> = capture.targets.iter().map(|t| t.label.clone()).collect();
    let known: BTreeSet<&str> = known.iter().map(String::as_str).collect();
    for result in &parsed.results {
        let (Some(rule), Some(config)) = (&result.target.rule, &result.configuration) else { continue };
        relations_of(rule, Some(&config.checksum), &known, &mut capture.relations);
        capture.configured_targets.insert(rule.name.clone());
    }
    capture.configurations = parsed
        .configurations
        .into_iter()
        .map(|c| BazelConfiguration { checksum: c.checksum, mnemonic: c.mnemonic, platform: c.platform })
        .collect();
    Ok(())
}

/// The membership and dependency relations of one rule's attributes.
fn relations_of(rule: &Rule, configuration: Option<&str>, known: &BTreeSet<&str>, out: &mut BTreeSet<BazelRelation>) {
    for attribute in &rule.attribute {
        let member = MEMBER_ATTRIBUTES.contains(&attribute.name.as_str());
        if !member && !DEPENDENCY_ATTRIBUTES.contains(&attribute.name.as_str()) {
            continue;
        }
        for label in &attribute.list {
            let to_kind = if known.contains(label.as_str()) {
                KIND_TARGET
            } else if label.starts_with('@') {
                KIND_EXTERNAL
            } else {
                KIND_UNKNOWN
            };
            out.insert(BazelRelation {
                from: rule.name.clone(),
                attribute: attribute.name.clone(),
                to: label.clone(),
                to_kind: to_kind.to_string(),
                to_path: (member && to_kind == KIND_UNKNOWN).then(|| file_path(label)).flatten(),
                configuration: configuration.map(str::to_string),
            });
        }
    }
}

/// `//pkg/dir:file.h` is `pkg/dir/file.h` of this repository; `@repo//...` is not.
fn file_path(label: &str) -> Option<String> {
    let rest = label.strip_prefix("//")?;
    let (package, name) = rest.split_once(':')?;
    Some(if package.is_empty() { name.to_string() } else { format!("{package}/{name}") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_keep_bazels_names_and_files_map_to_repository_paths() {
        assert_eq!(file_path("//absl/base:config.h").as_deref(), Some("absl/base/config.h"));
        assert_eq!(file_path("//:LICENSE").as_deref(), Some("LICENSE"));
        assert_eq!(file_path("@rules_cc//cc:defs.bzl"), None);
        let text = r#"{"type":"RULE","rule":{"name":"//a:lib","ruleClass":"cc_library","attribute":[{"name":"srcs","stringListValue":["//a:x.cc","//a:gen"]},{"name":"deps","stringListValue":["@ext//:y","//a:gen"]},{"name":"copts","stringListValue":["-O2"]}]}}
{"type":"RULE","rule":{"name":"//a:gen","ruleClass":"genrule","attribute":[]}}"#;
        let c = parse_query(text).unwrap();
        assert_eq!(c.targets.len(), 2);
        let rels: Vec<_> = c.relations.iter().map(|r| (r.attribute.as_str(), r.to.as_str(), r.to_path.as_deref())).collect();
        // `//a:gen` is a target in the capture, not a file; copts are not a relation.
        assert!(rels.contains(&("srcs", "//a:gen", None)), "{rels:?}");
        let kinds: Vec<_> = c.relations.iter().map(|r| (r.to.as_str(), r.to_kind.as_str())).collect();
        assert!(kinds.contains(&("//a:gen", "target")) && kinds.contains(&("@ext//:y", "external")) && kinds.contains(&("//a:x.cc", "unknown")), "{kinds:?}");
        assert!(rels.contains(&("srcs", "//a:x.cc", Some("a/x.cc"))), "{rels:?}");
        assert!(rels.contains(&("deps", "@ext//:y", None)), "{rels:?}");
        assert_eq!(c.relations.len(), 4);
    }
}
