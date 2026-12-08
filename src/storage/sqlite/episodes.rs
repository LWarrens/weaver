//! Episodes and temporal edges.
//!
//! Split out of the original monolithic `sqlite.rs`; all methods extend
//! [`SqliteStore`].

#![allow(unused_imports)]

use sqlx::SqliteConnection;
use sqlx::{sqlite::SqlitePoolOptions, Row, SqlitePool};
use uuid::Uuid;

use crate::domain::entities::{
    AdrDocument, AdrStatus, Claim, Constraint, ConstraintSummary, Decision, DecisionCodeLink,
    DecisionSummary, EntityNode, EvidenceAnchor, LinkSource, LinkType, Repository,
};
use crate::error::Error;

use super::*;

impl SqliteStore {
    // -----------------------------------------------------------------------
    // Episodes (Phase 3)
    // -----------------------------------------------------------------------

    /// Start recording an episode: its row, then whatever is added through the
    /// writer, all in one transaction.
    pub async fn begin_episode(&self, e: NewEpisode<'_>) -> Result<EpisodeWriter<'_>, Error> {
        let mut tx = self.begin_write().await?;
        sqlx::query(
            r#"INSERT INTO episodes (id, repo_id, source, source_uri, content, occurred_at, ingested_at, confidence, evidence_refs)
               VALUES (?,?,?,?,?,?,?,1.0,'[]')"#,
        )
        .bind(e.id.to_string())
        .bind(e.repo_id.to_string())
        .bind(e.source)
        .bind(e.source_uri)
        .bind(e.content)
        .bind(e.occurred_at)
        .bind(e.ingested_at)
        .execute(&mut *tx)
        .await?;
        Ok(EpisodeWriter { tx })
    }

    /// Episodes of this repository recording exactly this observation, oldest first.
    pub async fn identical_episodes(
        &self,
        repo_id: Uuid,
        source: &str,
        source_uri: Option<&str>,
        occurred_at: Option<&str>,
        content: &str,
    ) -> Result<Vec<Uuid>, Error> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM episodes
             WHERE repo_id = ? AND source = ? AND source_uri IS ? AND (? IS NULL OR occurred_at = ?) AND content = ?
             ORDER BY ingested_at",
        )
        .bind(repo_id.to_string())
        .bind(source)
        .bind(source_uri)
        .bind(occurred_at)
        .bind(occurred_at)
        .bind(content)
        .fetch_all(&self.pool)
        .await?;
        Ok(ids.iter().filter_map(|i| Uuid::parse_str(i).ok()).collect())
    }

    /// The open decisions an episode owns, with what each carries.
    pub async fn statements_of_episode(&self, episode: Uuid) -> Result<Vec<Statement>, Error> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, text FROM decisions WHERE episode_id = ? AND valid_to IS NULL",
        )
        .bind(episode.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut statements = Vec::with_capacity(rows.len());
        for (id, text) in rows {
            let list = |sql: &'static str| sqlx::query_scalar::<_, String>(sql).bind(id.clone());
            statements.push(Statement {
                text,
                constraints: list(
                    "SELECT text FROM constraints WHERE decision_id = ? AND valid_to IS NULL",
                )
                .fetch_all(&self.pool)
                .await?,
                files: list(
                    "SELECT file_path FROM decision_code_links WHERE decision_id = ? AND valid_to IS NULL",
                )
                .fetch_all(&self.pool)
                .await?,
                entities: list(
                    "SELECT n.canonical_name FROM temporal_edges e JOIN entity_nodes n ON n.id = e.target_id
                     WHERE e.source_id = ? AND e.edge_type = 'mentions' AND e.valid_to IS NULL",
                )
                .fetch_all(&self.pool)
                .await?,
            });
        }
        Ok(statements)
    }

    /// Open episodes whose own decisions restate the decision `id`.
    pub async fn episodes_supporting(&self, id: Uuid) -> Result<Vec<String>, Error> {
        Ok(sqlx::query_scalar(
            "SELECT source_id FROM temporal_edges
             WHERE edge_type = 'supports' AND target_id = ? AND valid_to IS NULL
             ORDER BY ingested_at",
        )
        .bind(id.to_string())
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn insert_temporal_edge(&self, edge: &TemporalEdge) -> Result<(), Error> {
        insert_temporal_edge_on(&mut *self.pool.acquire().await?, edge).await
    }

    /// Open `conflicts_with` edges where either endpoint is one of the given
    /// decision ids.
    pub async fn open_conflict_edges_for_decisions(
        &self,
        decision_ids: &[String],
    ) -> Result<Vec<TemporalEdge>, Error> {
        if decision_ids.is_empty() {
            return Ok(vec![]);
        }
        let clause = decision_ids
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            r#"SELECT * FROM temporal_edges
               WHERE edge_type = 'conflicts_with' AND valid_to IS NULL
                 AND (source_id IN ({clause}) OR target_id IN ({clause}))"#
        );
        let mut q = sqlx::query(&sql);
        for id in decision_ids {
            q = q.bind(id);
        }
        for id in decision_ids {
            q = q.bind(id);
        }
        let rows = q.fetch_all(&self.pool).await?;
        rows.iter().map(row_to_temporal_edge).collect()
    }

    /// Count open temporal edges of a given type. Used by diagnostics and
    /// integration tests.
    pub async fn count_open_temporal_edges_of_type(&self, edge_type: &str) -> Result<i64, Error> {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM temporal_edges WHERE edge_type = ? AND valid_to IS NULL",
        )
        .bind(edge_type)
        .fetch_one(&self.pool)
        .await?;
        Ok(n)
    }

    #[cfg(test)]
    pub async fn temporal_edges_for_evidence(
        &self,
        episode_id: Uuid,
    ) -> Result<Vec<TemporalEdge>, Error> {
        let rows = sqlx::query(
            r#"SELECT id, edge_type, source_id, source_type, target_id, target_type,
                      valid_from, valid_to, ingested_at, confidence, evidence_refs
               FROM temporal_edges
               WHERE evidence_refs LIKE ?
               ORDER BY edge_type, source_id, target_id"#,
        )
        .bind(format!("%{}%", episode_id))
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(row_to_temporal_edge).collect()
    }

    /// Fetch all valid temporal edges from a given source entity.
    pub async fn fetch_impact_edges(
        &self,
        source_id: &str,
        edge_types: &[&str],
        valid_at: &str,
    ) -> Result<Vec<TemporalEdge>, Error> {
        if edge_types.is_empty() {
            return Ok(vec![]);
        }

        // Build a dynamic IN clause — safe because edge_types come from our
        // own code (validated enum values), not from user input.
        let placeholders = edge_types
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            r#"SELECT id, edge_type, source_id, source_type, target_id, target_type,
                      valid_from, valid_to, ingested_at, confidence, evidence_refs
               FROM graph_edges
               WHERE source_id = ?
                 AND edge_type IN ({})
                 AND valid_from <= ?
                 AND (valid_to IS NULL OR valid_to > ?)"#,
            placeholders
        );

        let mut q = sqlx::query(&sql).bind(source_id);
        for et in edge_types {
            q = q.bind(*et);
        }
        let rows = q
            .bind(valid_at)
            .bind(valid_at)
            .fetch_all(&self.pool)
            .await?;

        rows.iter().map(row_to_temporal_edge).collect()
    }

}

