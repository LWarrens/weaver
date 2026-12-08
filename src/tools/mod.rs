pub mod adr_lineage;
pub mod check_consistency;
pub mod find_stale_decisions;
pub mod propose_links;
pub mod trace_symbol_history;
pub mod retract;
pub mod diff_architecture;
pub mod sync_incremental;
pub mod architecture_query;
pub mod decision_coverage;
pub mod index_status;
pub mod list_repos;
pub mod delete_repo;
pub mod validate_adr;
pub mod embed_all;
pub mod find_decisions;
pub mod generate_adr_draft;
pub mod generate_adr_patch;
pub mod get_architecture;
pub mod get_graph_snapshot;
pub mod get_graph_schema;
pub mod impact_of;
pub mod ingest_symbols;
pub mod inspect_change;
pub mod record_episode;
pub mod json_utils;
pub mod sync_adrs;
pub mod sync_bazel_capture;
pub mod sync_build_graph;
pub mod sync_commits;
pub mod sync_prs;
pub mod trace_call_path;
pub mod focused_file_brief;
pub mod freshness;
pub mod verify_claims;
pub mod verify_evidence;
pub mod verify_index_integrity;

/// Relationships no walk followed, because a name did not settle on one symbol.
/// Their absence from a result does not mean they are absent from the code.
#[derive(Debug, serde::Serialize)]
pub struct UnresolvedReport {
    /// One entry per name and candidate set, up to `ENTRIES`.
    pub names: Vec<UnresolvedName>,
    /// How many relationships have candidates, in all.
    pub total: usize,
    /// Names referred to that no stored symbol has (external or unindexed),
    /// up to `UNINDEXED`.
    pub unindexed: Vec<String>,
    pub unindexed_total: usize,
}

#[derive(Debug, serde::Serialize)]
pub struct UnresolvedName {
    pub to_name: String,
    pub edge_type: String,
    /// "ambiguous-caller" | "ambiguous-target" | "several-definitions" |
    /// "not-indexed"
    pub reason: String,
    /// "file:line name" of each symbol it may mean, up to `SHOWN`.
    pub candidates: Vec<String>,
    pub candidates_total: usize,
    /// "file:line name" of each symbol that may refer to it, up to `SHOWN`.
    pub callers: Vec<String>,
    pub callers_total: usize,
}

impl UnresolvedReport {
    const ENTRIES: usize = 10;
    const SHOWN: usize = 5;
    const UNINDEXED: usize = 25;

    /// `None` when every relationship settled.
    fn of(found: Vec<crate::storage::sqlite::Unsettled>) -> Option<Self> {
        use std::collections::{BTreeMap, BTreeSet};
        if found.is_empty() {
            return None;
        }
        let anchor = |s: &crate::storage::sqlite::SymbolRow| match s.line {
            Some(line) => format!("{}:{line} {}", s.file, s.name),
            None => format!("{} {}", s.file, s.name),
        };
        let mut unindexed = BTreeSet::new();
        // (name, edge type, reason, candidates) -> callers
        let mut names: BTreeMap<(String, String, String, Vec<String>), BTreeSet<String>> =
            BTreeMap::new();
        let mut total = 0;
        for u in found {
            if u.targets.is_empty() {
                unindexed.insert(u.to_name);
                continue;
            }
            total += 1;
            let candidates = u.targets.iter().map(anchor).collect();
            names
                .entry((u.to_name, u.edge_type, u.reason, candidates))
                .or_default()
                .extend(u.callers.iter().map(anchor));
        }
        let mut names: Vec<UnresolvedName> = names
            .into_iter()
            .map(|((to_name, edge_type, reason, candidates), callers)| UnresolvedName {
                candidates_total: candidates.len(),
                candidates: candidates.into_iter().take(Self::SHOWN).collect(),
                callers_total: callers.len(),
                callers: callers.into_iter().take(Self::SHOWN).collect(),
                to_name,
                edge_type,
                reason,
            })
            .collect();
        // Calls first, then the names with the fewest candidates: the ones a
        // reader can settle.
        names.sort_by_key(|n| (n.edge_type != "calls", n.candidates_total));
        names.truncate(Self::ENTRIES);
        let unindexed_total = unindexed.len();
        Some(Self {
            names,
            total,
            unindexed: unindexed.into_iter().take(Self::UNINDEXED).collect(),
            unindexed_total,
        })
    }
}

/// Says which of several same-named symbols (ordered) was used, and what else
/// matched.
fn ambiguity_warning(name: &str, matches: &[crate::storage::sqlite::SymbolRow]) -> String {
    const SHOWN: usize = 10;
    let at = |s: &crate::storage::sqlite::SymbolRow| match s.line {
        Some(line) => format!("{}:{line}", s.file),
        None => s.file.clone(),
    };
    let others: Vec<String> = matches.iter().skip(1).take(SHOWN).map(at).collect();
    format!(
        "'{name}' names {} symbols; using {}, also: {}{}; pass `file` to choose",
        matches.len(),
        at(&matches[0]),
        others.join(", "),
        if matches.len() > SHOWN + 1 { ", …" } else { "" }
    )
}
