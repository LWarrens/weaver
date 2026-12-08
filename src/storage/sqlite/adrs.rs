//! ADR document rows.
//!
//! Split out of the original monolithic `sqlite.rs`; all methods extend
//! [`SqliteStore`].

#![allow(unused_imports)]

use sqlx::SqliteConnection;
use std::collections::HashMap;

use crate::domain::entities::supersession_pairs;
use sqlx::{sqlite::SqlitePoolOptions, Row, SqlitePool};
use uuid::Uuid;

use crate::domain::entities::{
    AdrDocument, AdrStatus, Constraint, ConstraintSummary, Decision, DecisionCodeLink,
    DecisionSummary, EntityNode, LinkSource, LinkType, Repository,
};
use crate::error::Error;

use super::claims::{insert_claim_on, insert_evidence_anchor_on};
use super::decisions::{
    close_decision_on, insert_constraint_on, insert_decision_code_link_on, insert_decision_on,
};
use super::entities::upsert_entity_node_on;
use super::episodes::insert_temporal_edge_on;
use super::*;
use crate::domain::anchors::normalize_ws;

impl SqliteStore {
    // -----------------------------------------------------------------------
    // ADR documents
    // -----------------------------------------------------------------------

    /// Natural-key fingerprints of the ADR lane's declared facts, one string per
    /// row, for the integrity oracle (REQ-058). No UUID or timestamp appears in a
    /// key, so a live index and a from-scratch rebuild compare equal when they
    /// declare the same facts. Duplicate strings are meaningful: callers compare
    /// multisets.
    ///
    /// Only the latest document version per `adr_id` is projected (a full
    /// re-sync has no history). Links and edges are deliberately not filtered by
    /// their decision's validity: an open row hanging off a closed decision is
    /// exactly the stale state the oracle exists to surface.
    ///
    /// `mentions` edges are not projected: the ADR parser never fills service or
    /// module mentions, so ADR sync cannot currently create them.
    pub async fn adr_declared_facts(&self, repo_id: Uuid) -> Result<Vec<String>, Error> {
        let rows: Vec<String> = sqlx::query_scalar(
            r#"WITH latest AS (
                   SELECT a.id, a.adr_id, a.title, a.status, a.valid_to
                   FROM adr_documents a
                   WHERE a.repo_id = ?1
                     AND a.id = (SELECT b.id FROM adr_documents b
                                 WHERE b.repo_id = a.repo_id AND b.adr_id = a.adr_id
                                 ORDER BY b.ingested_at DESC, b.valid_from DESC LIMIT 1)
               )
               SELECT 'adr|' || adr_id || '|' || status || '|'
                      || CASE WHEN valid_to IS NULL THEN 'open' ELSE 'closed' END
                      || '|' || title
               FROM latest
               UNION ALL
               SELECT 'supersedes|' || a.adr_id || '|' || j.value
               FROM adr_documents a, json_each(a.supersedes) j
               WHERE a.repo_id = ?1 AND a.valid_to IS NULL
               UNION ALL
               SELECT 'link|' || a.adr_id || '|' || dcl.file_path || '|'
                      || dcl.link_type
                      || '|' || printf('%.2f', dcl.confidence)
               FROM decision_code_links dcl
               JOIN decisions d ON d.id = dcl.decision_id
               JOIN adr_documents a ON a.id = d.adr_id
               WHERE a.repo_id = ?1 AND dcl.valid_to IS NULL AND dcl.link_source = 'adr_text'
               UNION ALL
               SELECT 'decision|' || a.adr_id || '|' || d.text
               FROM decisions d
               JOIN adr_documents a ON a.id = d.adr_id
               WHERE d.valid_to IS NULL AND a.repo_id = ?1
               UNION ALL
               SELECT 'constraint|' || a.adr_id || '|' || c.text || '|' || printf('%.2f', c.confidence)
               FROM constraints c
               JOIN decisions d ON d.id = c.decision_id
               JOIN adr_documents a ON a.id = d.adr_id
               WHERE c.valid_to IS NULL AND a.repo_id = ?1"#,
        )
        .bind(repo_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn find_current_adr(
        &self,
        repo_id: Uuid,
        source_uri: &str,
    ) -> Result<Option<AdrDocument>, Error> {
        let row = sqlx::query(
            r#"SELECT id, repo_id, adr_id, title, status, date, context, decision,
                      consequences, supersedes, superseded_by, file_mentions,
                      service_mentions, module_mentions, source_uri,
                      effective_from, effective_to, valid_from, valid_to,
                      ingested_at, source_time, confidence
               FROM adr_documents
               WHERE repo_id = ? AND source_uri = ? AND valid_to IS NULL
               LIMIT 1"#,
        )
        .bind(repo_id.to_string())
        .bind(source_uri)
        .fetch_optional(&self.pool)
        .await?;

        row.map(|r| row_to_adr(&r)).transpose()
    }

    /// Stop believing an ADR document version and everything its decisions carry.
    pub async fn retire_adr(&self, adr_doc_id: Uuid, valid_to: &str) -> Result<(), Error> {
        let mut tx = self.begin_write().await?;
        retire_adr_on(&mut tx, adr_doc_id, valid_to).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Replace one ADR document version with the next in one transaction, so an
    /// interrupted sync leaves either the old version or the new one.
    pub async fn write_adr_version(&self, version: &AdrVersion, now: &str) -> Result<(), Error> {
        let mut tx = self.begin_write().await?;
        // Episodes supporting the replaced decision keep supporting its
        // successor only while the text they matched is unchanged.
        let mut support: Vec<(String, f64, String)> = Vec::new();
        if let (Some(old), Some(decision)) = (version.replaces, &version.decision) {
            support = sqlx::query_as(
                "SELECT e.source_id, e.confidence, e.evidence_refs
                 FROM temporal_edges e JOIN decisions d ON d.id = e.target_id
                 WHERE e.edge_type = 'supports' AND e.valid_to IS NULL
                   AND d.valid_to IS NULL AND d.adr_id = ?1 AND d.text = ?2",
            )
            .bind(old.to_string())
            .bind(&decision.text)
            .fetch_all(&mut *tx)
            .await?;
        }
        let withdrawn = Withdrawn::of(&mut tx, version.replaces, &version.document).await?;
        // File links whose contributor is unknown are not the document's, so a
        // new version cannot supply them again.
        let unattributed: Vec<(String, String, f64)> = match version.replaces {
            Some(old) => sqlx::query_as(
                "SELECT DISTINCT l.file_path, l.link_type, l.confidence
                 FROM decision_code_links l JOIN decisions d ON d.id = l.decision_id
                 WHERE d.adr_id = ? AND l.valid_to IS NULL AND l.link_source = 'unattributed'",
            )
            .bind(old.to_string())
            .fetch_all(&mut *tx)
            .await?,
            None => Vec::new(),
        };
        if let Some(old) = version.replaces {
            retire_adr_on(&mut tx, old, now).await?;
        }
        insert_adr_on(&mut tx, &version.document).await?;
        if let Some(decision) = &version.decision {
            insert_decision_on(&mut tx, decision).await?;
            for (episode_id, confidence, refs) in support {
                sqlx::query(
                    "INSERT INTO temporal_edges
                     (id, edge_type, source_id, source_type, target_id, target_type,
                      valid_from, ingested_at, confidence, evidence_refs)
                     VALUES (?, 'supports', ?, 'episode', ?, 'decision', ?, ?, ?, ?)",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(episode_id)
                .bind(decision.id.to_string())
                .bind(now)
                .bind(now)
                .bind(confidence)
                .bind(refs)
                .execute(&mut *tx)
                .await?;
            }
            for constraint in &version.constraints {
                insert_constraint_on(&mut tx, constraint).await?;
            }
            for (claim, anchor) in &version.claims {
                insert_claim_on(&mut tx, claim).await?;
                insert_evidence_anchor_on(&mut tx, anchor).await?;
            }
            for link in &version.code_links {
                insert_decision_code_link_on(&mut tx, link).await?;
            }
            for (name, entity_type) in &version.mentions {
                let entity = upsert_entity_node_on(
                    &mut tx,
                    version.document.repo_id,
                    name,
                    Some(entity_type),
                    0.8,
                    now,
                )
                .await?;
                let edge = TemporalEdge {
                    id: Uuid::new_v4(),
                    edge_type: "mentions".to_string(),
                    source_id: decision.id.to_string(),
                    source_type: "decision".to_string(),
                    target_id: entity.id.to_string(),
                    target_type: "entity".to_string(),
                    valid_from: now.to_string(),
                    valid_to: None,
                    ingested_at: now.to_string(),
                    confidence: 0.85,
                    evidence_refs: vec![version.document.id],
                };
                insert_temporal_edge_on(&mut tx, &edge).await?;
            }
            for (file_path, link_type, confidence) in unattributed {
                sqlx::query(
                    "INSERT INTO decision_code_links
                     (id, decision_id, file_path, link_type, link_source, confidence, valid_from, ingested_at, evidence_refs)
                     VALUES (?, ?, ?, ?, 'unattributed', ?, ?, ?, '[]')",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(decision.id.to_string())
                .bind(file_path)
                .bind(link_type)
                .bind(confidence)
                .bind(now)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
            withdrawn.carry(&mut tx, decision, &version.constraints, now).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn insert_adr(&self, doc: &AdrDocument) -> Result<(), Error> {
        insert_adr_on(&mut *self.pool.acquire().await?, doc).await
    }

    /// The current ADR whose id matches `adr_ref` in any accepted spelling
    /// ("ADR-0003", "ADR-3", "0003", "3"). The single ADR-id resolver.
    pub async fn find_current_adr_by_id(
        &self,
        repo_id: Uuid,
        adr_ref: &str,
    ) -> Result<Option<AdrDocument>, Error> {
        let Some(adr_id) = crate::domain::adr_parser::canonical_adr_id(adr_ref) else {
            return Ok(None);
        };
        let row = sqlx::query(
            r#"SELECT id, repo_id, adr_id, title, status, date, context, decision,
                      consequences, supersedes, superseded_by, file_mentions,
                      service_mentions, module_mentions, source_uri,
                      effective_from, effective_to, valid_from, valid_to,
                      ingested_at, source_time, confidence
               FROM adr_documents
               WHERE repo_id = ? AND adr_id = ? AND valid_to IS NULL
               ORDER BY valid_from DESC
               LIMIT 1"#,
        )
        .bind(repo_id.to_string())
        .bind(&adr_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| row_to_adr(&r)).transpose()
    }

    pub async fn list_current_adrs(&self, repo_id: Uuid) -> Result<Vec<AdrDocument>, Error> {
        self.list_adrs_at(repo_id, None).await
    }

    /// ADR documents believed at `valid_at` (default: now).
    async fn list_adrs_at(
        &self,
        repo_id: Uuid,
        valid_at: Option<&str>,
    ) -> Result<Vec<AdrDocument>, Error> {
        let at = valid_at.unwrap_or("9999-12-31T23:59:59Z");
        let rows = sqlx::query(
            r#"SELECT id, repo_id, adr_id, title, status, date, context, decision,
                      consequences, supersedes, superseded_by, file_mentions,
                      service_mentions, module_mentions, source_uri,
                      effective_from, effective_to, valid_from, valid_to,
                      ingested_at, source_time, confidence
               FROM adr_documents
               WHERE repo_id = ?1
                 AND valid_from <= ?2 AND (valid_to IS NULL OR valid_to > ?2)"#,
        )
        .bind(repo_id.to_string())
        .bind(at)
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(row_to_adr).collect()
    }

    /// Superseded ADR id to the ADRs superseding it, as stated by the documents
    /// believed at `belief_at`. With `effective_at`, a superseding ADR not yet in
    /// effect then does not count; neither does a proposed or rejected one.
    pub async fn supersessions(
        &self,
        repo_id: Uuid,
        belief_at: Option<&str>,
        effective_at: Option<&str>,
    ) -> Result<HashMap<String, Vec<String>>, Error> {
        let adrs = self.list_adrs_at(repo_id, belief_at).await?;
        // Unasked, a successor counts only once it is in effect.
        let now = chrono::Utc::now().to_rfc3339();
        let effective_at = effective_at.or(belief_at).unwrap_or(&now);
        let counts = |newer: &str| {
            adrs.iter().find(|a| a.adr_id == newer).is_none_or(|a| {
                !matches!(a.status, AdrStatus::Proposed | AdrStatus::Rejected)
                    && a.effective_from.as_deref().unwrap_or(&a.valid_from) <= effective_at
            })
        };
        let mut superseded: HashMap<String, Vec<String>> = HashMap::new();
        for (newer, older) in supersession_pairs(&adrs) {
            if counts(&newer) {
                superseded.entry(older).or_default().push(newer);
            }
        }
        Ok(superseded)
    }

    /// Give `decisions` their effective status under [`Self::supersessions`].
    pub(crate) async fn mark_superseded<'a>(
        &self,
        repo_id: Uuid,
        belief_at: Option<&str>,
        effective_at: Option<&str>,
        decisions: impl IntoIterator<Item = &'a mut DecisionSummary>,
    ) -> Result<(), Error> {
        let superseded = self.supersessions(repo_id, belief_at, effective_at).await?;
        for d in decisions {
            if let Some(by) = superseded.get(&d.adr_id) {
                d.status = "superseded".to_string();
                d.superseded_by = by.clone();
            }
        }
        Ok(())
    }
}

/// The statements of an ADR that have been retracted, from any version of it.
/// Retraction is recorded knowledge that lives only on those rows, so a new
/// version of the document must start with the same statements withdrawn: while
/// its decision or constraint text reads the same, it is not a new statement.
struct Withdrawn {
    decisions: Vec<String>,
    /// Text, and whether it was retracted from the version being replaced.
    constraints: Vec<(String, bool)>,
    /// The replaced version's sections read the same, so a constraint that
    /// differs was only extracted differently: one containing a withdrawn text
    /// is it.
    same_text: bool,
}

impl Withdrawn {
    async fn of(
        conn: &mut SqliteConnection,
        replaced: Option<Uuid>,
        new: &AdrDocument,
    ) -> Result<Self, Error> {
        // A row closed while its document was still believed was retracted;
        // re-versioning closes rows at the moment it closes the document.
        let decisions: Vec<String> = sqlx::query_scalar(
            "SELECT d.text FROM decisions d JOIN adr_documents a ON a.id = d.adr_id
             WHERE a.repo_id = ? AND a.adr_id = ?
               AND d.valid_to IS NOT NULL AND (a.valid_to IS NULL OR d.valid_to < a.valid_to)",
        )
        .bind(new.repo_id.to_string())
        .bind(&new.adr_id)
        .fetch_all(&mut *conn)
        .await?;
        // Likewise a constraint closed before its decision was: closed with it,
        // it was the decision that was retracted.
        let constraints: Vec<(String, bool)> = sqlx::query_as(
            "SELECT c.text, a.id IS ? FROM constraints c
             JOIN decisions d ON d.id = c.decision_id
             JOIN adr_documents a ON a.id = d.adr_id
             WHERE a.repo_id = ? AND a.adr_id = ?
               AND c.valid_to IS NOT NULL AND (a.valid_to IS NULL OR c.valid_to < a.valid_to)
               AND (d.valid_to IS NULL OR c.valid_to < d.valid_to)",
        )
        .bind(replaced.map(|id| id.to_string()))
        .bind(new.repo_id.to_string())
        .bind(&new.adr_id)
        .fetch_all(&mut *conn)
        .await?;
        let same_text = match replaced {
            Some(old) => {
                let sections = sqlx::query(
                    "SELECT context, decision, consequences FROM adr_documents WHERE id = ?",
                )
                .bind(old.to_string())
                .fetch_one(&mut *conn)
                .await?;
                let same = |column: &str, now: &Option<String>| {
                    let before: Option<String> = sections.get(column);
                    before.as_deref().map(normalize_ws) == now.as_deref().map(normalize_ws)
                };
                same("context", &new.context)
                    && same("decision", &new.decision)
                    && same("consequences", &new.consequences)
            }
            None => false,
        };
        Ok(Self {
            decisions: decisions.iter().map(|t| normalize_ws(t)).collect(),
            constraints: constraints
                .into_iter()
                .map(|(text, replaced)| (normalize_ws(&text), replaced))
                .collect(),
            same_text,
        })
    }

    async fn carry(
        &self,
        conn: &mut SqliteConnection,
        decision: &Decision,
        constraints: &[Constraint],
        now: &str,
    ) -> Result<(), Error> {
        if self.decisions.contains(&normalize_ws(&decision.text)) {
            super::decisions::close_decision_on(conn, &decision.id.to_string(), now).await?;
            return Ok(());
        }
        for constraint in constraints {
            let text = normalize_ws(&constraint.text);
            if self.constraints.iter().any(|(old, replaced)| {
                *old == text || (*replaced && self.same_text && text.contains(old.as_str()))
            }) {
                super::decisions::close_constraint_on(conn, &constraint.id.to_string(), now).await?;
            }
        }
        Ok(())
    }
}

pub(super) async fn insert_adr_on(
    conn: &mut SqliteConnection,
    doc: &AdrDocument,
) -> Result<(), Error> {
    let supersedes = serde_json::to_string(&doc.supersedes).unwrap();
    let file_mentions = serde_json::to_string(&doc.file_mentions).unwrap();
    let service_mentions = serde_json::to_string(&doc.service_mentions).unwrap();
    let module_mentions = serde_json::to_string(&doc.module_mentions).unwrap();

    sqlx::query(
        r#"INSERT INTO adr_documents
           (id, repo_id, adr_id, title, status, date, context, decision,
            consequences, supersedes, superseded_by, file_mentions,
            service_mentions, module_mentions, source_uri,
            effective_from, effective_to, valid_from, valid_to,
            ingested_at, source_time, confidence)
           VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"#,
    )
    .bind(doc.id.to_string())
    .bind(doc.repo_id.to_string())
    .bind(&doc.adr_id)
    .bind(&doc.title)
    .bind(doc.status.as_str())
    .bind(&doc.date)
    .bind(&doc.context)
    .bind(&doc.decision)
    .bind(&doc.consequences)
    .bind(&supersedes)
    .bind(&doc.superseded_by)
    .bind(&file_mentions)
    .bind(&service_mentions)
    .bind(&module_mentions)
    .bind(&doc.source_uri)
    .bind(&doc.effective_from)
    .bind(&doc.effective_to)
    .bind(&doc.valid_from)
    .bind(&doc.valid_to)
    .bind(&doc.ingested_at)
    .bind(&doc.source_time)
    .bind(doc.confidence)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn retire_adr_on(
    conn: &mut SqliteConnection,
    adr_doc_id: Uuid,
    valid_to: &str,
) -> Result<(), Error> {
    sqlx::query("UPDATE adr_documents SET valid_to = ? WHERE id = ? AND valid_to IS NULL")
        .bind(valid_to)
        .bind(adr_doc_id.to_string())
        .execute(&mut *conn)
        .await?;
    let decisions: Vec<String> =
        sqlx::query_scalar("SELECT id FROM decisions WHERE adr_id = ? AND valid_to IS NULL")
            .bind(adr_doc_id.to_string())
            .fetch_all(&mut *conn)
            .await?;
    for id in decisions {
        close_decision_on(conn, &id, valid_to).await?;
    }
    Ok(())
}