/// A decision an episode states, with what it carries.
pub struct Statement {
    pub text: String,
    pub constraints: Vec<String>,
    pub files: Vec<String>,
    pub entities: Vec<String>,
}

/// The fields of an `episodes` row.
pub struct NewEpisode<'a> {
    pub id: Uuid,
    pub repo_id: Uuid,
    pub source: &'a str,
    pub source_uri: Option<&'a str>,
    pub content: &'a str,
    pub occurred_at: &'a str,
    pub ingested_at: &'a str,
}

/// The one transaction an episode is recorded in. Nothing is visible, or kept,
/// until [`EpisodeWriter::commit`]. The store has a single connection: while a
/// writer is alive, calls on the store itself wait for it.
pub struct EpisodeWriter<'s> {
    tx: Transaction<'s, Sqlite>,
}

impl EpisodeWriter<'_> {
    pub async fn commit(self) -> Result<(), Error> {
        Ok(self.tx.commit().await?)
    }

    pub async fn insert_temporal_edge(&mut self, edge: &TemporalEdge) -> Result<(), Error> {
        insert_temporal_edge_on(&mut self.tx, edge).await
    }

    /// Insert unless an open edge with the same (edge_type, source, target) exists.
    pub async fn insert_temporal_edge_if_absent(&mut self, edge: &TemporalEdge) -> Result<(), Error> {
        let existing: Option<(String,)> = sqlx::query_as(
            r#"SELECT id FROM temporal_edges
               WHERE edge_type = ? AND source_id = ? AND target_id = ?
                 AND valid_to IS NULL
               LIMIT 1"#,
        )
        .bind(&edge.edge_type)
        .bind(&edge.source_id)
        .bind(&edge.target_id)
        .fetch_optional(&mut *self.tx)
        .await?;
        match existing {
            Some(_) => Ok(()),
            None => self.insert_temporal_edge(edge).await,
        }
    }

    pub async fn insert_decision(
        &mut self,
        d: &Decision,
        embedding: Option<&[u8]>,
    ) -> Result<(), Error> {
        super::decisions::insert_decision_on(&mut self.tx, d).await?;
        if let Some(embedding) = embedding {
            sqlx::query("UPDATE decisions SET embedding = ? WHERE id = ?")
                .bind(embedding)
                .bind(d.id.to_string())
                .execute(&mut *self.tx)
                .await?;
        }
        Ok(())
    }

    pub async fn insert_constraint(&mut self, c: &Constraint) -> Result<(), Error> {
        super::decisions::insert_constraint_on(&mut self.tx, c).await
    }

    pub async fn insert_decision_code_link(&mut self, l: &DecisionCodeLink) -> Result<(), Error> {
        super::decisions::insert_decision_code_link_on(&mut self.tx, l).await
    }

    pub async fn insert_claim(&mut self, c: &Claim) -> Result<(), Error> {
        super::claims::insert_claim_on(&mut self.tx, c).await
    }

    pub async fn insert_evidence_anchor(&mut self, a: &EvidenceAnchor) -> Result<(), Error> {
        super::claims::insert_evidence_anchor_on(&mut self.tx, a).await
    }

    pub async fn claims_of_decision(&mut self, id: Uuid) -> Result<Vec<Claim>, Error> {
        super::claims::claims_for_subject_on(&mut self.tx, "decision", id).await
    }

    /// Open constraint texts and linked file paths of a decision.
    pub async fn held_by_decision(
        &mut self,
        id: Uuid,
    ) -> Result<(Vec<String>, Vec<String>), Error> {
        let constraints = sqlx::query_scalar(
            "SELECT text FROM constraints WHERE decision_id = ? AND valid_to IS NULL",
        )
        .bind(id.to_string())
        .fetch_all(&mut *self.tx)
        .await?;
        let files = sqlx::query_scalar(
            "SELECT DISTINCT file_path FROM decision_code_links
             WHERE decision_id = ? AND valid_to IS NULL",
        )
        .bind(id.to_string())
        .fetch_all(&mut *self.tx)
        .await?;
        Ok((constraints, files))
    }

    pub async fn upsert_entity_node(
        &mut self,
        repo_id: Uuid,
        name: &str,
        entity_type: Option<&str>,
        confidence: f64,
        ingested_at: &str,
    ) -> Result<EntityNode, Error> {
        super::entities::upsert_entity_node_on(
            &mut self.tx,
            repo_id,
            name,
            entity_type,
            confidence,
            ingested_at,
        )
        .await
    }
}

pub(super) async fn insert_temporal_edge_on(
    conn: &mut SqliteConnection,
    edge: &TemporalEdge,
) -> Result<(), Error> {
    let evidence_refs = serde_json::to_string(
        &edge
            .evidence_refs
            .iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>(),
    )
    .unwrap();

    sqlx::query(
        r#"INSERT INTO temporal_edges
           (id, edge_type, source_id, source_type, target_id, target_type,
            valid_from, valid_to, ingested_at, confidence, evidence_refs)
           VALUES (?,?,?,?,?,?,?,?,?,?,?)"#,
    )
    .bind(edge.id.to_string())
    .bind(&edge.edge_type)
    .bind(&edge.source_id)
    .bind(&edge.source_type)
    .bind(&edge.target_id)
    .bind(&edge.target_type)
    .bind(&edge.valid_from)
    .bind(&edge.valid_to)
    .bind(&edge.ingested_at)
    .bind(edge.confidence)
    .bind(&evidence_refs)
    .execute(&mut *conn)
    .await?;

    Ok(())
}
