use serde::{Deserialize, Serialize};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// ADR status
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum AdrStatus {
    Proposed,
    Accepted,
    Deprecated,
    Superseded,
    Rejected,
    /// Unknown status string preserved as-is
    Unknown,
}

impl AdrStatus {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "proposed" => AdrStatus::Proposed,
            "accepted" => AdrStatus::Accepted,
            "deprecated" => AdrStatus::Deprecated,
            "superseded" => AdrStatus::Superseded,
            "rejected" => AdrStatus::Rejected,
            _ => AdrStatus::Unknown,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            AdrStatus::Proposed => "proposed",
            AdrStatus::Accepted => "accepted",
            AdrStatus::Deprecated => "deprecated",
            AdrStatus::Superseded => "superseded",
            AdrStatus::Rejected => "rejected",
            AdrStatus::Unknown => "unknown",
        }
    }
}

// ---------------------------------------------------------------------------
// Repository
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Repository {
    pub id: Uuid,
    pub path: String,
    pub name: Option<String>,
    pub ingested_at: String,
}

// ---------------------------------------------------------------------------
// ADR document
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdrDocument {
    pub id: Uuid,
    pub repo_id: Uuid,
    /// Human-readable ADR identifier, e.g. "ADR-0042"
    pub adr_id: String,
    pub title: String,
    pub status: AdrStatus,
    /// Date string from the ADR header (ISO-8601 date)
    pub date: Option<String>,
    pub context: Option<String>,
    pub decision: Option<String>,
    pub consequences: Option<String>,
    /// ADR IDs this document supersedes
    pub supersedes: Vec<String>,
    /// ADR ID this document is superseded by
    pub superseded_by: Option<String>,
    /// File paths explicitly mentioned in the ADR text
    pub file_mentions: Vec<String>,
    pub service_mentions: Vec<String>,
    pub module_mentions: Vec<String>,
    /// Path to the markdown file, relative to the repository root
    pub source_uri: String,
    /// Event time: when this ADR's decision became architecturally effective.
    pub effective_from: Option<String>,
    /// Event time: when this ADR's decision stopped being architecturally effective.
    pub effective_to: Option<String>,
    pub valid_from: String,
    pub valid_to: Option<String>,
    pub ingested_at: String,
    pub source_time: Option<String>,
    pub confidence: f64,
}

/// Supersession is a fact stated by ADR documents themselves: either the newer
/// ADR says it supersedes the older one, or the older one says it is superseded
/// by the newer. Returns de-duplicated `(newer, older)` ADR-id pairs stated by
/// `adrs`, with references canonicalised to stored ADR ids.
pub fn supersession_pairs(adrs: &[AdrDocument]) -> Vec<(String, String)> {
    use crate::domain::adr_parser::canonical_adr_id;
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut push = |newer: String, older: String| {
        if newer != older && !pairs.contains(&(newer.clone(), older.clone())) {
            pairs.push((newer, older));
        }
    };
    for adr in adrs {
        for older in &adr.supersedes {
            if let Some(older) = canonical_adr_id(older) {
                push(adr.adr_id.clone(), older);
            }
        }
        if let Some(newer) = adr.superseded_by.as_deref().and_then(canonical_adr_id) {
            push(newer, adr.adr_id.clone());
        }
    }
    pairs.sort();
    pairs
}

// ---------------------------------------------------------------------------
// Entity Node
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntityNode {
    pub id: Uuid,
    pub repo_id: Uuid,
    pub canonical_name: String,
    pub entity_type: Option<String>,
    pub confidence: f64,
    pub valid_from: String,
    pub valid_to: Option<String>,
    pub ingested_at: String,
    pub evidence_refs: Vec<Uuid>,
}

// ---------------------------------------------------------------------------
// Decision
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Decision {
    pub id: Uuid,
    pub title: Option<String>,
    /// FK to adr_documents.id for ADR-sourced decisions.
    pub adr_id: Option<Uuid>,
    /// FK to episodes.id for episode-sourced decisions.
    pub episode_id: Option<Uuid>,
    pub text: String,
    pub source_uri: String,
    pub valid_from: String,
    pub valid_to: Option<String>,
    pub ingested_at: String,
    pub source_time: Option<String>,
    pub confidence: f64,
    pub evidence_refs: Vec<Uuid>,
}

