//! Decisions, decision-code links, supersession edges, and the queries behind `find_decisions_for_code`.
//!
//! Split out of the original monolithic `sqlite.rs`; all methods extend
//! [`SqliteStore`].

#![allow(unused_imports)]

use sqlx::SqliteConnection;
use sqlx::{sqlite::SqlitePoolOptions, Row, SqlitePool};
use uuid::Uuid;

use crate::domain::entities::{
    AdrDocument, AdrStatus, Constraint, ConstraintSummary, Decision, DecisionCodeLink,
    DecisionSummary, EntityNode, LinkSource, LinkType, Repository,
};
use crate::error::Error;

use super::*;

impl SqliteStore {
    // -----------------------------------------------------------------------
    // Decisions
    // -----------------------------------------------------------------------

    /// Stop believing a decision as of `valid_to`, together with everything that
    /// only exists because of it: its constraints, the claims about both, its
    /// code and git links, and every temporal edge touching it or its
    /// constraints. The one decision-closing routine (re-versioned or deleted
    /// ADRs, retraction). Rows already closed keep their original `valid_to`.
    /// Returns `(decisions_closed, constraints_closed)`.
    pub async fn close_decision(
        &self,
        decision_id: &str,
        valid_to: &str,
    ) -> Result<(i64, i64), Error> {
        let mut tx = self.begin_write().await?;
        let done = close_decision_on(&mut tx, decision_id, valid_to).await?;
        tx.commit().await?;
        Ok(done)
    }

    /// Stop believing a single constraint, its claim, and the edges touching it.
    /// Returns the number of constraints closed (0 or 1).
    pub async fn close_constraint(&self, constraint_id: &str, valid_to: &str) -> Result<i64, Error> {
        let mut tx = self.begin_write().await?;
        let closed = close_constraint_on(&mut tx, constraint_id, valid_to).await?;
        tx.commit().await?;
        Ok(closed)
    }

    pub async fn insert_decision(&self, d: &Decision) -> Result<(), Error> {
        insert_decision_on(&mut *self.pool.acquire().await?, d).await
    }

    pub async fn find_constraint_facts_for_adr(
        &self,
        adr_doc_id: Uuid,
    ) -> Result<Vec<(String, f64)>, Error> {
        let rows = sqlx::query(
            r#"SELECT c.text, c.confidence
               FROM constraints c
               JOIN decisions d ON c.decision_id = d.id
               WHERE d.adr_id = ?
               ORDER BY c.text, c.confidence"#,
        )
        .bind(adr_doc_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .iter()
            .map(|r| (r.get("text"), r.get("confidence")))
            .collect())
    }

    // -----------------------------------------------------------------------
    // Decision code links
    // -----------------------------------------------------------------------

