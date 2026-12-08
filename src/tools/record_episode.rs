use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::Utc;
use schemars::JsonSchema;
use serde::Deserialize;
use uuid::Uuid;

use crate::domain::entities::Repository;
use crate::domain::entities::{
    AnchorIdentity, AnchorSource, ArchResponse, Constraint, ConstraintSummary, Decision,
    DecisionCodeLink, DecisionSummary, EvidenceGrade, LinkSource, LinkType, Locator, TemporalContext,
};
use crate::domain::{anchors, claims};
use crate::embeddings::{cosine_similarity, pack_f32, provider_from_env, unpack_f32};
use crate::error::Error;
use crate::storage::sqlite::{EpisodeWriter, NewEpisode, TemporalEdge};
use crate::storage::SqliteStore;

/// Cosine similarity at or above which an incoming decision restates a current one (recorded as
/// a `supports` link); at 1.0 only normalized-exact text matches.
const DEDUP_THRESHOLD: f32 = 0.9;

// ---------------------------------------------------------------------------
// Input types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecordObservationParams {
    /// Absolute path to the repository root.
    pub repo_path: String,
    /// What was learned, observed, decided or measured, in plain words, as you would write it for
    /// the next engineer. It is stored as written and found by its words; nothing is extracted from it.
    pub content: String,
    /// Who or what it came from (e.g. "review:pr/123", "measurement", "maintainer"). Default "agent".
    #[serde(default)]
    pub source: String,
    /// When it happened (ISO-8601). Default: now.
    #[serde(default)]
    pub occurred_at: String,
    /// Where the observation came from, if that is a place (a URL, a file you read). Provenance
    /// only: it does not make the observation a copy of anything.
    #[serde(default)]
    pub source_uri: Option<String>,
    /// Optional, for statements that should be linked to code and verified: each is a decision
    /// with `affected_files` and `constraints`. Not needed to record or to find an observation.
    #[serde(default)]
    pub decisions: Option<Vec<EpisodeDecision>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EpisodeDecision {
    /// Optional short title for the decision.
    #[serde(default)]
    pub title: Option<String>,
    /// The decision text (what was decided).
    pub text: String,
    /// Optional constraints derived from the decision.
    #[serde(default)]
    pub constraints: Vec<String>,
    /// Optional affected files mentioned by the agent that relate to the decision.
    #[serde(default)]
    pub affected_files: Vec<String>,
    /// Optional canonical entity names (services, modules, components) involved in this decision.
    #[serde(default)]
    pub entities: Vec<String>,
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub async fn run(
    store: &Arc<SqliteStore>,
    params: RecordObservationParams,
) -> Result<ArchResponse, Error> {
    let (repo_path, repo) = register(store, &params.repo_path).await?;
    let _writer = store.lock_repository(repo.id).await?;
    record_locked(store, &repo_path, &repo, params).await
}

async fn register(
    store: &SqliteStore,
    repo_path: &str,
) -> Result<(std::path::PathBuf, Repository), Error> {
    // Resolve repository record — canonicalize so all tools agree on the stored path.
    let canonical = dunce::canonicalize(repo_path)
        .map_err(|_| Error::InvalidInput {
            field: "repo_path",
            reason: format!("path does not exist: {}", repo_path),
        })?;
    let repo_path_str = canonical.to_str().ok_or_else(|| Error::InvalidInput {
        field: "repo_path",
        reason: "path contains non-UTF-8 characters".to_string(),
    })?;
    let repo = store.upsert_repository(repo_path_str, None).await?;
    Ok((canonical, repo))
}

/// [`run`] for a caller that already holds the repository's writer lock.
pub(crate) async fn record_locked(
    store: &Arc<SqliteStore>,
    repo_path: &std::path::Path,
    repo: &Repository,
    params: RecordObservationParams,
) -> Result<ArchResponse, Error> {
    let now = Utc::now().to_rfc3339();
    let embedding_provider = provider_from_env();

    if let Some(earlier) = already_recorded(store, repo.id, &params).await? {
        return unchanged(store, repo.id, earlier).await;
    }

    let episode_id = Uuid::new_v4();
    let mut warnings: Vec<String> = Vec::new();
    let occurred_at = if params.occurred_at.trim().is_empty() { now.clone() } else { params.occurred_at.clone() };
    let source = if params.source.trim().is_empty() { "agent".to_string() } else { params.source.clone() };

    // The embedding provider and the working tree are consulted first; the episode is then
    // written in one transaction. It cannot be re-derived, so a failure or a
    // cancelled request must leave nothing half recorded.
    let mut incoming = Vec::new();
    let mut spans: HashMap<String, Option<(String, String)>> = HashMap::new();
    for d in params.decisions.into_iter().flatten() {
        let embedding = match embedding_provider {
            Some(ref provider) => provider
                .embed_chunked(&d.text, 512)
                .await
                .ok()
                .filter(|v| !v.is_empty()),
            None => None,
        };
        for entity in &d.entities {
            if !spans.contains_key(entity) {
                let span = unique_symbol_span(store, repo.id, repo_path, entity).await?;
                spans.insert(entity.clone(), span);
            }
        }
        incoming.push((d, embedding));
    }

    let mut decisions_out: Vec<DecisionSummary> = Vec::new();
    let mut constraints_out: Vec<ConstraintSummary> = Vec::new();
    let mut decisions_merged = 0usize;

    let known = if incoming.is_empty() {
        Vec::new()
    } else {
        store.fetch_decisions_with_embeddings(repo.id, None).await?
    };
    let mut episode = store
        .begin_episode(NewEpisode {
            id: episode_id,
            repo_id: repo.id,
            source: &source,
            source_uri: params.source_uri.as_deref(),
            content: &params.content,
            occurred_at: &occurred_at,
            ingested_at: &now,
        })
        .await?;

    {
        let dedup_threshold = DEDUP_THRESHOLD;

        // Current decisions an incoming one may restate: normalized text always,
        // embeddings when stored.
        let mut others: Vec<KnownDecision> = known
            .into_iter()
            // Superseded and rejected decisions are history.
            .filter(|(summary, _)| summary.is_current_guidance())
            .map(|(summary, blob)| KnownDecision {
                normalized: normalize_decision_text(&summary.text),
                embedding: blob.map(|b| unpack_f32(&b)).filter(|v| !v.is_empty()),
                summary,
            })
            .collect();
        // Of equal matches the first wins: a document's decision before an
        // episode's, then the earliest.
        others.sort_by(|a, b| {
            (a.summary.episode_id.is_some(), &a.summary.valid_from)
                .cmp(&(b.summary.episode_id.is_some(), &b.summary.valid_from))
        });
        // What this episode itself has written so far.
        let mut own: Vec<KnownDecision> = Vec::new();

        for (d, text_embedding) in incoming {
            let title = d
                .title
                .clone()
                .unwrap_or_else(|| "Episode decision".to_string());
            let source_uri = format!("episode:{}", episode_id);
            let normalized = normalize_decision_text(&d.text);

            // An episode owns every decision it states, so that retracting it,
            // or another source changing, affects exactly what it said. Only
            // its own repetitions are folded together.
            let repeated = find_duplicate_decision(
                &own,
                &normalized,
                text_embedding.as_deref(),
                dedup_threshold,
            )
            .map(|(idx, _)| own[idx].summary.clone());
            let (decision_id, merged_summary) = match repeated {
                Some(existing) => {
                    decisions_merged += 1;
                    let id = Uuid::parse_str(&existing.id).map_err(|e| {
                        Error::Other(anyhow::anyhow!("invalid decision id in store: {e}"))
                    })?;
                    (id, Some(existing))
                }
                None => {
                    let decision = Decision {
                        id: Uuid::new_v4(),
                        title: Some(title.clone()),
                        adr_id: None,
                        episode_id: Some(episode_id),
                        text: d.text.clone(),
                        source_uri: source_uri.clone(),
                        valid_from: now.clone(),
                        valid_to: None,
                        ingested_at: now.clone(),
                        source_time: Some(occurred_at.clone()),
                        confidence: 1.0,
                        evidence_refs: vec![],
                    };
                    let blob = text_embedding.as_deref().map(pack_f32);
                    episode.insert_decision(&decision, blob.as_deref()).await?;

                    // A restatement of a current decision is linked to it:
                    // corroboration, not a merge.
                    if let Some((idx, similarity)) = find_duplicate_decision(
                        &others,
                        &normalized,
                        text_embedding.as_deref(),
                        dedup_threshold,
                    ) {
                        let target = &others[idx].summary;
                        let supports_edge = TemporalEdge {
                            id: Uuid::new_v4(),
                            edge_type: "supports".to_string(),
                            source_id: episode_id.to_string(),
                            source_type: "episode".to_string(),
                            target_id: target.id.clone(),
                            target_type: "decision".to_string(),
                            valid_from: now.clone(),
                            valid_to: None,
                            ingested_at: now.clone(),
                            confidence: similarity as f64,
                            evidence_refs: vec![episode_id],
                        };
                        episode.insert_temporal_edge_if_absent(&supports_edge).await?;
                        warnings.push(format!(
                            "episode decision '{}' restates {} ({}, similarity {:.2}); recorded as this episode's own decision supporting it",
                            title, target.adr_id, target.id, similarity
                        ));
                    }
                    (decision.id, None)
                }
            };

            // Claim + episode-content anchor for this decision (grade `partial`:
            // agent/LLM supplied, no source offsets). A repetition reuses it.
            let decision_claim_id = episode_decision_claim_id(
                &mut episode,
                repo.id,
                decision_id,
                &d.text,
                episode_id,
                &params.content,
                &now,
                &occurred_at,
            )
            .await?;

            let summary = match &merged_summary {
                Some(existing) => existing.clone(),
                None => DecisionSummary {
                    id: decision_id.to_string(),
                    adr_id: source_uri.clone(),
                    episode_id: Some(episode_id.to_string()),
                    title: title.clone(),
                    status: "episode".to_string(),
                    superseded_by: Vec::new(),
                    text: d.text.clone(),
                    valid_from: now.clone(),
                    valid_to: None,
                    confidence: 1.0,
                },
            };

            // A repetition adds only what the decision does not carry yet.
            let (existing_constraint_texts, already_linked) = if merged_summary.is_some() {
                held_by(&mut episode, decision_id).await?
            } else {
                Default::default()
            };

            // Constraints
            for ctext in d.constraints {
                if existing_constraint_texts.contains(&normalize_decision_text(&ctext)) {
                    continue;
                }
                let constraint = Constraint {
                    id: Uuid::new_v4(),
                    decision_id,
                    text: ctext.clone(),
                    source_uri: source_uri.clone(),
                    valid_from: now.clone(),
                    valid_to: None,
                    ingested_at: now.clone(),
                    source_time: Some(occurred_at.clone()),
                    confidence: 1.0,
                    evidence_refs: vec![],
                };

                let constraint_id = constraint.id;
                episode.insert_constraint(&constraint).await?;

                // Claim + episode-content anchor for the constraint.
                let c_identity = AnchorIdentity {
                    source_kind: AnchorSource::Episode,
                    source_uri: format!("episode:{episode_id}"),
                    subpath: String::new(),
                };
                let c_claim = claims::constraint_claim(
                    repo.id,
                    constraint_id,
                    &ctext,
                    EvidenceGrade::Partial,
                    vec![c_identity.clone()],
                    &now,
                    Some(occurred_at.clone()),
                    1.0,
                );
                episode.insert_claim(&c_claim).await?;
                episode
                    .insert_evidence_anchor(&anchors::build_anchor(
                        repo.id,
                        c_claim.id,
                        c_identity,
                        Locator::Chars {
                            start: 0,
                            end: params.content.chars().count(),
                        },
                        params.content.clone(),
                        None,
                        None,
                        &now,
                        Some(occurred_at.clone()),
                    ))
                    .await?;

                constraints_out.push(ConstraintSummary {
                    id: constraint.id.to_string(),
                    decision_id: decision_id.to_string(),
                    text: constraint.text.clone(),
                    confidence: constraint.confidence,
                });
            }

            // Decision <-> file links
            for fp in &d.affected_files {
                if already_linked.contains(fp) {
                    continue;
                }
                let link = DecisionCodeLink {
                    id: Uuid::new_v4(),
                    decision_id,
                    file_path: fp.clone(),
                    link_type: LinkType::Mentions,
                    link_source: LinkSource::Inferred,
                    confidence: 0.7,
                    valid_from: now.clone(),
                    valid_to: None,
                    ingested_at: now.clone(),
                    evidence_refs: vec![],
                };
                episode.insert_decision_code_link(&link).await?;
            }

            // Resolve and link entities mentioned in this decision
            for entity_name in &d.entities {
                let entity = episode
                    .upsert_entity_node(repo.id, entity_name, None, 0.7, &now)
                    .await?;
                let edge = TemporalEdge {
                    id: Uuid::new_v4(),
                    edge_type: "mentions".to_string(),
                    source_id: decision_id.to_string(),
                    source_type: "decision".to_string(),
                    target_id: entity.id.to_string(),
                    target_type: "entity".to_string(),
                    valid_from: now.clone(),
                    valid_to: None,
                    ingested_at: now.clone(),
                    confidence: 0.9,
                    evidence_refs: vec![episode_id],
                };
                episode.insert_temporal_edge_if_absent(&edge).await?;

                // Where the entity resolves to a live symbol, anchor the
                // decision claim to that symbol's span so freshness tracks the
                // code, not just the immutable episode text
                // (docs/DESIGN-claims-and-freshness.md).
                if let Some((path, span_text)) = spans.get(entity_name).cloned().flatten() {
                    let sym_identity = AnchorIdentity {
                        source_kind: AnchorSource::Symbol,
                        source_uri: path,
                        subpath: entity_name.clone(),
                    };
                    episode
                        .insert_evidence_anchor(&anchors::build_anchor(
                            repo.id,
                            decision_claim_id,
                            sym_identity,
                            Locator::SymbolQn {
                                qn: entity_name.clone(),
                            },
                            span_text,
                            None,
                            None,
                            &now,
                            Some(occurred_at.clone()),
                        ))
                        .await?;
                }
            }

            if merged_summary.is_none() {
                own.push(KnownDecision {
                    normalized,
                    embedding: text_embedding.clone(),
                    summary: summary.clone(),
                });
            }
            decisions_out.push(summary);
        }
    }

    episode.commit().await?;

    let mut resp = ArchResponse::empty();
    resp.answer = Some(if decisions_merged > 0 {
        format!(
            "Stored episode {} ({} repeated decision(s) folded together)",
            episode_id, decisions_merged
        )
    } else {
        format!("Stored episode {}", episode_id)
    });
    resp.decisions = decisions_out;
    resp.constraints = constraints_out;
    resp.warnings = warnings;
    resp.temporal_context = TemporalContext {
        valid_at: None,
        ingested_at: Some(now),
    };

    Ok(resp)
}

/// Claim id for an episode-sourced decision: the existing claim if the decision
/// already has one (a merge target), otherwise a fresh `partial`-grade claim
/// anchored to the whole episode content.
#[allow(clippy::too_many_arguments)]
async fn episode_decision_claim_id(
    episode: &mut EpisodeWriter<'_>,
    repo_id: Uuid,
    decision_id: Uuid,
    decision_text: &str,
    episode_id: Uuid,
    content: &str,
    now: &str,
    occurred_at: &str,
) -> Result<Uuid, Error> {
    if let Some(existing) = episode.claims_of_decision(decision_id).await?.into_iter().next() {
        return Ok(existing.id);
    }
    let identity = AnchorIdentity {
        source_kind: AnchorSource::Episode,
        source_uri: format!("episode:{episode_id}"),
        subpath: String::new(),
    };
    let claim = claims::decision_claim(
        repo_id,
        decision_id,
        decision_text,
        EvidenceGrade::Partial,
        vec![identity.clone()],
        now,
        Some(occurred_at.to_string()),
        1.0,
    );
    episode.insert_claim(&claim).await?;
    episode
        .insert_evidence_anchor(&anchors::build_anchor(
            repo_id,
            claim.id,
            identity,
            Locator::Chars {
                start: 0,
                end: content.chars().count(),
            },
            content.to_string(),
            None,
            None,
            now,
            Some(occurred_at.to_string()),
        ))
        .await?;
    Ok(claim.id)
}

/// The normalized constraint texts and linked files a decision already carries.
async fn held_by(
    episode: &mut EpisodeWriter<'_>,
    decision: Uuid,
) -> Result<(HashSet<String>, HashSet<String>), Error> {
    let (constraints, files) = episode.held_by_decision(decision).await?;
    Ok((
        constraints.iter().map(|c| normalize_decision_text(c)).collect(),
        files.into_iter().collect(),
    ))
}

/// The earlier episode that already records this observation: same source,
/// content and (when given) time, still holding every statement now supplied.
async fn already_recorded(
    store: &SqliteStore,
    repo_id: Uuid,
    params: &RecordObservationParams,
) -> Result<Option<Uuid>, Error> {
    let identical = store
        .identical_episodes(
            repo_id,
            if params.source.trim().is_empty() { "agent" } else { &params.source },
            params.source_uri.as_deref(),
            // A time the caller did not give cannot distinguish two records of the same words.
            (!params.occurred_at.trim().is_empty()).then_some(params.occurred_at.as_str()),
            &params.content,
        )
        .await?;
    let incoming = params.decisions.as_deref().unwrap_or_default();
    if incoming.is_empty() {
        return Ok(identical.first().copied());
    }
    for episode in identical {
        let held = store.statements_of_episode(episode).await?;
        let covers = |d: &EpisodeDecision| {
            held.iter().any(|h| {
                normalize_decision_text(&h.text) == normalize_decision_text(&d.text)
                    && d.constraints.iter().all(|c| {
                        h.constraints
                            .iter()
                            .any(|x| normalize_decision_text(x) == normalize_decision_text(c))
                    })
                    && d.affected_files.iter().all(|f| h.files.contains(f))
                    && d.entities.iter().all(|e| h.entities.contains(e))
            })
        };
        if incoming.iter().all(covers) {
            return Ok(Some(episode));
        }
    }
    Ok(None)
}

/// The answer for an observation already recorded: that episode's decisions.
async fn unchanged(store: &SqliteStore, repo_id: Uuid, episode: Uuid) -> Result<ArchResponse, Error> {
    let mut response = ArchResponse::empty();
    response.answer = Some(format!("Episode {episode} already records this; nothing written"));
    let id = episode.to_string();
    response.decisions = store
        .fetch_decisions_with_embeddings(repo_id, None)
        .await?
        .into_iter()
        .map(|(summary, _)| summary)
        .filter(|d| d.episode_id.as_deref() == Some(id.as_str()))
        .collect();
    Ok(response)
}

/// The file and source text of the one live symbol called `name`, if there is
/// exactly one. Anchoring a claim to it lets freshness track the code, not just
/// the immutable episode text (docs/DESIGN-claims-and-freshness.md).
async fn unique_symbol_span(
    store: &SqliteStore,
    repo_id: Uuid,
    repo_path: &std::path::Path,
    name: &str,
) -> Result<Option<(String, String)>, Error> {
    let named = store.symbols_named(repo_id, name, None).await?;
    let [only] = named.as_slice() else {
        return Ok(None);
    };
    let Some((start, end)) = only.line_span() else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(repo_path.join(&only.file))
        .map(|src| {
            src.lines()
                .skip(start.saturating_sub(1) as usize)
                .take((end.saturating_sub(start) + 1) as usize)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    Ok((!text.trim().is_empty()).then(|| (only.file.clone(), text)))
}

// ---------------------------------------------------------------------------
// Decision dedup (entity resolution)
// ---------------------------------------------------------------------------

pub(crate) struct KnownDecision {
    pub(crate) summary: DecisionSummary,
    pub(crate) normalized: String,
    pub(crate) embedding: Option<Vec<f32>>,
}

/// Lowercase and collapse whitespace so trivially reformatted text matches.
pub(crate) fn normalize_decision_text(s: &str) -> String {
    s.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Best duplicate among known decisions: a normalized-exact text match wins
/// outright (similarity 1.0); otherwise the highest cosine similarity at or
/// above `threshold` when both sides have embeddings.
pub(crate) fn find_duplicate_decision(
    known: &[KnownDecision],
    normalized: &str,
    embedding: Option<&[f32]>,
    threshold: f32,
) -> Option<(usize, f32)> {
    if let Some(idx) = known.iter().position(|k| k.normalized == normalized) {
        return Some((idx, 1.0));
    }
    let embedding = embedding?;
    let mut best: Option<(usize, f32)> = None;
    for (idx, k) in known.iter().enumerate() {
        let Some(e) = &k.embedding else { continue };
        let sim = cosine_similarity(embedding, e);
        if sim >= threshold && best.is_none_or(|(_, b)| sim > b) {
            best = Some((idx, sim));
        }
    }
    best
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_store() -> Arc<SqliteStore> {
        let store = SqliteStore::connect("sqlite::memory:")
            .await
            .expect("in-memory store");
        store.run_migrations().await.expect("migrations");
        Arc::new(store)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_restating_episode_owns_its_decision_and_supports_the_earlier() {
        let _guard = crate::env_guard();
        std::env::remove_var("WEAVER_EMBEDDING_PROVIDER");
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_path = dir.path().to_str().unwrap().to_string();

        let first = run(
            &store,
            RecordObservationParams {
                repo_path: repo_path.clone(),
                source: "meeting:day-1".to_string(),
                source_uri: None,
                occurred_at: "2026-06-01T09:00:00Z".to_string(),
                content: "First discussion.".to_string(),
                decisions: Some(vec![EpisodeDecision {
                    title: Some("Use event sourcing".to_string()),
                    text: "We will use event sourcing for audit history.".to_string(),
                    constraints: vec!["All writes must emit an event.".to_string()],
                    affected_files: vec!["src/events.rs".to_string()],
                    entities: vec![],
                }]),
            },
        )
        .await
        .expect("first episode");
        let original_id = first.decisions[0].id.clone();

        // The same decision, trivially reformatted, from another source.
        let second = run(
            &store,
            RecordObservationParams {
                repo_path: repo_path.clone(),
                source: "github:pr/9".to_string(),
                source_uri: None,
                occurred_at: "2026-06-02T09:00:00Z".to_string(),
                content: "Follow-up discussion.".to_string(),
                decisions: Some(vec![EpisodeDecision {
                    title: Some("Event sourcing (again)".to_string()),
                    text: "  We will use   Event Sourcing for audit history. ".to_string(),
                    constraints: vec![
                        "All writes must emit an event.".to_string(),
                        "Events must be immutable.".to_string(),
                    ],
                    affected_files: vec![
                        "src/events.rs".to_string(),
                        "src/replay.rs".to_string(),
                    ],
                    entities: vec![],
                }]),
            },
        )
        .await
        .expect("second episode");

        assert_eq!(second.decisions.len(), 1);
        let restated_id = second.decisions[0].id.clone();
        assert_ne!(restated_id, original_id);
        assert!(
            second.warnings.iter().any(|w| w.contains(&original_id)),
            "warnings: {:?}",
            second.warnings
        );

        // Each decision carries what its own episode stated.
        for (id, expected) in [(&original_id, 1), (&restated_id, 2)] {
            let constraints = store
                .find_constraints_for_decisions(std::slice::from_ref(id), None)
                .await
                .expect("constraints");
            assert_eq!(constraints.len(), expected, "constraints: {:?}", constraints);
            let files = store.file_paths_linked_to_decision(id).await.expect("files");
            assert_eq!(files.len(), expected, "files: {:?}", files);
        }
        assert_eq!(
            store.count_open_temporal_edges_of_type("supports").await.unwrap(),
            1
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn intra_episode_duplicate_decisions_merge() {
        let _guard = crate::env_guard();
        std::env::remove_var("WEAVER_EMBEDDING_PROVIDER");
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_path = dir.path().to_str().unwrap().to_string();

        let result = run(
            &store,
            RecordObservationParams {
                repo_path: repo_path.clone(),
                source: "meeting:dup".to_string(),
                source_uri: None,
                occurred_at: "2026-06-01T09:00:00Z".to_string(),
                content: "Repeated decision in one episode.".to_string(),
                decisions: Some(vec![
                    EpisodeDecision {
                        title: None,
                        text: "Cache reads through Redis.".to_string(),
                        constraints: vec![],
                        affected_files: vec![],
                        entities: vec![],
                    },
                    EpisodeDecision {
                        title: None,
                        text: "cache reads through redis.".to_string(),
                        constraints: vec![],
                        affected_files: vec![],
                        entities: vec![],
                    },
                ]),
            },
        )
        .await
        .expect("episode");

        assert_eq!(result.decisions.len(), 2, "both reported");
        assert_eq!(result.decisions[0].id, result.decisions[1].id, "same decision");

        let repo = store.upsert_repository(&repo_path, None).await.expect("repo");
        let all = store.list_all_decisions(repo.id, None).await.expect("all");
        assert_eq!(all.len(), 1, "only one row stored");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn record_decision_episode_does_not_create_adr_document() {
        let _guard = crate::env_guard();
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_path = dir.path().to_str().unwrap().to_string();

        let result = run(
            &store,
            RecordObservationParams {
                repo_path: repo_path.clone(),
                source: "github:pr/4".to_string(),
                source_uri: Some("https://example.invalid/pr/4".to_string()),
                occurred_at: "2026-05-05T09:00:00Z".to_string(),
                content: "We decided episode decisions must not create ADR rows.".to_string(),
                decisions: Some(vec![EpisodeDecision {
                    title: Some("Store episode decisions directly".to_string()),
                    text: "Episode decisions link directly to their source episode.".to_string(),
                    constraints: vec![
                        "Do not create synthetic ADR documents for episodes.".to_string()
                    ],
                    affected_files: vec!["src/storage/sqlite.rs".to_string()],
                    entities: vec![],
                }]),
            },
        )
        .await
        .expect("record episode");

        let repo = store
            .upsert_repository(&repo_path, None)
            .await
            .expect("repo");
        let adrs = store.list_current_adrs(repo.id).await.expect("adrs");
        assert!(
            adrs.is_empty(),
            "episode recording must not create ADR documents"
        );

        assert_eq!(result.decisions.len(), 1);
        let decision = &result.decisions[0];
        assert_eq!(decision.title, "Store episode decisions directly");
        assert_eq!(decision.status, "episode");
        assert!(
            decision.episode_id.is_some(),
            "decision summary should expose the linked episode"
        );
        assert_eq!(
            decision.adr_id,
            format!("episode:{}", decision.episode_id.as_ref().unwrap())
        );

        let linked = store
            .find_decisions_for_file(repo.id, "src/storage/sqlite.rs", None, None)
            .await
            .expect("linked decisions");
        assert_eq!(linked.len(), 1);
        assert_eq!(linked[0].episode_id, decision.episode_id);

        // The constraint the episode stated belongs to the decision it stated.
        assert_eq!(result.constraints.len(), 1);
        assert_eq!(result.constraints[0].decision_id, decision.id);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn plain_text_records_with_nothing_configured_and_nothing_extracted() {
        let _guard = crate::env_guard();
        std::env::remove_var("WEAVER_EMBEDDING_PROVIDER");
        let store = test_store().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let repo_path = dir.path().to_str().unwrap().to_string();
        let params = || RecordObservationParams {
            repo_path: repo_path.clone(),
            content: "Auth must not call payments directly; found while tracing refunds.".to_string(),
            source: String::new(),
            occurred_at: String::new(),
            source_uri: None,
            decisions: None,
        };

        let first = run(&store, params()).await.expect("record");
        assert!(first.warnings.is_empty(), "nothing to configure, nothing skipped: {:?}", first.warnings);
        assert!(first.decisions.is_empty() && first.constraints.is_empty(), "nothing is extracted");
        let id = first.answer.as_deref().unwrap().trim_start_matches("Stored episode ").to_string();

        // Source and time default; the same words again are not a second record.
        let stored: (String, String) = sqlx::query_as("SELECT source, occurred_at FROM episodes WHERE id = ?")
            .bind(&id)
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(stored.0, "agent");
        assert!(chrono::DateTime::parse_from_rfc3339(&stored.1).is_ok(), "{}", stored.1);
        let second = run(&store, params()).await.expect("record again");
        assert!(second.answer.unwrap().contains(&id), "recognised as already recorded");
    }

    #[test]
    fn a_near_duplicate_matches_only_at_or_above_the_threshold() {
        let known = [KnownDecision {
            normalized: "use sqlite".into(),
            embedding: Some(vec![1.0, 0.0]),
            summary: DecisionSummary {
                id: Uuid::new_v4().to_string(),
                adr_id: "ADR-0001".into(),
                episode_id: None,
                title: "t".into(),
                status: "accepted".into(),
                superseded_by: Vec::new(),
                text: "Use SQLite".into(),
                valid_from: "2026-01-01T00:00:00Z".into(),
                valid_to: None,
                confidence: 1.0,
            },
        }];
        let near = [0.8_f32, 0.6]; // cosine 0.8
        let find = |threshold| find_duplicate_decision(&known, "store in sqlite", Some(&near), threshold);
        assert!(find(0.79).is_some());
        assert!(find(0.81).is_none());
        assert!(find_duplicate_decision(&known, "use sqlite", None, 1.0).is_some());
    }
}