// ---------------------------------------------------------------------------
// Constraint
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Constraint {
    pub id: Uuid,
    pub decision_id: Uuid,
    pub text: String,
    pub source_uri: String,
    pub valid_from: String,
    pub valid_to: Option<String>,
    pub ingested_at: String,
    pub source_time: Option<String>,
    pub confidence: f64,
    pub evidence_refs: Vec<Uuid>,
}

// ---------------------------------------------------------------------------
// Decision ↔ code file link
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LinkType {
    Mentions,
    AppliesTo,
    Modifies,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LinkSource {
    /// Extracted from ADR text file mentions
    AdrText,
    /// From git history (Phase 2)
    GitHistory,
    /// Heuristic inference — always low confidence
    Inferred,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionCodeLink {
    pub id: Uuid,
    pub decision_id: Uuid,
    /// File path relative to repository root
    pub file_path: String,
    pub link_type: LinkType,
    pub link_source: LinkSource,
    pub confidence: f64,
    pub valid_from: String,
    pub valid_to: Option<String>,
    pub ingested_at: String,
    pub evidence_refs: Vec<Uuid>,
}

// ---------------------------------------------------------------------------
// Common tool response
// ---------------------------------------------------------------------------

/// Shape returned by every tool that resolves architectural knowledge.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchResponse {
    pub answer: Option<String>,
    /// Passages of recorded observations (episode content) that match the query. They are
    /// what was said, with where and when; none is a decision or a constraint.
    /// Declared right after `answer` so a client that cuts a long response keeps them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passages: Vec<EpisodePassage>,
    pub entities: Vec<serde_json::Value>,
    pub decisions: Vec<DecisionSummary>,
    pub constraints: Vec<ConstraintSummary>,
    pub evidence: Vec<serde_json::Value>,
    pub warnings: Vec<String>,
    pub conflicts: Vec<serde_json::Value>,
    pub temporal_context: TemporalContext,
    /// Per-view freshness of the evidence backing the decisions above.
    /// `None` when `verify: skip` or the tool returned no decisions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freshness: Option<FreshnessManifest>,
    /// Present instead of a usable answer when `verify: strict` found a stale
    /// claim on the path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<RebuildObligation>,
    /// How the decisions were retrieved. Present only when `explain` was asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retrieval: Option<RetrievalTrace>,
}

/// A part of an episode's content that matches a query, quoted as recorded.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpisodePassage {
    pub episode_id: String,
    pub source: String,
    pub source_uri: Option<String>,
    pub occurred_at: String,
    /// When Weaver recorded it (belief time).
    pub ingested_at: String,
    /// The Markdown heading the passage sits under, if any.
    pub heading: Option<String>,
    /// 1-based inclusive line range within the episode content.
    pub start_line: usize,
    pub end_line: usize,
    /// The passage, verbatim (at most 1,200 characters).
    pub text: String,
    pub score: f64,
    /// Decisions recorded from this episode that were retracted, and corrections recorded for
    /// them: the passage may state something that no longer stands.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retractions: Vec<PassageRetraction>,
}

/// A decision of the passage's episode that was closed, with the correction note if one was recorded.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PassageRetraction {
    pub decision_id: String,
    pub title: String,
    pub closed_at: String,
    /// Episode holding the correction text recorded with the retraction, if any.
    pub correction_episode_id: Option<String>,
}

/// Provenance of one `query` retrieval run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalTrace {
    /// Keyword terms extracted from the query.
    pub terms: Vec<String>,
    /// Decisions the graph retriever expanded from.
    pub graph_seeds: Vec<String>,
    /// Candidates in fused order; the first `top_k` are the returned decisions.
    pub candidates: Vec<RetrievalCandidate>,
    /// Number of distinct candidates before `candidates` was bounded.
    pub candidates_total: usize,
}

/// One decision's standing in each retriever. Ranks are 1-based; `None` means
/// that retriever did not surface it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrievalCandidate {
    pub decision_id: String,
    pub adr_id: String,
    pub title: String,
    /// Reciprocal Rank Fusion score.
    pub score: f64,
    pub keyword_rank: Option<usize>,
    pub semantic_rank: Option<usize>,
    pub graph_rank: Option<usize>,
    /// Query terms found in the title or full text.
    pub matched_terms: Vec<String>,
}

