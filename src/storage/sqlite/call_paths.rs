//! Call-path traversal helpers for `trace_call_path`.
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

fn symbol_row(r: &sqlx::sqlite::SqliteRow) -> SymbolRow {
    SymbolRow {
        id: r.get("id"),
        name: r.get("name"),
        kind: r.get("kind"),
        file: r.get("file"),
        line: r.get("line"),
        end_line: r.get("end_line"),
    }
}

/// 1 when the recorded build topology gives the edge's caller no dependency
/// path to its callee, and the question is about a time at or after the
/// topology was recorded (one `?`: that time). Weaver keeps no earlier
/// topology to judge an earlier time by, so for those it says nothing. A
/// repository with no build record evaluates none of it.
const QUALIFIED: &str = "(EXISTS (SELECT 1 FROM build_packages bp WHERE bp.valid_to IS NULL)
    AND ? >= (SELECT MAX(bp.valid_from) FROM build_packages bp WHERE bp.valid_to IS NULL)
    AND EXISTS (SELECT 1 FROM build_qualified q WHERE q.edge_id = se.id))";

impl SqliteStore {
    // -----------------------------------------------------------------------
    // Call-path traversal helpers
    // -----------------------------------------------------------------------

    /// Every symbol named `name` believed at `valid_at`, ordered by file and
    /// line. The one name resolver: callers decide what several matches mean.
    pub async fn symbols_named(
        &self,
        repo_id: Uuid,
        name: &str,
        valid_at: Option<&str>,
    ) -> Result<Vec<SymbolRow>, Error> {
        let at = valid_at.unwrap_or("9999-12-31T23:59:59Z");
        let rows = sqlx::query(
            r#"SELECT s.id, s.name, s.kind, f.path AS file, s.line, s.end_line
               FROM symbols s
               JOIN files f ON f.id = s.file_id
               WHERE f.repo_id = ?1 AND s.name = ?2
                 AND s.valid_from <= ?3 AND (s.valid_to IS NULL OR s.valid_to > ?3)
               ORDER BY f.path, s.line, s.id"#,
        )
        .bind(repo_id.to_string())
        .bind(name)
        .bind(at)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(symbol_row).collect())
    }

    /// Fetch a symbol's details by its ID.
    pub async fn fetch_symbol_ref_by_id(
        &self,
        symbol_id: &str,
        valid_at: &str,
    ) -> Result<Option<SymbolRow>, Error> {
        let row = sqlx::query(
            r#"SELECT s.id, s.name, s.kind, f.path AS file, s.line, s.end_line
               FROM symbols s
               JOIN files f ON f.id = s.file_id
               WHERE s.id = ?
                 AND s.valid_from <= ? AND (s.valid_to IS NULL OR s.valid_to > ?)"#,
        )
        .bind(symbol_id)
        .bind(valid_at)
        .bind(valid_at)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.as_ref().map(symbol_row))
    }

    /// Fetch edges in the requested direction from a symbol node.
    pub async fn fetch_symbol_edges(
        &self,
        symbol_id: &str,
        direction: &crate::tools::trace_call_path::TraceDirection,
        min_confidence: f64,
        valid_at: &str,
    ) -> Result<Vec<EdgeRow>, Error> {
        use crate::tools::trace_call_path::TraceDirection;

        let include_outbound = matches!(direction, TraceDirection::Outbound | TraceDirection::Both);
        let include_inbound = matches!(direction, TraceDirection::Inbound | TraceDirection::Both);

        let mut rows = Vec::new();

        if include_outbound {
            let outbound = sqlx::query(&format!(
                r#"SELECT se.to_id AS neighbor_id,
                          COALESCE(se.to_name, '') AS to_name,
                          se.edge_type, se.confidence,
                          {QUALIFIED} AS qualified
                   FROM resolved_symbol_edges se
                   WHERE se.from_id = ?
                     AND se.confidence >= ?
                     AND se.valid_from <= ?
                     AND (se.valid_to IS NULL OR se.valid_to > ?)"#,
            ))
            .bind(valid_at)
            .bind(symbol_id)
            .bind(min_confidence)
            .bind(valid_at)
            .bind(valid_at)
            .fetch_all(&self.pool)
            .await?;

            for r in outbound {
                rows.push(EdgeRow {
                    neighbor_id: r.get("neighbor_id"),
                    to_name: r.get("to_name"),
                    edge_type: r.get("edge_type"),
                    confidence: r.get("confidence"),
                    qualified: r.get("qualified"),
                });
            }
        }

        if include_inbound {
            let inbound = sqlx::query(&format!(
                r#"SELECT se.from_id AS neighbor_id,
                          COALESCE(se.to_name, '') AS to_name,
                          se.edge_type, se.confidence,
                          {QUALIFIED} AS qualified
                   FROM resolved_symbol_edges se
                   WHERE se.to_id = ?
                     AND se.confidence >= ?
                     AND se.valid_from <= ?
                     AND (se.valid_to IS NULL OR se.valid_to > ?)"#,
            ))
            .bind(valid_at)
            .bind(symbol_id)
            .bind(min_confidence)
            .bind(valid_at)
            .bind(valid_at)
            .fetch_all(&self.pool)
            .await?;

            for r in inbound {
                rows.push(EdgeRow {
                    neighbor_id: r.get("neighbor_id"),
                    to_name: r.get("to_name"),
                    edge_type: r.get("edge_type"),
                    confidence: r.get("confidence"),
                    qualified: r.get("qualified"),
                });
            }
        }

        Ok(rows)
    }

    /// Check if a symbol has any traversable edges (used for `truncated` detection).
    pub async fn symbol_has_edges(
        &self,
        symbol_id: &str,
        direction: &crate::tools::trace_call_path::TraceDirection,
        min_confidence: f64,
        valid_at: &str,
    ) -> Result<bool, Error> {
        use crate::tools::trace_call_path::TraceDirection;

        let (col, id_col) = match direction {
            TraceDirection::Outbound | TraceDirection::Both => ("from_id", "to_id"),
            TraceDirection::Inbound => ("to_id", "from_id"),
        };

        let sql = format!(
            r#"SELECT 1 FROM resolved_symbol_edges
               WHERE {} = ? AND {} IS NOT NULL
                 AND confidence >= ?
                 AND valid_from <= ?
                 AND (valid_to IS NULL OR valid_to > ?)
               LIMIT 1"#,
            col, id_col
        );

        let row = sqlx::query(&sql)
            .bind(symbol_id)
            .bind(min_confidence)
            .bind(valid_at)
            .bind(valid_at)
            .fetch_optional(&self.pool)
            .await?;

        Ok(row.is_some())
    }

    /// When the repository's build topology was recorded, if it was.
    pub async fn build_recorded_at(&self, repo_id: Uuid) -> Result<Option<String>, Error> {
        Ok(sqlx::query_scalar(
            "SELECT MAX(valid_from) FROM build_packages WHERE repo_id = ? AND valid_to IS NULL",
        )
        .bind(repo_id.to_string())
        .fetch_one(&self.pool)
        .await?)
    }

    /// How many symbol relationships of the repository no walk follows.
    pub async fn count_unsettled_edges(&self, repo_id: Uuid, valid_at: &str) -> Result<i64, Error> {
        Ok(sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM symbol_edges
               WHERE repo_id = ?1 AND edge_type != 'contains'
                 AND valid_from <= ?2 AND (valid_to IS NULL OR valid_to > ?2)
                 AND (to_id IS NULL OR resolution IN ('ambiguous-caller', 'ambiguous-target'))"#,
        )
        .bind(repo_id.to_string())
        .bind(valid_at)
        .fetch_one(&self.pool)
        .await?)
    }

    /// The relationships touching `symbol_ids` that no walk follows because a
    /// name did not settle on one symbol, with every symbol it could mean.
    pub async fn unsettled_relations(
        &self,
        repo_id: Uuid,
        symbol_ids: &[String],
        direction: &crate::tools::trace_call_path::TraceDirection,
        valid_at: &str,
    ) -> Result<Vec<Unsettled>, Error> {
        use crate::tools::trace_call_path::TraceDirection;
        let ids = serde_json::to_string(symbol_ids).expect("strings serialize");
        let outbound = matches!(direction, TraceDirection::Outbound | TraceDirection::Both);
        let inbound = matches!(direction, TraceDirection::Inbound | TraceDirection::Both);
        // `wanted` adds the same-named symbols of each file: a reference is
        // recorded under the first of them whichever one made or receives it.
        let rows = sqlx::query(
            r#"WITH live AS (
                   SELECT s.id, s.name, s.line, f.path
                   FROM symbols s JOIN files f ON f.id = s.file_id
                   WHERE f.repo_id = ?1
                     AND s.valid_from <= ?3 AND (s.valid_to IS NULL OR s.valid_to > ?3)
               ),
               wanted AS (
                   SELECT other.id, other.name FROM live asked
                   JOIN live other ON other.path = asked.path AND other.name = asked.name
                   WHERE asked.id IN (SELECT value FROM json_each(?2))
               )
               SELECT se.edge_type, se.resolution, se.to_name, se.from_id, se.to_id
               FROM symbol_edges se
               WHERE se.repo_id = ?1 AND se.edge_type != 'contains'
                 AND se.valid_from <= ?3 AND (se.valid_to IS NULL OR se.valid_to > ?3)
                 AND (se.to_id IS NULL OR se.resolution IN ('ambiguous-caller', 'ambiguous-target'))
                 AND ((?4 AND se.from_id IN (SELECT id FROM wanted))
                   OR (?5 AND (se.to_id IN (SELECT id FROM wanted)
                            OR (se.to_id IS NULL AND se.to_name IN (SELECT name FROM wanted)))))
               ORDER BY se.edge_type, se.to_name, se.from_id"#,
        )
        .bind(repo_id.to_string())
        .bind(ids)
        .bind(valid_at)
        .bind(outbound)
        .bind(inbound)
        .fetch_all(&self.pool)
        .await?;

        let mut out = Vec::with_capacity(rows.len());
        let mut named: std::collections::HashMap<String, Vec<SymbolRow>> = Default::default();
        for r in rows {
            let from_id: String = r.get("from_id");
            let to_id: Option<String> = r.get("to_id");
            let to_name: String = r.get::<Option<String>, _>("to_name").unwrap_or_default();
            let reason: String = r.get("resolution");
            let Some(from) = self.fetch_symbol_ref_by_id(&from_id, valid_at).await? else {
                continue;
            };
            if !named.contains_key(&to_name) {
                let found = self.symbols_named(repo_id, &to_name, Some(valid_at)).await?;
                named.insert(to_name.clone(), found);
            }
            let mut targets = named[&to_name].clone();
            if let Some(to) = &to_id {
                if let Some(to) = self.fetch_symbol_ref_by_id(to, valid_at).await? {
                    targets.retain(|s| s.file == to.file);
                }
            }
            let callers = if reason == "ambiguous-caller" {
                let mut same = self.symbols_named(repo_id, &from.name, Some(valid_at)).await?;
                same.retain(|s| s.file == from.file);
                same
            } else {
                vec![from]
            };
            out.push(Unsettled {
                edge_type: r.get("edge_type"),
                reason: if to_id.is_some() {
                    reason
                } else if targets.is_empty() {
                    "not-indexed".to_string()
                } else {
                    "several-definitions".to_string()
                },
                to_name,
                callers,
                targets,
            });
        }
        Ok(out)
    }
}
