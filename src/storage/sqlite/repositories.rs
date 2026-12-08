//! Repository rows and per-repo counts.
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

impl SqliteStore {
    // -----------------------------------------------------------------------
    // Repositories
    // -----------------------------------------------------------------------

    /// The indexed repository at `path`, for tools that only read. A path
    /// that was never ingested is the caller's error, not a new empty repo.
    pub async fn find_repository(&self, path: &str) -> Result<Repository, Error> {
        self.lookup_repository(path).await?.ok_or_else(|| Error::InvalidInput {
            field: "repo_path",
            reason: format!(
                "{path} is not indexed; run sync_adrs_from_git or ingest_symbols on it first"
            ),
        })
    }

    /// The repository at `path`, if it was ever ingested.
    pub async fn lookup_repository(&self, path: &str) -> Result<Option<Repository>, Error> {
        let path = path.strip_prefix(r"\\?\").unwrap_or(path);
        let Some(row) =
            sqlx::query("SELECT id, path, name, ingested_at FROM repositories WHERE path = ?")
                .bind(path)
                .fetch_optional(&self.pool)
                .await?
        else {
            return Ok(None);
        };
        Ok(Some(Repository {
            id: Uuid::parse_str(row.get("id")).map_err(|e| Error::Parse(e.to_string()))?,
            path: row.get("path"),
            name: row.get("name"),
            ingested_at: row.get("ingested_at"),
        }))
    }

    pub async fn upsert_repository(
        &self,
        path: &str,
        name: Option<&str>,
    ) -> Result<Repository, Error> {
        use chrono::Utc;
        let now = Utc::now().to_rfc3339();
        // Strip the Windows extended-length path prefix so all callers agree on the key.
        let path = path.strip_prefix(r"\\?\").unwrap_or(path);

        // Insert-then-read, so concurrent first ingests agree on one row.
        sqlx::query(
            "INSERT INTO repositories (id, path, name, ingested_at) VALUES (?, ?, ?, ?)
             ON CONFLICT(path) DO NOTHING",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(path)
        .bind(name)
        .bind(&now)
        .execute(&self.pool)
        .await?;

        self.lookup_repository(path)
            .await?
            .ok_or_else(|| Error::Other(anyhow::anyhow!("repository row vanished: {path}")))
    }

    pub async fn fetch_all_repositories(&self) -> Result<Vec<Repository>, Error> {
        let rows = sqlx::query(
            "SELECT id, path, name, ingested_at FROM repositories ORDER BY ingested_at DESC",
        )
        .fetch_all(&self.pool)
        .await?;

        rows.iter()
            .map(|row| {
                Ok(Repository {
                    id: Uuid::parse_str(row.get("id"))
                        .map_err(|e| Error::Parse(e.to_string()))?,
                    path: row.get("path"),
                    name: row.get("name"),
                    ingested_at: row.get("ingested_at"),
                })
            })
            .collect()
    }

    /// Delete a repository and all associated data.  Returns `true` if a row was
    /// actually removed (i.e. the path was known), `false` if not found.
    pub async fn delete_repository(&self, path: &str) -> Result<bool, Error> {
        let path = path.strip_prefix(r"\\?\").unwrap_or(path);

        let row = sqlx::query("SELECT id FROM repositories WHERE path = ?")
            .bind(path)
            .fetch_optional(&self.pool)
            .await?;

        let repo_id: String = match row {
            Some(r) => r.get("id"),
            None => return Ok(false),
        };

        let mut tx = self.begin_write().await?;

        // Decisions are XOR-sourced — `adr_id` or `episode_id` (migration 0002)
        // — so every decision-scoped delete must follow both branches. Following
        // only the ADR branch silently orphans every episode-sourced decision.
        const OWNED_DECISIONS: &str = "SELECT id FROM decisions \
             WHERE adr_id IN (SELECT id FROM adr_documents WHERE repo_id = ?) \
                OR episode_id IN (SELECT id FROM episodes WHERE repo_id = ?)";

        // ----- collect this repo's entity ids -----
        //
        // `temporal_edges` has no repo_id and stores opaque endpoints, so the
        // only way to scope it is to enumerate the ids this repo owns.
        sqlx::query("DROP TABLE IF EXISTS temp.owned_ids")
            .execute(&mut *tx)
            .await?;
        sqlx::query("CREATE TEMP TABLE owned_ids (id TEXT PRIMARY KEY)")
            .execute(&mut *tx)
            .await?;

        for stmt in [
            "INSERT OR IGNORE INTO owned_ids SELECT id FROM adr_documents WHERE repo_id = ?",
            "INSERT OR IGNORE INTO owned_ids SELECT id FROM episodes WHERE repo_id = ?",
            "INSERT OR IGNORE INTO owned_ids SELECT id FROM commits WHERE repo_id = ?",
            "INSERT OR IGNORE INTO owned_ids SELECT id FROM pull_requests WHERE repo_id = ?",
            "INSERT OR IGNORE INTO owned_ids SELECT id FROM entity_nodes WHERE repo_id = ?",
            "INSERT OR IGNORE INTO owned_ids SELECT id FROM files WHERE repo_id = ?",
            "INSERT OR IGNORE INTO owned_ids SELECT id FROM communities WHERE repo_id = ?",
            "INSERT OR IGNORE INTO owned_ids SELECT id FROM symbols \
             WHERE file_id IN (SELECT id FROM files WHERE repo_id = ?)",
        ] {
            sqlx::query(stmt).bind(&repo_id).execute(&mut *tx).await?;
        }

        sqlx::query(&format!("INSERT OR IGNORE INTO owned_ids {OWNED_DECISIONS}"))
            .bind(&repo_id)
            .bind(&repo_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query(&format!(
            "INSERT OR IGNORE INTO owned_ids \
             SELECT id FROM constraints WHERE decision_id IN ({OWNED_DECISIONS})"
        ))
        .bind(&repo_id)
        .bind(&repo_id)
        .execute(&mut *tx)
        .await?;

        // ----- edges first, while their endpoints still exist -----
        //
        // Episode fact edges carry free-text endpoints (`fact_subject` /
        // `fact_object`) that match no id, so they are scoped by the episode
        // recorded in `evidence_refs` instead.
        sqlx::query(
            "DELETE FROM temporal_edges \
             WHERE source_id IN (SELECT id FROM owned_ids) \
                OR target_id IN (SELECT id FROM owned_ids) \
                OR EXISTS (SELECT 1 FROM episodes e \
                           WHERE e.repo_id = ? \
                             AND temporal_edges.evidence_refs LIKE '%' || e.id || '%')",
        )
        .bind(&repo_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query("DROP TABLE owned_ids")
            .execute(&mut *tx)
            .await?;

        // ----- claims and evidence (Phase 4) -----
        sqlx::query(
            "DELETE FROM evidence_verifications WHERE anchor_id IN \
             (SELECT id FROM evidence_anchors WHERE repo_id = ?)",
        )
        .bind(&repo_id)
        .execute(&mut *tx)
        .await?;

        for stmt in [
            "DELETE FROM evidence_anchors WHERE repo_id = ?",
            "DELETE FROM claims WHERE repo_id = ?",
            "DELETE FROM file_imports WHERE repo_id = ?",
            "DELETE FROM bazel_relations WHERE repo_id = ?",
            "DELETE FROM bazel_targets WHERE repo_id = ?",
            "DELETE FROM bazel_configurations WHERE repo_id = ?",
            "DELETE FROM bazel_captures WHERE repo_id = ?",
            "DELETE FROM build_inputs WHERE repo_id = ?",
            "DELETE FROM build_units WHERE repo_id = ?",
            "DELETE FROM build_topology_inputs WHERE repo_id = ?",
            "DELETE FROM build_targets WHERE repo_id = ?",
            "DELETE FROM build_dependencies WHERE repo_id = ?",
            "DELETE FROM build_packages WHERE repo_id = ?",
            "DELETE FROM index_lanes WHERE repo_id = ?",
        ] {
            sqlx::query(stmt).bind(&repo_id).execute(&mut *tx).await?;
        }

        // ----- leaf tables (no dependents) first -----

        // commit_files, commit_symbol_changes → commits
        for table in ["commit_files", "commit_symbol_changes"] {
            sqlx::query(&format!(
                "DELETE FROM {table} WHERE commit_id IN (SELECT id FROM commits WHERE repo_id = ?)"
            ))
            .bind(&repo_id)
            .execute(&mut *tx)
            .await?;
        }

        // community_members → communities / symbols
        sqlx::query(
            "DELETE FROM community_members WHERE community_id IN \
             (SELECT id FROM communities WHERE repo_id = ?)",
        )
        .bind(&repo_id)
        .execute(&mut *tx)
        .await?;

        // symbol_edges has its own repo_id column
        sqlx::query("DELETE FROM symbol_edges WHERE repo_id = ?")
            .bind(&repo_id)
            .execute(&mut *tx)
            .await?;

        // constraints, code links, and git links, for both decision sources
        for stmt in [
            "DELETE FROM constraints WHERE decision_id IN",
            "DELETE FROM decision_code_links WHERE decision_id IN",
            "DELETE FROM decision_git_links WHERE decision_id IN",
        ] {
            sqlx::query(&format!("{stmt} ({OWNED_DECISIONS})"))
                .bind(&repo_id)
                .bind(&repo_id)
                .execute(&mut *tx)
                .await?;
        }

        // decisions themselves (ADR-sourced and episode-sourced)
        sqlx::query(&format!(
            "DELETE FROM decisions WHERE id IN ({OWNED_DECISIONS})"
        ))
        .bind(&repo_id)
        .bind(&repo_id)
        .execute(&mut *tx)
        .await?;

        // symbols, symbol_refs, symbol_bindings → files
        for table in ["symbol_refs", "symbol_bindings"] {
            sqlx::query(&format!(
                "DELETE FROM {table} WHERE file_id IN (SELECT id FROM files WHERE repo_id = ?)"
            ))
            .bind(&repo_id)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "DELETE FROM symbols WHERE file_id IN \
             (SELECT id FROM files WHERE repo_id = ?)",
        )
        .bind(&repo_id)
        .execute(&mut *tx)
        .await?;

        // routes has repo_id
        sqlx::query("DELETE FROM routes WHERE repo_id = ?")
            .bind(&repo_id)
            .execute(&mut *tx)
            .await?;

        // ----- tables with direct repo_id -----
        sqlx::query("DELETE FROM adr_documents WHERE repo_id = ?")
            .bind(&repo_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM communities WHERE repo_id = ?")
            .bind(&repo_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM entity_nodes WHERE repo_id = ?")
            .bind(&repo_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM files WHERE repo_id = ?")
            .bind(&repo_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM commits WHERE repo_id = ?")
            .bind(&repo_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM pull_requests WHERE repo_id = ?")
            .bind(&repo_id)
            .execute(&mut *tx)
            .await?;

        // after decisions, which reference episodes
        sqlx::query("DELETE FROM episodes WHERE repo_id = ?")
            .bind(&repo_id)
            .execute(&mut *tx)
            .await?;

        // ----- root -----
        sqlx::query("DELETE FROM repositories WHERE id = ?")
            .bind(&repo_id)
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        Ok(true)
    }

    /// Episodes that exist nowhere else: all but those `sync_prs` mined from
    /// pull requests, which a later sync produces again.
    pub async fn count_recorded_episodes(&self, repo_id: Uuid) -> Result<i64, Error> {
        Ok(sqlx::query_scalar(
            "SELECT COUNT(*) FROM episodes e
             WHERE e.repo_id = ?1 AND (instr(e.source, ?2) != 1
               OR EXISTS (SELECT 1 FROM decisions d WHERE d.episode_id = e.id))",
        )
        .bind(repo_id.to_string())
        .bind(crate::tools::sync_prs::MINED_SOURCE)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Every table and view of the live schema, read from SQLite itself.
    pub async fn schema_relations(&self, include_counts: bool) -> Result<Vec<SchemaRelation>, Error> {
        let rows = sqlx::query(
            r#"SELECT name, type FROM sqlite_master
               WHERE type IN ('table', 'view')
                 AND name NOT LIKE 'sqlite\_%' ESCAPE '\'
                 AND name NOT LIKE '\_sqlx%' ESCAPE '\'
               ORDER BY name"#,
        )
        .fetch_all(&self.pool)
        .await?;

        let mut relations = Vec::with_capacity(rows.len());
        for row in rows {
            let name: String = row.get("name");
            let columns = sqlx::query(
                r#"SELECT name, type, "notnull", pk FROM pragma_table_info(?)"#,
            )
            .bind(&name)
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|c| SchemaColumn {
                name: c.get("name"),
                column_type: c.get("type"),
                not_null: c.get::<i64, _>("notnull") != 0,
                primary_key: c.get::<i64, _>("pk") != 0,
            })
            .collect();
            let count = if include_counts {
                // The name comes from sqlite_master, never from a caller.
                Some(
                    sqlx::query_scalar(&format!("SELECT COUNT(*) FROM \"{name}\""))
                        .fetch_one(&self.pool)
                        .await?,
                )
            } else {
                None
            };
            relations.push(SchemaRelation {
                is_view: row.get::<String, _>("type") == "view",
                name,
                columns,
                count,
            });
        }
        Ok(relations)
    }

    pub async fn repository_counts(
        &self,
        repo_id: Uuid,
    ) -> Result<std::collections::BTreeMap<String, i64>, Error> {
        let mut counts = std::collections::BTreeMap::new();
        counts.insert(
            "adr_documents".to_string(),
            count_query(
                &self.pool,
                "SELECT COUNT(*) AS count FROM adr_documents WHERE repo_id = ?",
                repo_id,
                false,
            )
            .await?,
        );
        counts.insert(
            "decisions".to_string(),
            count_query(
                &self.pool,
                r#"SELECT COUNT(*) AS count
                   FROM decisions d
                   LEFT JOIN adr_documents a ON a.id = d.adr_id
                   LEFT JOIN episodes e ON e.id = d.episode_id
                   WHERE a.repo_id = ? OR e.repo_id = ?"#,
                repo_id,
                true,
            )
            .await?,
        );
        counts.insert(
            "constraints".to_string(),
            count_query(
                &self.pool,
                r#"SELECT COUNT(*) AS count
                   FROM constraints c
                   JOIN decisions d ON d.id = c.decision_id
                   LEFT JOIN adr_documents a ON a.id = d.adr_id
                   LEFT JOIN episodes e ON e.id = d.episode_id
                   WHERE a.repo_id = ? OR e.repo_id = ?"#,
                repo_id,
                true,
            )
            .await?,
        );
        counts.insert(
            "files".to_string(),
            count_query(
                &self.pool,
                "SELECT COUNT(*) AS count FROM files WHERE repo_id = ?",
                repo_id,
                false,
            )
            .await?,
        );
        counts.insert(
            "symbols".to_string(),
            count_query(
                &self.pool,
                r#"SELECT COUNT(*) AS count
                   FROM symbols s
                   JOIN files f ON f.id = s.file_id
                   WHERE f.repo_id = ?"#,
                repo_id,
                false,
            )
            .await?,
        );
        counts.insert(
            "episodes".to_string(),
            count_query(
                &self.pool,
                "SELECT COUNT(*) AS count FROM episodes WHERE repo_id = ?",
                repo_id,
                false,
            )
            .await?,
        );
        counts.insert(
            "decision_code_links".to_string(),
            count_query(
                &self.pool,
                r#"SELECT COUNT(*) AS count
                   FROM decision_code_links dcl
                   JOIN decisions d ON d.id = dcl.decision_id
                   LEFT JOIN adr_documents a ON a.id = d.adr_id
                   LEFT JOIN episodes e ON e.id = d.episode_id
                   WHERE a.repo_id = ? OR e.repo_id = ?"#,
                repo_id,
                true,
            )
            .await?,
        );
        Ok(counts)
    }

}