impl ArchResponse {
    pub fn empty() -> Self {
        ArchResponse {
            answer: None,
            entities: vec![],
            decisions: vec![],
            constraints: vec![],
            evidence: vec![],
            warnings: vec![],
            conflicts: vec![],
            temporal_context: TemporalContext {
                valid_at: None,
                ingested_at: None,
            },
            freshness: None,
            refused: None,
            retrieval: None,
            passages: vec![],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionSummary {
    pub id: String,
    pub adr_id: String,
    pub episode_id: Option<String>,
    pub title: String,
    /// The ADR's stated status, or `superseded` when a document states it is.
    pub status: String,
    /// ADRs that supersede this decision's ADR.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub superseded_by: Vec<String>,
    pub text: String,
    pub valid_from: String,
    pub valid_to: Option<String>,
    pub confidence: f64,
}

impl DecisionSummary {
    /// Superseded, deprecated and rejected decisions are history, not guidance.
    pub fn is_current_guidance(&self) -> bool {
        !["superseded", "deprecated", "rejected"]
            .iter()
            .any(|s| self.status.eq_ignore_ascii_case(s))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConstraintSummary {
    pub id: String,
    pub decision_id: String,
    pub text: String,
    pub confidence: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemporalContext {
    pub valid_at: Option<String>,
    pub ingested_at: Option<String>,
}

// ---------------------------------------------------------------------------
// Claims, evidence anchors, verifications  (Phase 4)
// ---------------------------------------------------------------------------

/// What kind of record a claim was decomposed from.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClaimKind {
    Decision,
    Constraint,
    Observation,
    Link,
}

impl ClaimKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ClaimKind::Decision => "decision",
            ClaimKind::Constraint => "constraint",
            ClaimKind::Observation => "observation",
            ClaimKind::Link => "link",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "constraint" => ClaimKind::Constraint,
            "observation" => ClaimKind::Observation,
            "link" => ClaimKind::Link,
            _ => ClaimKind::Decision,
        }
    }
}

/// The grounds a claim rests on, independent of freshness. Ordered:
/// `Unknown < Partial < Proven`. Model output never enters at `Proven`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceGrade {
    Unknown,
    Partial,
    Proven,
}

impl EvidenceGrade {
    pub fn as_str(&self) -> &'static str {
        match self {
            EvidenceGrade::Unknown => "unknown",
            EvidenceGrade::Partial => "partial",
            EvidenceGrade::Proven => "proven",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "proven" => EvidenceGrade::Proven,
            "partial" => EvidenceGrade::Partial,
            _ => EvidenceGrade::Unknown,
        }
    }
}

/// Obligation polarity carried by constraint claims.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Polarity {
    Must,
    MustNot,
}

impl Polarity {
    pub fn as_str(&self) -> &'static str {
        match self {
            Polarity::Must => "must",
            Polarity::MustNot => "must_not",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "must" => Some(Polarity::Must),
            "must_not" => Some(Polarity::MustNot),
            _ => None,
        }
    }
}

/// The kind of artifact an anchor cites.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AnchorSource {
    Adr,
    Episode,
    SourceFile,
    Symbol,
}

impl AnchorSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            AnchorSource::Adr => "adr",
            AnchorSource::Episode => "episode",
            AnchorSource::SourceFile => "source_file",
            AnchorSource::Symbol => "symbol",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "adr" => AnchorSource::Adr,
            "episode" => AnchorSource::Episode,
            "symbol" => AnchorSource::Symbol,
            _ => AnchorSource::SourceFile,
        }
    }
}

/// Binary freshness of a single anchor against a resolved commit.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    Fresh,
    Stale,
}

impl Freshness {
    pub fn as_str(&self) -> &'static str {
        match self {
            Freshness::Fresh => "fresh",
            Freshness::Stale => "stale",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "fresh" => Freshness::Fresh,
            // An unreadable stored value must not vouch for anything.
            _ => Freshness::Stale,
        }
    }
}

/// How an anchored span changed between ingest and the verification commit.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EditClass {
    Unchanged,
    Shifted,
    Affected,
    Deleted,
}

impl EditClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            EditClass::Unchanged => "unchanged",
            EditClass::Shifted => "shifted",
            EditClass::Affected => "affected",
            EditClass::Deleted => "deleted",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "shifted" => EditClass::Shifted,
            "affected" => EditClass::Affected,
            "deleted" => EditClass::Deleted,
            "unchanged" => EditClass::Unchanged,
            _ => EditClass::Affected,
        }
    }
}

