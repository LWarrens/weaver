use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::error::Error;
use crate::storage::sqlite::{SchemaColumn, SqliteStore};

/// Relations that hold edges; `graph_edges` is the view traversals read.
const EDGE_TABLES: &[&str] = &[
    "graph_edges",
    "temporal_edges",
    "symbol_edges",
    "resolved_symbol_edges",
    "file_imports",
    "build_dependencies",
    "build_reach",
    "bazel_relations",
    "decision_code_links",
    "decision_git_links",
];

const NODE_TABLES: &[&str] = &[
    "repositories",
    "adr_documents",
    "decisions",
    "constraints",
    "files",
    "symbols",
    "commits",
    "pull_requests",
    "episodes",
    "entity_nodes",
    "build_packages",
    "build_targets",
    "bazel_targets",
    "build_units",
    "build_inputs",
];

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetGraphSchemaParams {
    #[serde(default)]
    pub include_counts: bool,
}

#[derive(Debug, Serialize)]
pub struct GetGraphSchemaResult {
    pub tables: Vec<TableSchema>,
    pub node_tables: &'static [&'static str],
    pub edge_tables: &'static [&'static str],
}

#[derive(Debug, Serialize)]
pub struct TableSchema {
    pub name: String,
    /// "table" or "view"
    pub kind: &'static str,
    pub role: &'static str,
    pub columns: Vec<SchemaColumn>,
    pub count: Option<i64>,
}

pub async fn run(
    store: &Arc<SqliteStore>,
    params: GetGraphSchemaParams,
) -> Result<GetGraphSchemaResult, Error> {
    let tables = store
        .schema_relations(params.include_counts)
        .await?
        .into_iter()
        .map(|r| TableSchema {
            kind: if r.is_view { "view" } else { "table" },
            role: table_role(&r.name),
            name: r.name,
            columns: r.columns,
            count: r.count,
        })
        .collect();

    Ok(GetGraphSchemaResult {
        tables,
        node_tables: NODE_TABLES,
        edge_tables: EDGE_TABLES,
    })
}

fn table_role(table: &str) -> &'static str {
    match table {
        "repositories" => "tracked repository root",
        "adr_documents" => "parsed ADR source documents",
        "decisions" => "architectural decisions from ADRs or episodes",
        "constraints" => "decision constraints extracted from ADRs or supplied episodes",
        "files" => "source file versions",
        "symbols" => "symbols declared by a file version (tree-sitter)",
        "symbol_refs" => "unresolved call and type references observed in a file version",
        "symbol_bindings" => "local variable-to-type bindings of a file version",
        "routes" => "HTTP routes observed in a file version",
        "symbol_edges" => "derived: calls and references between symbols, settled or not",
        "resolved_symbol_edges" => "view: the symbol edges that settled on one symbol; the ones walked",
        "build_packages" => "packages of the repository's build workspace, as its build system reports them (sync_build_graph)",
        "build_dependencies" => "a package declares a dependency on another of the workspace",
        "build_topology_inputs" => "files the build topology was read from besides member manifests (workspace manifest, lock file, cargo config, toolchain file), with their content hash",
        "build_qualified" => "view: relationships between files that directories place in two packages where the recorded topology gives the first no dependency path to the second: walked, and marked, never excluded",
        "bazel_captures" => "the captured Bazel query output the open Bazel rows came from",
        "bazel_targets" => "Bazel targets of a captured query: label, rule class, package",
        "bazel_relations" => "a Bazel target names a label in srcs/hdrs/data/deps; to_kind is target (the capture describes it), external, or unknown (not described: file, generated file, or outside the capture); configuration is null when declared by query, a checksum when resolved by cquery",
        "bazel_configurations" => "Bazel configurations a cquery capture resolved targets under: checksum, mnemonic, platform",
        "build_targets" => "build targets of a package: lib, bin, test, example, bench",
        "build_reach" => "view: every package a package depends on, directly or not",
        "build_file_owner" => "view: the package each Rust source or manifest version belongs to",
        "build_units" => "a compilation unit as cargo names it (configuration + dep-info file stem), with when the compiler wrote the dep-info; kept after the dep-info is gone",
        "build_inputs" => "a file a compilation unit read when it was observed (the file may have changed or gone since; not the same as lying under a package directory)",
        "file_imports" => "derived: resolved imports between files",
        "communities" => "derived: symbol clusters",
        "community_members" => "derived: symbols in each community",
        "commits" => "git commits, populated by sync_commits_from_git",
        "commit_files" => "files each commit touched",
        "commit_symbol_changes" => "symbols each commit added or removed",
        "pull_requests" => "pull requests, populated by sync_prs_from_git",
        "episodes" => "raw architectural events and discussions",
        "claims" => "verifiable assertions decomposed from decisions and constraints",
        "evidence_anchors" => "content-hashed citation spans backing each claim",
        "evidence_verifications" => "append-only per-anchor freshness checks against the working tree",
        "index_lanes" => "what each ingest lane last indexed",
        "decision_code_links" => "decision to file links",
        "decision_git_links" => "decision to commit or PR links",
        "temporal_edges" => "typed graph edges with no dedicated table",
        "graph_edges" => "view: every typed edge, whichever table stores it",
        "entity_nodes" => "canonical entities resolved from ADR and episode mentions",
        _ => "undocumented",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn describes_every_relation_of_the_live_schema() {
        let store = SqliteStore::connect("sqlite::memory:")
            .await
            .expect("store");
        store.run_migrations().await.expect("migrations");
        let store = Arc::new(store);

        let result = run(
            &store,
            GetGraphSchemaParams {
                include_counts: true,
            },
        )
        .await
        .expect("schema");

        let undocumented: Vec<&str> = result
            .tables
            .iter()
            .filter(|t| t.role == "undocumented")
            .map(|t| t.name.as_str())
            .collect();
        assert!(undocumented.is_empty(), "{undocumented:?}");
        for name in result.node_tables.iter().chain(result.edge_tables) {
            assert!(result.tables.iter().any(|t| t.name == *name), "{name}");
        }
        assert!(result
            .tables
            .iter()
            .all(|t| t.count.is_some() && !t.columns.is_empty()));
    }
}
