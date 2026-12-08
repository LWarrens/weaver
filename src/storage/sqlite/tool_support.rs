//! Per-tool query helpers: retraction, propose_links, find_stale_decisions, trace_symbol_history, freshness, and focused_file_brief.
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

use super::decisions::{close_constraint_on, close_decision_on};
use super::*;

/// The audit note a retraction records alongside what it closes.
pub struct RetractionNote<'a> {
    pub id: Uuid,
    pub repo_id: Uuid,
    pub content: &'a str,
}

impl SqliteStore {
    // -----------------------------------------------------------------------
    // Retraction
    // -----------------------------------------------------------------------

    /// Retract a decision, constraint or episode as of `valid_to`, and record its correction note
    /// if there is one, in one transaction: a retraction whose note cannot be written changes
    /// nothing, so the caller can repeat it. Returns `(decisions_closed, constraints_closed,
    /// other_rows_closed)`; an episode's other rows are the episode itself, a stored lead, and the
    /// facts and corroborations it produced.
    pub async fn retract(
        &self,
        entity_type: &str,
        id: Uuid,
        valid_to: &str,
        note: Option<&RetractionNote<'_>>,
    ) -> Result<(i64, i64, u64), Error> {
        let mut tx = self.begin_write().await?;
        let (mut d, mut c, mut other) = (0, 0, 0u64);
        match entity_type {
            "decision" => {
                (d, c) = close_decision_on(&mut tx, &id.to_string(), valid_to).await?;
            }
            "constraint" => c = close_constraint_on(&mut tx, &id.to_string(), valid_to).await?,
            "episode" => {
                let ids: Vec<String> = sqlx::query_scalar(
                    "SELECT id FROM decisions WHERE episode_id = ? AND valid_to IS NULL",
                )
                .bind(id.to_string())
                .fetch_all(&mut *tx)
                .await?;
                other += sqlx::query(
                    "UPDATE claims SET valid_to = ?1
                     WHERE valid_to IS NULL AND subject_type = 'adr_lead' AND subject_id = ?2",
                )
                .bind(valid_to)
                .bind(id.to_string())
                .execute(&mut *tx)
                .await?
                .rows_affected();
                other += sqlx::query(
                    "UPDATE temporal_edges SET valid_to = ?1
                     WHERE valid_to IS NULL AND (
                         (edge_type = 'supports' AND source_id = ?2)
                         OR (source_type = 'fact_subject' AND instr(evidence_refs, ?2) > 0))",
                )
                .bind(valid_to)
                .bind(id.to_string())
                .execute(&mut *tx)
                .await?
                .rows_affected();
                // The observation itself ends too: its content is no longer offered as current.
                other += sqlx::query(
                    "UPDATE episodes SET valid_to = ?1 WHERE id = ?2 AND valid_to IS NULL",
                )
                .bind(valid_to)
                .bind(id.to_string())
                .execute(&mut *tx)
                .await?
                .rows_affected();
                for decision in ids {
                    let (dd, cc) = close_decision_on(&mut tx, &decision, valid_to).await?;
                    d += dd;
                    c += cc;
                }
            }
            other => {
                return Err(Error::InvalidInput {
                    field: "entity_type",
                    reason: format!("unknown entity type '{other}'"),
                })
            }
        }
        if let Some(n) = note {
            sqlx::query(
                r#"INSERT INTO episodes
                   (id, repo_id, source, source_uri, content, occurred_at, ingested_at, confidence, evidence_refs)
                   VALUES (?, ?, ?, NULL, ?, ?, ?, 1.0, '[]')"#,
            )
            .bind(n.id.to_string())
            .bind(n.repo_id.to_string())
            .bind(format!("retraction:{entity_type}:{id}"))
            .bind(n.content)
            .bind(valid_to)
            .bind(valid_to)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok((d, c, other))
    }

    /// Whether the decision, constraint or episode `id` belongs to the repository.
    pub async fn entity_in_repo(
        &self,
        repo_id: Uuid,
        entity_type: &str,
        id: Uuid,
    ) -> Result<bool, Error> {
        const OF_DECISION: &str = "SELECT COALESCE(a.repo_id, e.repo_id) FROM decisions d
             LEFT JOIN adr_documents a ON a.id = d.adr_id
             LEFT JOIN episodes e ON e.id = d.episode_id";
        let owner = match entity_type {
            "decision" => format!("{OF_DECISION} WHERE d.id = ?"),
            "constraint" => format!(
                "{OF_DECISION} JOIN constraints c ON c.decision_id = d.id WHERE c.id = ?"
            ),
            "episode" => "SELECT repo_id FROM episodes WHERE id = ?".to_string(),
            other => {
                return Err(Error::InvalidInput {
                    field: "entity_type",
                    reason: format!("unknown entity type '{other}'"),
                })
            }
        };
        let owner: Option<Option<String>> = sqlx::query_scalar(&owner)
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        Ok(owner.flatten() == Some(repo_id.to_string()))
    }

    /// A retractable thing in words: a decision's title (or its first words) so a note about its
    /// retraction can be found by what the decision was about.
    pub async fn decision_label(&self, id: &str) -> Result<Option<String>, Error> {
        let row: Option<(Option<String>, String)> =
            sqlx::query_as("SELECT title, text FROM decisions WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(title, text)| {
            let label = title.filter(|t| !t.trim().is_empty()).unwrap_or(text);
            label.chars().take(200).collect()
        }))
    }

    // -----------------------------------------------------------------------
    // propose_links helpers
    // -----------------------------------------------------------------------

    /// Return the primary decision linked to an adr_document row, along with its raw embedding blob.
    pub async fn find_decision_for_adr(
        &self,
        repo_id: Uuid,
        adr_doc_id: Uuid,
    ) -> Result<Option<(String, Option<Vec<u8>>)>, Error> {
        let _ = repo_id; // repo is implicit via adr_documents.repo_id
        let row = sqlx::query(
            r#"SELECT id, embedding FROM decisions
               WHERE adr_id = ? AND valid_to IS NULL
               ORDER BY confidence DESC
               LIMIT 1"#,
        )
        .bind(adr_doc_id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| {
            let id: String = r.get("id");
            let emb: Option<Vec<u8>> = r.get("embedding");
            (id, emb)
        }))
    }

    /// Return a single decision (with its embedding blob) by UUID.
    pub async fn find_decision_with_embedding(
        &self,
        repo_id: Uuid,
        decision_id: Uuid,
    ) -> Result<Option<(crate::domain::entities::DecisionSummary, Option<Vec<u8>>)>, Error> {
        let repo_id_str = repo_id.to_string();
        let row = sqlx::query(
            r#"SELECT d.id, d.text, d.valid_from, d.valid_to, d.confidence, d.embedding,
                      COALESCE(a.adr_id, 'episode:' || e.id) AS adr_id,
                      d.episode_id,
                      COALESCE(d.title, a.title, e.source) AS title,
                      COALESCE(a.status, 'episode') AS status
               FROM decisions d
               LEFT JOIN adr_documents a ON a.id = d.adr_id
               LEFT JOIN episodes e ON e.id = d.episode_id
               WHERE d.id = ?
                 AND (a.repo_id = ? OR e.repo_id = ?)
                 AND d.valid_to IS NULL
               LIMIT 1"#,
        )
        .bind(decision_id.to_string())
        .bind(&repo_id_str)
        .bind(&repo_id_str)
        .fetch_optional(&self.pool)
        .await?;

        let mut found = row.map(|r| (decision_summary(&r), r.get::<Option<Vec<u8>>, _>("embedding")));
        self.mark_superseded(repo_id, None, None, found.iter_mut().map(|d| &mut d.0))
            .await?;
        Ok(found)
    }

    /// File paths of a decision's open code links.
    pub async fn file_mentions_for_decision(&self, decision_id: &str) -> Result<Vec<String>, Error> {
        let rows = sqlx::query(
            r#"SELECT DISTINCT file_path FROM decision_code_links
               WHERE decision_id = ? AND valid_to IS NULL"#,
        )
        .bind(decision_id)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.iter().map(|r| r.get::<String, _>("file_path")).collect())
    }

    /// Fetch all commit rows with their text (for keyword matching).
    pub async fn fetch_commits_with_text(
        &self,
        repo_id: Uuid,
    ) -> Result<Vec<(String, String, String)>, Error> {
        // Returns (id, sha, message)
        let rows = sqlx::query(
            "SELECT id, sha, COALESCE(message, '') AS message FROM commits WHERE repo_id = ?",
        )
        .bind(repo_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .iter()
            .map(|r| (r.get("id"), r.get("sha"), r.get("message")))
            .collect())
    }

    /// Fetch all commit rows that have embeddings.
    pub async fn fetch_commits_with_embeddings_all(
        &self,
        repo_id: Uuid,
    ) -> Result<Vec<(String, String, String, Option<Vec<u8>>)>, Error> {
        // Returns (id, sha, message, embedding)
        let rows = sqlx::query(
            r#"SELECT id, sha, COALESCE(message, '') AS message, embedding
               FROM commits
               WHERE repo_id = ? AND embedding IS NOT NULL"#,
        )
        .bind(repo_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .iter()
            .map(|r| (r.get("id"), r.get("sha"), r.get("message"), r.get("embedding")))
            .collect())
    }

    /// Fetch symbols that live in any of the given repo-relative file paths.
    /// Returns (symbol_id, name, kind, file_path).
    pub async fn fetch_symbols_for_propose(
        &self,
        repo_id: Uuid,
        file_paths: &[String],
    ) -> Result<Vec<(String, String, String, String)>, Error> {
        if file_paths.is_empty() {
            return Ok(vec![]);
        }
        // SQLite doesn't support binding arrays directly; use IN clause with individual binds.
        let placeholders = file_paths.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let sql = format!(
            r#"SELECT s.id, s.name, s.kind, f.path AS file_path
               FROM symbols s
               JOIN files f ON f.id = s.file_id
               WHERE f.repo_id = ?
                 AND f.path IN ({})
                 AND s.valid_to IS NULL
               ORDER BY s.name"#,
            placeholders
        );
        let mut q = sqlx::query(&sql).bind(repo_id.to_string());
        for p in file_paths {
            q = q.bind(p);
        }
        let rows = q.fetch_all(&self.pool).await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("id"), r.get("name"), r.get("kind"), r.get("file_path")))
            .collect())
    }

    /// Fetch routes that live in any of the given repo-relative file paths.
    /// Returns (route_id, method, path, file_path).
    pub async fn fetch_routes_for_propose(
        &self,
        repo_id: Uuid,
        file_paths: &[String],
    ) -> Result<Vec<(String, Option<String>, String, String)>, Error> {
        if file_paths.is_empty() {
            return Ok(vec![]);
        }
        let placeholders = file_paths.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let sql = format!(
            r#"SELECT id, method, path, file_path
               FROM routes
               WHERE repo_id = ?
                 AND file_path IN ({})
                 AND valid_to IS NULL
               ORDER BY path"#,
            placeholders
        );
        let mut q = sqlx::query(&sql).bind(repo_id.to_string());
        for p in file_paths {
            q = q.bind(p);
        }
        let rows = q.fetch_all(&self.pool).await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("id"), r.get("method"), r.get("path"), r.get("file_path")))
            .collect())
    }

    // -----------------------------------------------------------------------
    // find_stale_decisions helpers
    // -----------------------------------------------------------------------

    /// Decisions linked to file paths that are no longer present in the live `files` index.
    /// Returns (decision_id, adr_id, title, valid_from, file_path).
    pub async fn stale_decisions_deleted_files(
        &self,
        repo_id: Uuid,
    ) -> Result<Vec<(String, String, String, String, String)>, Error> {
        let rows = sqlx::query(
            r#"SELECT DISTINCT d.id, COALESCE(a.adr_id, 'episode:' || e.id) AS adr_id,
                      COALESCE(d.title, a.title, e.source) AS title,
                      d.valid_from, dcl.file_path
               FROM decision_code_links dcl
               JOIN decisions d ON d.id = dcl.decision_id
               LEFT JOIN adr_documents a ON a.id = d.adr_id
               LEFT JOIN episodes e ON e.id = d.episode_id
               WHERE (a.repo_id = ? OR e.repo_id = ?)
                 AND d.valid_to IS NULL
                 AND dcl.valid_to IS NULL
                 AND NOT EXISTS (
                     SELECT 1 FROM files f
                     WHERE f.repo_id = ? AND f.path = dcl.file_path AND f.valid_to IS NULL
                 )
                 AND EXISTS (
                     SELECT 1 FROM files f
                     WHERE f.repo_id = ? AND f.path = dcl.file_path
                 )"#,
        )
        .bind(repo_id.to_string())
        .bind(repo_id.to_string())
        .bind(repo_id.to_string())
        .bind(repo_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get("id"),
                    r.get("adr_id"),
                    r.get("title"),
                    r.get("valid_from"),
                    r.get("file_path"),
                )
            })
            .collect())
    }

    /// Decisions linked to files that have been ingested but have no live symbols.
    /// Returns (decision_id, adr_id, title, valid_from, file_path).
    pub async fn stale_decisions_missing_symbols(
        &self,
        repo_id: Uuid,
    ) -> Result<Vec<(String, String, String, String, String)>, Error> {
        let rows = sqlx::query(
            r#"SELECT DISTINCT d.id, COALESCE(a.adr_id, 'episode:' || e.id) AS adr_id,
                      COALESCE(d.title, a.title, e.source) AS title,
                      d.valid_from, dcl.file_path
               FROM decision_code_links dcl
               JOIN decisions d ON d.id = dcl.decision_id
               JOIN files f ON f.repo_id = ? AND f.path = dcl.file_path AND f.valid_to IS NULL
               LEFT JOIN adr_documents a ON a.id = d.adr_id
               LEFT JOIN episodes e ON e.id = d.episode_id
               WHERE (a.repo_id = ? OR e.repo_id = ?)
                 AND d.valid_to IS NULL
                 AND dcl.valid_to IS NULL
                 AND NOT EXISTS (SELECT 1 FROM symbols s WHERE s.file_id = f.id)
                 AND EXISTS (
                     SELECT 1 FROM symbols s JOIN files pf ON pf.id = s.file_id
                     WHERE pf.repo_id = f.repo_id AND pf.path = f.path AND pf.id != f.id
                 )"#,
        )
        .bind(repo_id.to_string())
        .bind(repo_id.to_string())
        .bind(repo_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get("id"),
                    r.get("adr_id"),
                    r.get("title"),
                    r.get("valid_from"),
                    r.get("file_path"),
                )
            })
            .collect())
    }

    /// Active decisions with no linked commits after `since`.
    /// Returns (decision_id, adr_id, title, valid_from).
    pub async fn stale_decisions_no_recent_activity(
        &self,
        repo_id: Uuid,
        since: &str,
    ) -> Result<Vec<(String, String, String, String)>, Error> {
        let rows = sqlx::query(
            r#"SELECT d.id, COALESCE(a.adr_id, 'episode:' || e.id) AS adr_id,
                      COALESCE(d.title, a.title, e.source) AS title,
                      d.valid_from
               FROM decisions d
               LEFT JOIN adr_documents a ON a.id = d.adr_id
               LEFT JOIN episodes e ON e.id = d.episode_id
               WHERE (a.repo_id = ? OR e.repo_id = ?)
                 AND d.valid_to IS NULL
                 AND EXISTS (
                     SELECT 1 FROM decision_git_links dgl WHERE dgl.decision_id = d.id AND dgl.ref_type = 'commit'
                 )
                 AND NOT EXISTS (
                     SELECT 1
                     FROM decision_git_links dgl
                     JOIN commits c ON c.id = dgl.ref_id
                     WHERE dgl.decision_id = d.id AND dgl.ref_type = 'commit' AND c.source_time >= ?
                 )"#,
        )
        .bind(repo_id.to_string())
        .bind(repo_id.to_string())
        .bind(since)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .iter()
            .map(|r| (r.get("id"), r.get("adr_id"), r.get("title"), r.get("valid_from")))
            .collect())
    }

    /// Active accepted decisions whose ADR is older than `since` and not superseded.
    /// Returns (decision_id, adr_id, title, valid_from).
    pub async fn stale_decisions_aged(
        &self,
        repo_id: Uuid,
        since: &str,
    ) -> Result<Vec<(String, String, String, String)>, Error> {
        let rows = sqlx::query(
            r#"SELECT d.id, a.adr_id,
                      COALESCE(d.title, a.title) AS title,
                      d.valid_from
               FROM decisions d
               JOIN adr_documents a ON a.id = d.adr_id
               WHERE a.repo_id = ?
                 AND d.valid_to IS NULL
                 AND a.valid_to IS NULL
                 AND a.status = 'accepted'
                 AND d.valid_from < ?"#,
        )
        .bind(repo_id.to_string())
        .bind(since)
        .fetch_all(&self.pool)
        .await?;

        let superseded = self.supersessions(repo_id, None, None).await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("id"), r.get("adr_id"), r.get("title"), r.get("valid_from")))
            .filter(|(_, adr_id, _, _): &(String, String, String, String)| {
                !superseded.contains_key(adr_id)
            })
            .collect())
    }

    // -----------------------------------------------------------------------
    // trace_symbol_history helpers
    // -----------------------------------------------------------------------

    /// Commits that added or removed a symbol named `symbol_name`, with commit
    /// time within `[from, to]`, oldest first.
    pub async fn symbol_changes(
        &self,
        repo_id: Uuid,
        symbol_name: &str,
        from: &str,
        to: &str,
    ) -> Result<Vec<crate::storage::sqlite::SymbolChange>, Error> {
        let rows = sqlx::query(
            r#"SELECT c.id AS commit_id, c.sha, c.message, c.source_time,
                      sc.file_path, sc.kind, sc.change
               FROM commit_symbol_changes sc JOIN commits c ON c.id = sc.commit_id
               WHERE c.repo_id = ? AND sc.name = ?
                 AND c.source_time >= ? AND c.source_time <= ?
               ORDER BY c.source_time, sc.change"#,
        )
        .bind(repo_id.to_string())
        .bind(symbol_name)
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| crate::storage::sqlite::SymbolChange {
                commit_id: r.get("commit_id"),
                sha: r.get("sha"),
                message: r.get("message"),
                source_time: r.get("source_time"),
                file_path: r.get("file_path"),
                kind: r.get("kind"),
                change: r.get("change"),
            })
            .collect())
    }

    /// Return decisions linked (via decision_code_links) to any of the given file paths.
    /// Returns (decision_id, adr_id, title, valid_from, valid_to, confidence).
    pub async fn trace_decisions_for_files(
        &self,
        repo_id: Uuid,
        file_paths: &[String],
        from: &str,
        to: &str,
    ) -> Result<Vec<(String, String, String, String, Option<String>, f64)>, Error> {
        if file_paths.is_empty() {
            return Ok(vec![]);
        }
        let placeholders = file_paths.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let sql = format!(
            r#"SELECT DISTINCT d.id, COALESCE(a.adr_id, 'episode:' || e.id) AS adr_id,
                      COALESCE(d.title, a.title, e.source) AS title,
                      d.valid_from, d.valid_to, d.confidence
               FROM decision_code_links dcl
               JOIN decisions d ON d.id = dcl.decision_id
               LEFT JOIN adr_documents a ON a.id = d.adr_id
               LEFT JOIN episodes e ON e.id = d.episode_id
               WHERE (a.repo_id = ? OR e.repo_id = ?)
                 AND dcl.file_path IN ({})
                 AND d.valid_from <= ?
                 AND (d.valid_to IS NULL OR d.valid_to > ?)
               ORDER BY d.valid_from"#,
            placeholders
        );
        let mut q = sqlx::query(&sql)
            .bind(repo_id.to_string())
            .bind(repo_id.to_string());
        for p in file_paths {
            q = q.bind(p);
        }
        q = q.bind(to).bind(from);
        let rows = q.fetch_all(&self.pool).await?;

        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get("id"),
                    r.get("adr_id"),
                    r.get("title"),
                    r.get("valid_from"),
                    r.get("valid_to"),
                    r.get("confidence"),
                )
            })
            .collect())
    }

    /// Return constraints belonging to any of the given decision IDs within the time window.
    /// Returns (constraint_id, text, valid_from, valid_to, confidence).
    pub async fn trace_constraints_for_decisions(
        &self,
        decision_ids: &[String],
        from: &str,
        to: &str,
    ) -> Result<Vec<(String, String, String, Option<String>, f64)>, Error> {
        if decision_ids.is_empty() {
            return Ok(vec![]);
        }
        let placeholders = decision_ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let sql = format!(
            r#"SELECT id, text, valid_from, valid_to, confidence
               FROM constraints
               WHERE decision_id IN ({})
                 AND valid_from <= ?
                 AND (valid_to IS NULL OR valid_to > ?)
               ORDER BY valid_from"#,
            placeholders
        );
        let mut q = sqlx::query(&sql);
        for id in decision_ids {
            q = q.bind(id);
        }
        q = q.bind(to).bind(from);
        let rows = q.fetch_all(&self.pool).await?;

        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get("id"),
                    r.get("text"),
                    r.get("valid_from"),
                    r.get("valid_to"),
                    r.get("confidence"),
                )
            })
            .collect())
    }

    /// Return commits linked (via decision_git_links) to any of the given decision IDs.
    /// Returns (commit_id, sha, message, source_time, confidence).
    pub async fn trace_commits_for_decisions(
        &self,
        decision_ids: &[String],
        from: &str,
        to: &str,
    ) -> Result<Vec<(String, String, Option<String>, String, f64)>, Error> {
        if decision_ids.is_empty() {
            return Ok(vec![]);
        }
        let placeholders = decision_ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let sql = format!(
            r#"SELECT DISTINCT c.id, c.sha, c.message, c.source_time,
                      dgl.confidence
               FROM decision_git_links dgl
               JOIN commits c ON c.id = dgl.ref_id
               WHERE dgl.decision_id IN ({})
                 AND dgl.ref_type = 'commit'
                 AND c.source_time >= ?
                 AND c.source_time <= ?
               ORDER BY c.source_time"#,
            placeholders
        );
        let mut q = sqlx::query(&sql);
        for id in decision_ids {
            q = q.bind(id);
        }
        q = q.bind(from).bind(to);
        let rows = q.fetch_all(&self.pool).await?;

        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get("id"),
                    r.get("sha"),
                    r.get("message"),
                    r.get("source_time"),
                    r.get("confidence"),
                )
            })
            .collect())
    }

    /// Return episodes linked (via decisions.episode_id) to any of the given decision IDs.
    /// Returns (episode_id, source, content, occurred_at).
    pub async fn trace_episodes_for_decisions(
        &self,
        decision_ids: &[String],
        from: &str,
        to: &str,
    ) -> Result<Vec<(String, String, String, String)>, Error> {
        if decision_ids.is_empty() {
            return Ok(vec![]);
        }
        let placeholders = decision_ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let sql = format!(
            r#"SELECT DISTINCT e.id, e.source, e.content, e.occurred_at
               FROM decisions d
               JOIN episodes e ON e.id = d.episode_id
               WHERE d.id IN ({})
                 AND e.occurred_at >= ?
                 AND e.occurred_at <= ?
               ORDER BY e.occurred_at"#,
            placeholders
        );
        let mut q = sqlx::query(&sql);
        for id in decision_ids {
            q = q.bind(id);
        }
        q = q.bind(from).bind(to);
        let rows = q.fetch_all(&self.pool).await?;

        Ok(rows
            .iter()
            .map(|r| (r.get("id"), r.get("source"), r.get("content"), r.get("occurred_at")))
            .collect())
    }

    // -----------------------------------------------------------------------
    // Freshness helpers
    // -----------------------------------------------------------------------

    /// Returns the most recent `ingested_at` timestamp across all files for the
    /// given repo, or None if no files have been indexed yet.
    pub async fn last_file_ingested_at(&self, repo_id: Uuid) -> Result<Option<String>, Error> {
        let row = sqlx::query(
            "SELECT MAX(ingested_at) AS ts FROM files WHERE repo_id = ?",
        )
        .bind(repo_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get("ts").unwrap_or(None))
    }

    // -----------------------------------------------------------------------
    // focused_file_brief helpers
    // -----------------------------------------------------------------------

    /// Fetch symbols in a file with line numbers for the brief output.
    pub async fn fetch_file_symbols_brief(
        &self,
        repo_id: Uuid,
        file_path: &str,
        valid_at: &str,
    ) -> Result<Vec<(String, String, Option<i64>)>, Error> {
        let rows = sqlx::query(
            r#"SELECT s.name, s.kind, s.line
               FROM symbols s
               JOIN files f ON f.id = s.file_id
               WHERE f.repo_id = ?
                 AND f.path = ?
                 AND s.valid_from <= ?
                 AND (s.valid_to IS NULL OR s.valid_to > ?)
               ORDER BY s.line ASC"#,
        )
        .bind(repo_id.to_string())
        .bind(file_path)
        .bind(valid_at)
        .bind(valid_at)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(|r| (r.get("name"), r.get("kind"), r.get("line"))).collect())
    }

    pub async fn symbol_ids_in_file(
        &self,
        repo_id: Uuid,
        file_path: &str,
        valid_at: &str,
    ) -> Result<Vec<String>, Error> {
        Ok(sqlx::query_scalar(
            r#"SELECT s.id FROM symbols s JOIN files f ON f.id = s.file_id
               WHERE f.repo_id = ?1 AND f.path = ?2
                 AND s.valid_from <= ?3 AND (s.valid_to IS NULL OR s.valid_to > ?3)"#,
        )
        .bind(repo_id.to_string())
        .bind(file_path)
        .bind(valid_at)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Fetch cross-file callers: symbols in other files that call INTO this file.
    /// Returns (from_file, from_symbol_name) pairs ordered by confidence.
    pub async fn fetch_file_callers_brief(
        &self,
        repo_id: Uuid,
        file_path: &str,
        valid_at: &str,
        limit: usize,
    ) -> Result<Vec<(String, String)>, Error> {
        let rows = sqlx::query(
            r#"SELECT DISTINCT s_from.name AS from_name, f_from.path AS from_file
               FROM resolved_symbol_edges se
               JOIN symbols s_to   ON s_to.id   = se.to_id
               JOIN files   f_to   ON f_to.id   = s_to.file_id
               JOIN symbols s_from ON s_from.id = se.from_id
               JOIN files   f_from ON f_from.id = s_from.file_id
               WHERE f_to.repo_id = ?
                 AND f_to.path    = ?
                 AND f_from.path != f_to.path
                 AND se.valid_from    <= ? AND (se.valid_to    IS NULL OR se.valid_to    > ?)
                 AND s_to.valid_from  <= ? AND (s_to.valid_to  IS NULL OR s_to.valid_to  > ?)
                 AND s_from.valid_from <= ? AND (s_from.valid_to IS NULL OR s_from.valid_to > ?)
               ORDER BY se.confidence DESC
               LIMIT ?"#,
        )
        .bind(repo_id.to_string())
        .bind(file_path)
        .bind(valid_at).bind(valid_at)
        .bind(valid_at).bind(valid_at)
        .bind(valid_at).bind(valid_at)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(|r| (r.get("from_file"), r.get("from_name"))).collect())
    }

    /// Fetch cross-file callees: symbols in other files called FROM this file.
    /// Returns (to_file, to_symbol_name) pairs ordered by confidence.
    pub async fn fetch_file_callees_brief(
        &self,
        repo_id: Uuid,
        file_path: &str,
        valid_at: &str,
        limit: usize,
    ) -> Result<Vec<(String, String)>, Error> {
        let rows = sqlx::query(
            r#"SELECT DISTINCT s_to.name AS to_name, f_to.path AS to_file
               FROM resolved_symbol_edges se
               JOIN symbols s_from ON s_from.id = se.from_id
               JOIN files   f_from ON f_from.id = s_from.file_id
               JOIN symbols s_to   ON s_to.id   = se.to_id
               JOIN files   f_to   ON f_to.id   = s_to.file_id
               WHERE f_from.repo_id = ?
                 AND f_from.path    = ?
                 AND f_to.path     != f_from.path
                 AND se.valid_from    <= ? AND (se.valid_to    IS NULL OR se.valid_to    > ?)
                 AND s_from.valid_from <= ? AND (s_from.valid_to IS NULL OR s_from.valid_to > ?)
                 AND s_to.valid_from  <= ? AND (s_to.valid_to  IS NULL OR s_to.valid_to  > ?)
               ORDER BY se.confidence DESC
               LIMIT ?"#,
        )
        .bind(repo_id.to_string())
        .bind(file_path)
        .bind(valid_at).bind(valid_at)
        .bind(valid_at).bind(valid_at)
        .bind(valid_at).bind(valid_at)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(|r| (r.get("to_file"), r.get("to_name"))).collect())
    }
}
