//! Keyword, semantic, and graph retrieval over decisions.
//!
//! Split out of the original monolithic `sqlite.rs`; all methods extend
//! [`SqliteStore`].

#![allow(unused_imports)]

use sqlx::{sqlite::SqlitePoolOptions, Row, SqlitePool};
use uuid::Uuid;

use crate::domain::entities::{
    AdrDocument, AdrStatus, Constraint, ConstraintSummary, Decision, DecisionCodeLink,
    DecisionSummary, EntityNode, LinkSource, LinkType, Repository,
};
use crate::error::Error;

use super::*;
use crate::domain::relevance;

impl SqliteStore {
    // -----------------------------------------------------------------------
    // Full-text search across decisions
    // -----------------------------------------------------------------------

    /// Decisions whose title, text or constraints are relevant to the words of
    /// `query`, most relevant first (`domain::relevance`).
    pub async fn search_decisions(
        &self,
        repo_id: Uuid,
        query: &str,
        valid_at: Option<&str>,
    ) -> Result<Vec<DecisionSummary>, Error> {
        let scored = self
            .score_decisions(repo_id, query, valid_at, 0.0, None)
            .await?;
        Ok(scored.into_iter().map(|(d, _)| d).collect())
    }

    /// [`Self::search_decisions`] with each decision's relevance score. `exclude`
    /// removes a decision before ranking: when its own text is the query it would
    /// otherwise set the bar for every other result.
    pub async fn score_decisions(
        &self,
        repo_id: Uuid,
        query: &str,
        valid_at: Option<&str>,
        min_confidence: f64,
        exclude: Option<&str>,
    ) -> Result<Vec<(DecisionSummary, f64)>, Error> {
        let at = valid_at.unwrap_or("9999-12-31T23:59:59Z");
        if relevance::query_terms(query).is_empty() {
            return Ok(vec![]);
        }
        let rows = sqlx::query(
            r#"SELECT d.id, d.text, d.valid_from, d.valid_to, d.confidence,
                      COALESCE(a.adr_id, 'episode:' || e.id) AS adr_id,
                      d.episode_id,
                      COALESCE(d.title, a.title, e.source) AS title,
                      COALESCE(a.status, 'episode') AS status,
                      COALESCE((SELECT group_concat(c.text, ' ') FROM constraints c
                                WHERE c.decision_id = d.id AND c.valid_from <= ?2
                                  AND (c.valid_to IS NULL OR c.valid_to > ?2)), '') AS obligations
               FROM decisions d
               LEFT JOIN adr_documents a ON a.id = d.adr_id
               LEFT JOIN episodes e ON e.id = d.episode_id
               WHERE (a.repo_id = ?1 OR e.repo_id = ?1)
                 AND d.valid_from <= ?2
                 AND (d.valid_to IS NULL OR d.valid_to > ?2)
                 AND d.confidence >= ?3
                 AND d.id IS NOT ?4
               ORDER BY title, d.id"#,
        )
        .bind(repo_id.to_string())
        .bind(at)
        .bind(min_confidence)
        .bind(exclude)
        .fetch_all(&self.pool)
        .await?;

        let candidates: Vec<DecisionSummary> = rows.iter().map(decision_summary).collect();
        let documents: Vec<relevance::Document<'_>> = candidates
            .iter()
            .zip(&rows)
            .map(|(d, row)| relevance::Document {
                title: &d.title,
                body: format!("{} {}", d.text, row.get::<String, _>("obligations")),
            })
            .collect();
        let mut scored: Vec<(DecisionSummary, f64)> = relevance::rank(query, &documents)
            .into_iter()
            .map(|(index, score)| (candidates[index].clone(), score))
            .collect();
        self.mark_superseded(repo_id, valid_at, None, scored.iter_mut().map(|s| &mut s.0))
            .await?;

        Ok(scored)
    }

    /// Passages of this repository's current episodes (observations recorded as text, with or
    /// without decisions) that are relevant to `query`, best first, at most `limit`. The text is
    /// quoted as recorded; nothing here is a decision. A passage whose episode owns retracted
    /// decisions carries them, so a retraction is not lost behind the retrieved text.
    pub async fn search_episode_passages(
        &self,
        repo_id: Uuid,
        query: &str,
        valid_at: Option<&str>,
        limit: usize,
    ) -> Result<Vec<crate::domain::entities::EpisodePassage>, Error> {
        use crate::domain::entities::{EpisodePassage, PassageRetraction};
        use crate::domain::passages;
        if relevance::query_terms(query).is_empty() || limit == 0 {
            return Ok(vec![]);
        }
        let at = valid_at.unwrap_or("9999-12-31T23:59:59Z");
        let rows = sqlx::query(
            r#"SELECT id, source, source_uri, content, occurred_at, ingested_at
               FROM episodes
               WHERE repo_id = ?1 AND ingested_at <= ?2 AND (valid_to IS NULL OR valid_to > ?2)
               ORDER BY ingested_at, id"#,
        )
        .bind(repo_id.to_string())
        .bind(at)
        .fetch_all(&self.pool)
        .await?;

        // (episode row index, passage)
        let mut all: Vec<(usize, passages::Passage)> = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            let content: String = row.get("content");
            all.extend(passages::split(&content).into_iter().map(|p| (i, p)));
        }
        let documents: Vec<relevance::Document<'_>> = all
            .iter()
            .map(|(_, p)| relevance::Document {
                title: p.heading.as_deref().unwrap_or(""),
                body: p.text.clone(),
            })
            .collect();
        let ranked = relevance::rank(query, &documents);