    #[cfg(test)]
    pub async fn insert_test_temporal_edge(
        &self,
        edge_type: &str,
        source_decision_id: &str,
        target_decision_id: &str,
        valid_from: &str,
        ingested_at: &str,
    ) -> Result<(), Error> {
        sqlx::query(
            r#"INSERT INTO temporal_edges
               (id, edge_type, source_id, source_type, target_id, target_type,
                valid_from, valid_to, ingested_at, confidence, evidence_refs)
               VALUES (?, ?, ?, 'decision', ?, 'decision', ?, NULL, ?, 1.0, '[]')"#,
        )
        .bind(Uuid::new_v4().to_string())
        .bind(edge_type)
        .bind(source_decision_id)
        .bind(target_decision_id)
        .bind(valid_from)
        .bind(ingested_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

impl SqliteStore {
    // -----------------------------------------------------------------------
    // Queries for find_decisions_for_code
    // -----------------------------------------------------------------------

    /// `(decision id, file)` for every link from a decision to one of
    /// `file_paths` believed at `valid_at`.
    pub async fn decision_links_to_files(
        &self,
        file_paths: &[String],
        valid_at: Option<&str>,
    ) -> Result<Vec<(String, String)>, Error> {
        let at = valid_at.unwrap_or("9999-12-31T23:59:59Z");
        let paths = serde_json::to_string(file_paths).expect("strings serialize");
        Ok(sqlx::query_as(
            r#"SELECT DISTINCT decision_id, file_path FROM decision_code_links
               WHERE file_path IN (SELECT value FROM json_each(?1))
                 AND valid_from <= ?2 AND (valid_to IS NULL OR valid_to > ?2)
               ORDER BY decision_id, file_path"#,
        )
        .bind(paths)
        .bind(at)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Decisions linked to a file, as believed at `known_at` (default: now)
    /// and, with `effective_at`, only those in effect by then.
    pub async fn find_decisions_for_file(
        &self,
        repo_id: Uuid,
        file_path: &str,
        known_at: Option<&str>,
        effective_at: Option<&str>,
    ) -> Result<Vec<DecisionSummary>, Error> {
        let ids: Vec<String> = self
            .decision_links_to_files(&[file_path.to_string()], known_at)
            .await?
            .into_iter()
            .map(|(decision, _)| decision)
            .collect();
        self.find_decisions_by_ids(repo_id, &ids, known_at, effective_at, 0.0)
            .await
    }

    /// Relative file paths with an open link to the given decision.
    /// `(id, text)` of a decision's open constraints.
    pub async fn open_constraints_for_decision(
        &self,
        decision_id: &str,
    ) -> Result<Vec<(String, String)>, Error> {
        let rows = sqlx::query_as(
            "SELECT id, text FROM constraints WHERE decision_id = ? AND valid_to IS NULL",
        )
        .bind(decision_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn file_paths_linked_to_decision(
        &self,
        decision_id: &str,
    ) -> Result<Vec<String>, Error> {
        let rows = sqlx::query_scalar(
            r#"SELECT DISTINCT file_path FROM decision_code_links
               WHERE decision_id = ? AND valid_to IS NULL"#,
        )
        .bind(decision_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// The constraints these decisions carried as believed at `known_at`
    /// (default: now).
    pub async fn find_constraints_for_decisions(
        &self,
        decision_ids: &[String],
        known_at: Option<&str>,
    ) -> Result<Vec<ConstraintSummary>, Error> {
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
            "SELECT id, decision_id, text, confidence FROM constraints
             WHERE decision_id IN ({}) AND valid_from <= ? AND (valid_to IS NULL OR valid_to > ?)",
            placeholders
        );

        let mut q = sqlx::query(&sql);
        for id in decision_ids {
            q = q.bind(id.as_str());
        }
        q = q.bind(at).bind(at);

        let rows = q.fetch_all(&self.pool).await?;

        Ok(rows
            .iter()
            .map(|r| ConstraintSummary {
                id: r.get("id"),
                decision_id: r.get("decision_id"),
                text: r.get("text"),
                confidence: r.get("confidence"),
            })
            .collect())
    }
}

pub(super) async fn close_constraint_on(
    conn: &mut SqliteConnection,
    constraint_id: &str,
    valid_to: &str,
) -> Result<i64, Error> {
    sqlx::query(
        "UPDATE claims SET valid_to = ? WHERE valid_to IS NULL
           AND subject_type = 'constraint' AND subject_id = ?",
    )
    .bind(valid_to)
    .bind(constraint_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE temporal_edges SET valid_to = ?1 WHERE valid_to IS NULL
           AND (source_id = ?2 OR target_id = ?2)",
    )
    .bind(valid_to)
    .bind(constraint_id)
    .execute(&mut *conn)
    .await?;
    let n = sqlx::query(
        "UPDATE constraints SET valid_to = ? WHERE id = ? AND valid_to IS NULL",
    )
    .bind(valid_to)
    .bind(constraint_id)
    .execute(&mut *conn)
    .await?
    .rows_affected() as i64;
    Ok(n)
}

pub(super) async fn close_decision_on(
    conn: &mut SqliteConnection,
    decision_id: &str,
    valid_to: &str,
) -> Result<(i64, i64), Error> {
    sqlx::query(
        r#"UPDATE claims SET valid_to = ?1
           WHERE valid_to IS NULL AND (
             (subject_type = 'decision' AND subject_id = ?2)
             OR (subject_type = 'constraint' AND subject_id IN
                 (SELECT id FROM constraints WHERE decision_id = ?2)))"#,
    )
    .bind(valid_to)
    .bind(decision_id)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        r#"UPDATE temporal_edges SET valid_to = ?1
           WHERE valid_to IS NULL AND (
             source_id = ?2 OR target_id = ?2
             OR source_id IN (SELECT id FROM constraints WHERE decision_id = ?2)
             OR target_id IN (SELECT id FROM constraints WHERE decision_id = ?2))"#,
    )
    .bind(valid_to)
    .bind(decision_id)
    .execute(&mut *conn)
    .await?;
    for table in ["decision_code_links", "decision_git_links"] {
        sqlx::query(&format!(
            "UPDATE {table} SET valid_to = ? WHERE decision_id = ? AND valid_to IS NULL"
        ))
        .bind(valid_to)
        .bind(decision_id)
        .execute(&mut *conn)
        .await?;
    }
    let constraints = sqlx::query(
        "UPDATE constraints SET valid_to = ? WHERE decision_id = ? AND valid_to IS NULL",
    )
    .bind(valid_to)
    .bind(decision_id)
    .execute(&mut *conn)
    .await?
    .rows_affected() as i64;
    let decisions = sqlx::query(
        "UPDATE decisions SET valid_to = ? WHERE id = ? AND valid_to IS NULL",
    )
    .bind(valid_to)
    .bind(decision_id)
    .execute(&mut *conn)
    .await?
    .rows_affected() as i64;
    Ok((decisions, constraints))
}

pub(super) async fn insert_decision_on(
    conn: &mut SqliteConnection,
    d: &Decision,
) -> Result<(), Error> {
    let evidence_refs = serde_json::to_string(
        &d.evidence_refs
            .iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>(),
    )
    .unwrap();

    sqlx::query(
        r#"INSERT INTO decisions
           (id, title, adr_id, episode_id, text, source_uri, valid_from, valid_to,
            ingested_at, source_time, confidence, evidence_refs)
           VALUES (?,?,?,?,?,?,?,?,?,?,?,?)"#,
    )
    .bind(d.id.to_string())
    .bind(&d.title)
    .bind(d.adr_id.map(|id| id.to_string()))
    .bind(d.episode_id.map(|id| id.to_string()))
    .bind(&d.text)
    .bind(&d.source_uri)
    .bind(&d.valid_from)
    .bind(&d.valid_to)
    .bind(&d.ingested_at)
    .bind(&d.source_time)
    .bind(d.confidence)
    .bind(&evidence_refs)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(super) async fn insert_constraint_on(
    conn: &mut SqliteConnection,
    c: &Constraint,
) -> Result<(), Error> {
    let evidence_refs = serde_json::to_string(
        &c.evidence_refs
            .iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>(),
    )
    .unwrap();

    sqlx::query(
        r#"INSERT INTO constraints
           (id, decision_id, text, source_uri, valid_from, valid_to,
            ingested_at, source_time, confidence, evidence_refs)
           VALUES (?,?,?,?,?,?,?,?,?,?)"#,
    )
    .bind(c.id.to_string())
    .bind(c.decision_id.to_string())
    .bind(&c.text)
    .bind(&c.source_uri)
    .bind(&c.valid_from)
    .bind(&c.valid_to)
    .bind(&c.ingested_at)
    .bind(&c.source_time)
    .bind(c.confidence)
    .bind(&evidence_refs)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(super) async fn insert_decision_code_link_on(
    conn: &mut SqliteConnection,
    link: &DecisionCodeLink,
) -> Result<(), Error> {
    let link_type = match link.link_type {
        LinkType::Mentions => "mentions",
        LinkType::AppliesTo => "applies_to",
        LinkType::Modifies => "modifies",
    };
    let link_source = match link.link_source {
        LinkSource::AdrText => "adr_text",
        LinkSource::GitHistory => "git_history",
        LinkSource::Inferred => "inferred",
    };
    let evidence_refs = serde_json::to_string(
        &link
            .evidence_refs
            .iter()
            .map(|u| u.to_string())
            .collect::<Vec<_>>(),
    )
    .unwrap();

    sqlx::query(
        r#"INSERT OR IGNORE INTO decision_code_links
           (id, decision_id, file_path, link_type, link_source,
            confidence, valid_from, valid_to, ingested_at, evidence_refs)
           VALUES (?,?,?,?,?,?,?,?,?,?)"#,
    )
    .bind(link.id.to_string())
    .bind(link.decision_id.to_string())
    .bind(&link.file_path)
    .bind(link_type)
    .bind(link_source)
    .bind(link.confidence)
    .bind(&link.valid_from)
    .bind(&link.valid_to)
    .bind(&link.ingested_at)
    .bind(&evidence_refs)
    .execute(&mut *conn)
    .await?;
    Ok(())
}