/// Derived three-state disposition of a claim over its anchors' verifications.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Unaffected,
    Affected,
    Unprovable,
}

impl Disposition {
    pub fn as_str(&self) -> &'static str {
        match self {
            Disposition::Unaffected => "unaffected",
            Disposition::Affected => "affected",
            Disposition::Unprovable => "unprovable",
        }
    }
}

/// Where inside a source artifact an anchor points.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Locator {
    Lines { start: u32, end: u32 },
    SymbolQn { qn: String },
    Section { name: String },
    Chars { start: usize, end: usize },
}

/// Canonical, alias-resolved identity of an anchored artifact span.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AnchorIdentity {
    pub source_kind: AnchorSource,
    pub source_uri: String,
    #[serde(default)]
    pub subpath: String,
}

/// An individually verifiable assertion hanging off a decision, constraint, or
/// observed lead.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claim {
    pub id: Uuid,
    pub repo_id: Uuid,
    pub kind: ClaimKind,
    pub subject_type: String,
    pub subject_id: Uuid,
    pub text: String,
    pub polarity: Option<Polarity>,
    pub evidence_grade: EvidenceGrade,
    pub read_set: Vec<AnchorIdentity>,
    pub valid_from: String,
    pub valid_to: Option<String>,
    pub ingested_at: String,
    pub source_time: Option<String>,
    pub confidence: f64,
}

/// A claim's immutable citation of an exact source span.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceAnchor {
    pub id: Uuid,
    pub repo_id: Uuid,
    pub claim_id: Uuid,
    pub identity: AnchorIdentity,
    pub locator: Locator,
    pub anchored_text: String,
    pub content_hash: String,
    pub context_hash: Option<String>,
    pub alias_of: Option<String>,
    pub ingested_at: String,
    pub source_time: Option<String>,
}

/// One append-only check of an anchor against a resolved commit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnchorVerification {
    pub id: Uuid,
    pub anchor_id: Uuid,
    pub checked_at: String,
    pub repo_ref: String,
    pub repo_commit: String,
    pub edit_class: EditClass,
    pub freshness: Freshness,
    pub observed_hash: Option<String>,
    pub relocated_locator: Option<Locator>,
    pub similarity: Option<f64>,
    pub detail: Option<String>,
}

/// Freshness of one index lane for a repository.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaneRecord {
    pub lane: String,
    pub last_ingested_commit: Option<String>,
    pub last_ingested_at: String,
    pub status: String,
    pub detail: Option<String>,
}

/// One index lane's status inside a freshness manifest, with derived lag and
/// the query capabilities it enables.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaneStatus {
    pub lane: String,
    pub last_ingested_commit: Option<String>,
    pub lag_commits: Option<u32>,
    pub status: String,
    pub capabilities: Vec<String>,
}

/// One offending anchor inside a stale claim.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StaleAnchorDetail {
    pub anchor_id: String,
    pub identity: AnchorIdentity,
    pub edit_class: String,
    pub freshness: String,
    pub relocated_locator: Option<Locator>,
    pub detail: Option<String>,
}

/// A claim whose disposition is not `unaffected`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StaleClaim {
    pub claim_id: String,
    pub subject_type: String,
    pub subject_id: String,
    pub decision_id: Option<String>,
    pub adr_id: Option<String>,
    pub text: String,
    pub evidence_grade: String,
    pub disposition: String,
    pub anchors: Vec<StaleAnchorDetail>,
}

/// A claim whose recorded read-set is not fully covered by anchors.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncompleteClaim {
    pub claim_id: String,
    pub text: String,
    pub uncovered: Vec<AnchorIdentity>,
}

/// Per-view freshness summary attached to a retrieval response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FreshnessManifest {
    pub evaluated_at: String,
    pub repo_ref: String,
    pub repo_commit: String,
    pub anchors_total: usize,
    pub by_disposition: std::collections::BTreeMap<String, usize>,
    pub stale_claims: Vec<StaleClaim>,
    pub incomplete_claims: Vec<IncompleteClaim>,
    pub lanes: Vec<LaneStatus>,
    pub warnings: Vec<String>,
}

/// Returned instead of an answer when `verify: strict` finds a stale claim on
/// the path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RebuildObligation {
    pub reason: String,
    pub drifted_anchors: Vec<String>,
    pub commands: Vec<String>,
}