        let mut out = Vec::new();
        for (index, score) in ranked.into_iter().take(limit) {
            let (row_index, passage) = &all[index];
            let row = &rows[*row_index];
            let episode_id: String = row.get("id");
            let closed = sqlx::query(
                r#"SELECT d.id, COALESCE(d.title, '') AS title, d.valid_to,
                          (SELECT r.id FROM episodes r
                            WHERE r.repo_id = ?1 AND r.source = 'retraction:decision:' || d.id
                            ORDER BY r.ingested_at LIMIT 1) AS correction
                   FROM decisions d
                   WHERE d.episode_id = ?2 AND d.valid_to IS NOT NULL AND d.valid_to <= ?3
                   ORDER BY d.valid_to, d.id"#,
            )
            .bind(repo_id.to_string())
            .bind(&episode_id)
            .bind(at)
            .fetch_all(&self.pool)
            .await?;
            out.push(EpisodePassage {
                episode_id,
                source: row.get("source"),
                source_uri: row.get("source_uri"),
                occurred_at: row.get("occurred_at"),
                ingested_at: row.get("ingested_at"),
                heading: passage.heading.clone(),
                start_line: passage.start_line,
                end_line: passage.end_line,
                text: passage.text.clone(),
                score,
                retractions: closed
                    .iter()
                    .map(|c| PassageRetraction {
                        decision_id: c.get("id"),
                        title: c.get("title"),
                        closed_at: c.get("valid_to"),
                        correction_episode_id: c.get("correction"),
                    })
                    .collect(),
            });
        }
        Ok(out)
    }

    pub async fn graph_neighbor_decisions(
        &self,
        repo_id: Uuid,
        seed_decision_ids: &[String],
        depth: usize,
        valid_at: Option<&str>,
        min_confidence: f64,
    ) -> Result<Vec<DecisionSummary>, Error> {
        if seed_decision_ids.is_empty() || depth == 0 {
            return Ok(vec![]);
        }

        let at = valid_at.unwrap_or("9999-12-31T23:59:59Z");
        let mut visited = seed_decision_ids
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        let mut frontier = visited.iter().cloned().collect::<Vec<_>>();
        let mut discovered = Vec::new();

        for _ in 0..depth {
            if frontier.is_empty() {
                break;
            }

            let frontier_clause = frontier.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let edge_type_clause = QUERY_EDGE_TYPES
                .iter()
                .map(|_| "?")
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                r#"SELECT source_id, target_id
                   FROM graph_edges
                   WHERE edge_type IN ({})
                     AND source_type = 'decision'
                     AND target_type = 'decision'
                     AND valid_from <= ?
                     AND (valid_to IS NULL OR valid_to > ?)
                     AND (source_id IN ({}) OR target_id IN ({}))"#,
                edge_type_clause, frontier_clause, frontier_clause
            );

            let mut q = sqlx::query(&sql);
            for edge_type in QUERY_EDGE_TYPES {
                q = q.bind(edge_type);
            }
            q = q.bind(at).bind(at);
            for id in &frontier {
                q = q.bind(id);
            }
            for id in &frontier {
                q = q.bind(id);
            }

            let rows = q.fetch_all(&self.pool).await?;
            let mut next_frontier = Vec::new();
            for row in rows {
                let source_id: String = row.get("source_id");
                let target_id: String = row.get("target_id");
                for id in [source_id, target_id] {
                    if visited.insert(id.clone()) {
                        next_frontier.push(id.clone());
                        discovered.push(id);
                    }
                }
            }

            // Commit-bridged hop: decisions evidenced by the same commit as a
            // frontier decision count as one-hop neighbours.
            let bridge_sql = format!(
                r#"SELECT e2.target_id AS neighbour_id
                   FROM graph_edges e1
                   JOIN graph_edges e2
                     ON e1.source_id = e2.source_id
                   WHERE e1.edge_type = 'refers_to' AND e2.edge_type = 'refers_to'
                     AND e1.source_type = 'commit' AND e2.source_type = 'commit'
                     AND e1.valid_from <= ? AND (e1.valid_to IS NULL OR e1.valid_to > ?)
                     AND e2.valid_from <= ? AND (e2.valid_to IS NULL OR e2.valid_to > ?)
                     AND e1.target_id IN ({})
                     AND e2.target_id NOT IN ({})"#,
                frontier_clause, frontier_clause
            );
            let mut bq = sqlx::query(&bridge_sql).bind(at).bind(at).bind(at).bind(at);
            for id in &frontier {
                bq = bq.bind(id);
            }
            for id in &frontier {
                bq = bq.bind(id);
            }
            for row in bq.fetch_all(&self.pool).await? {
                let id: String = row.get("neighbour_id");
                if visited.insert(id.clone()) {
                    next_frontier.push(id.clone());
                    discovered.push(id);
                }
            }

            frontier = next_frontier;
        }

        self.find_decisions_by_ids(repo_id, &discovered, valid_at, None, min_confidence)
            .await
    }

    /// Semantic (cosine-similarity) search over decision embeddings.
    /// Pass a pre-computed query embedding; returns `None` when no embedding was available.
    pub async fn semantic_decisions_if_available(
        &self,
        repo_id: Uuid,
        query_embedding: Option<&[f32]>,
        valid_at: Option<&str>,
        min_confidence: f64,
    ) -> Result<Option<Vec<DecisionSummary>>, Error> {
        use crate::embeddings::{cosine_similarity, unpack_f32};

        let query_vec = match query_embedding {
            Some(v) if !v.is_empty() => v,
            _ => return Ok(None),
        };

        const COSINE_THRESHOLD: f32 = 0.30;

        let pairs = self
            .fetch_decisions_with_embeddings(repo_id, valid_at)
            .await?;

        let mut scored: Vec<(f32, DecisionSummary)> = pairs
            .into_iter()
            .filter_map(|(summary, blob)| {
                if summary.confidence < min_confidence {
                    return None;
                }
                let blob = blob?;
                let vec = unpack_f32(&blob);
                if vec.is_empty() {
                    return None;
                }
                let sim = cosine_similarity(query_vec, &vec);
                if sim >= COSINE_THRESHOLD {
                    Some((sim, summary))
                } else {
                    None
                }
            })
            .collect();

        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        Ok(Some(scored.into_iter().map(|(_, d)| d).collect()))
    }

    pub(crate) async fn find_decisions_by_ids(
        &self,
        repo_id: Uuid,
        decision_ids: &[String],
        known_at: Option<&str>,
        effective_at: Option<&str>,
        min_confidence: f64,
    ) -> Result<Vec<DecisionSummary>, Error> {
        if decision_ids.is_empty() {
            return Ok(vec![]);
        }

        let at = known_at.unwrap_or("9999-12-31T23:59:59Z");
        let placeholders = decision_ids
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            r#"SELECT d.id, d.text, d.valid_from, d.valid_to, d.confidence,
                      COALESCE(a.adr_id, 'episode:' || e.id) AS adr_id,
                      d.episode_id,
                      COALESCE(d.title, a.title, e.source) AS title,
                      COALESCE(a.status, 'episode') AS status
               FROM decisions d
               LEFT JOIN adr_documents a ON a.id = d.adr_id
               LEFT JOIN episodes e ON e.id = d.episode_id
               WHERE d.id IN ({})
                 AND (a.repo_id = ? OR e.repo_id = ?)
                 AND d.valid_from <= ?
                 AND (d.valid_to IS NULL OR d.valid_to > ?)
                 AND d.confidence >= ?
                 AND (? IS NULL
                      OR julianday(COALESCE(a.effective_from, e.occurred_at, d.valid_from)) <= julianday(?))"#,
            placeholders
        );

        let mut q = sqlx::query(&sql);
        for id in decision_ids {
            q = q.bind(id);
        }
        let repo_id_str = repo_id.to_string();
        let rows = q
            .bind(&repo_id_str)
            .bind(&repo_id_str)
            .bind(at)
            .bind(at)
            .bind(min_confidence)
            .bind(effective_at)
            .bind(effective_at)
            .fetch_all(&self.pool)
            .await?;

        let mut decisions = rows
            .iter()
            .map(decision_summary)
            .collect::<Vec<_>>();

        let positions = decision_ids
            .iter()
            .enumerate()
            .map(|(index, id)| (id.as_str(), index))
            .collect::<std::collections::HashMap<_, _>>();
        decisions.sort_by_key(|d| positions.get(d.id.as_str()).copied().unwrap_or(usize::MAX));
        self.mark_superseded(repo_id, known_at, effective_at, &mut decisions)
            .await?;
        Ok(decisions)
    }

}
