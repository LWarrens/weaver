//! The symbol lane: per-file observations (files, symbols, raw references,
//! bindings, routes) and the derived call graph, imports and communities
//! (docs/REFACTOR.md D8). All methods extend [`SqliteStore`].

#![allow(unused_imports)]

use sqlx::{sqlite::SqlitePoolOptions, Row, SqlitePool};
use uuid::Uuid;

use crate::domain::entities::{
    AdrDocument, AdrStatus, Constraint, ConstraintSummary, Decision, DecisionCodeLink,
    DecisionSummary, EntityNode, LinkSource, LinkType, Repository,
};
use crate::domain::symbol_graph::{
    DerivedEdge, DerivedImport, ObsBinding, ObsRef, ObsSymbol, Observations,
};
use crate::error::Error;

use super::*;

impl SqliteStore {
    /// The symbol lane's declared facts as stable, ID-free strings, for the
    /// offline integrity oracle: open symbols, open call-graph edges, open file
    /// imports, and open routes, each keyed by file path and symbol name rather
    /// than by row UUID so two independently built stores compare equal.
    ///
    /// Communities are deliberately excluded: label propagation is a derived
    /// summary, not a declared fact. Edges are not filtered on the source
    /// symbol's validity, so an open edge left dangling on a retired symbol
    /// shows up as surplus in the live index.
    pub async fn symbol_declared_facts(&self, repo_id: Uuid) -> Result<Vec<String>, Error> {
        let rows: Vec<String> = sqlx::query_scalar(
            r#"SELECT 'symbol|' || f.path || '|' || s.kind || '|' || s.name
                      || '|' || COALESCE(s.line, '') || '|' || COALESCE(s.end_line, '')
                      || '|' || COALESCE(s.signature, '') || '|' || COALESCE(s.return_type, '')
                      || '|' || COALESCE(s.visibility, '') || '|' || s.is_async
                      || '|' || COALESCE(s.complexity, '') || '|' || COALESCE(s.decorators, '')
               FROM symbols s
               JOIN files f ON f.id = s.file_id
               WHERE f.repo_id = ?1 AND s.valid_to IS NULL
               UNION ALL
               SELECT 'edge|' || ff.path || '|' || fs.name || '|' || e.edge_type
                      || '|' || COALESCE(tf.path, '') || '|' || COALESCE(ts.name, e.to_name, '')
                      || '|' || e.resolution || '|' || printf('%.2f', e.confidence)
               FROM symbol_edges e
               JOIN symbols fs ON fs.id = e.from_id
               JOIN files ff ON ff.id = fs.file_id
               LEFT JOIN symbols ts ON ts.id = e.to_id
               LEFT JOIN files tf ON tf.id = ts.file_id
               WHERE e.repo_id = ?1 AND e.valid_to IS NULL
               UNION ALL
               SELECT 'import|' || ff.path || '|' || i.imported_name
                      || '|' || COALESCE(i.module_spec, '') || '|' || COALESCE(tf.path, '')
                      || '|' || COALESCE(ts.name, '')
               FROM file_imports i
               JOIN files ff ON ff.id = i.from_file_id
               LEFT JOIN files tf ON tf.id = i.to_file_id
               LEFT JOIN symbols ts ON ts.id = i.to_symbol_id
               WHERE i.repo_id = ?1 AND i.valid_to IS NULL
               UNION ALL
               SELECT 'route|' || COALESCE(r.method, '') || '|' || r.path
                      || '|' || COALESCE(r.framework, '') || '|' || r.file_path || ':' || r.line
                      || '|' || COALESCE(hs.name, '') || '|' || r.resolution
                      || '|' || printf('%.2f', r.confidence)
               FROM routes r
               LEFT JOIN symbols hs ON hs.id = r.handler_id
               WHERE r.repo_id = ?1 AND r.valid_to IS NULL"#,
        )
        .bind(repo_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    // -----------------------------------------------------------------------
    // Per-file observations (docs/REFACTOR.md D8)
    // -----------------------------------------------------------------------

    /// `path -> content_hash` of every current file version of the repo.
    pub async fn open_file_hashes(
        &self,
        repo_id: Uuid,
    ) -> Result<std::collections::HashMap<String, String>, Error> {
        let rows = sqlx::query(
            "SELECT path, content_hash FROM files WHERE repo_id = ? AND valid_to IS NULL",
        )
        .bind(repo_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get("path"), r.get("content_hash")))
            .collect())
    }

    /// Record a newly observed content version of a file: close the current
    /// version (with its symbols, routes) and insert the new one with
    /// everything parsed from it, in one transaction.
    pub async fn record_file_version(
        &self,
        repo_id: Uuid,
        obs: &FileObservation,
        now: &str,
    ) -> Result<(), Error> {
        let rid = repo_id.to_string();
        let mut tx = self.begin_write().await?;
        close_file_versions(&mut tx, &rid, std::slice::from_ref(&obs.path), now).await?;

        let file_id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO files (id, repo_id, path, content_hash, ingested_at, valid_from)
             VALUES (?,?,?,?,?,?)",
        )
        .bind(&file_id)
        .bind(&rid)
        .bind(&obs.path)
        .bind(&obs.content_hash)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;

        // The first symbol of a name (by position) stands for it in this file.
        let mut by_name: std::collections::HashMap<&str, (usize, String)> =
            std::collections::HashMap::new();
        for s in &obs.symbols {
            let id = Uuid::new_v4().to_string();
            let decorators = (!s.decorators.is_empty())
                .then(|| serde_json::to_string(&s.decorators).ok())
                .flatten();
            sqlx::query(
                r#"INSERT INTO symbols
                   (id, file_id, name, kind, line, end_line, signature, return_type,
                    visibility, is_async, complexity, decorators, ingested_at, valid_from)
                   VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)"#,
            )
            .bind(&id)
            .bind(&file_id)
            .bind(&s.name)
            .bind(&s.kind)
            .bind(s.start_line as i64)
            .bind(s.end_line as i64)
            .bind(&s.signature)
            .bind(&s.return_type)
            .bind(&s.visibility)
            .bind(s.is_async as i64)
            .bind(s.complexity)
            .bind(decorators)
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            let entry = by_name.entry(s.name.as_str()).or_insert((s.start_line, id.clone()));
            if s.start_line < entry.0 {
                *entry = (s.start_line, id);
            }
        }

        for (ordinal, r) in obs.refs.iter().enumerate() {
            sqlx::query(
                "INSERT INTO symbol_refs (file_id, ordinal, from_name, to_name, to_file, edge_type, recv)
                 VALUES (?,?,?,?,?,?,?)",
            )
            .bind(&file_id)
            .bind(ordinal as i64)
            .bind(&r.from_name)
            .bind(&r.to_name)
            .bind(&r.to_file)
            .bind(r.edge_type)
            .bind(&r.recv)
            .execute(&mut *tx)
            .await?;
        }
        for b in &obs.bindings {
            sqlx::query(
                "INSERT INTO symbol_bindings (file_id, scope, var, type_name) VALUES (?,?,?,?)",
            )
            .bind(&file_id)
            .bind(&b.scope)
            .bind(&b.var)
            .bind(&b.type_name)
            .execute(&mut *tx)
            .await?;
        }
        for route in &obs.routes {
            let handler_id = route
                .handler_name
                .as_deref()
                .and_then(|h| by_name.get(h))
                .map(|(_, id)| id.clone());
            let resolution = match (&route.handler_name, &handler_id) {
                (None, _) => "no-handler",
                (Some(_), Some(_)) => "handler-in-file",
                (Some(_), None) => "handler-unresolved",
            };
            sqlx::query(
                r#"INSERT INTO routes
                   (id, repo_id, file_id, method, path, framework, handler_id, file_path, line,
                    confidence, resolution, valid_from)
                   VALUES (?,?,?,?,?,?,?,?,?,?,?,?)"#,
            )
            .bind(Uuid::new_v4().to_string())
            .bind(&rid)
            .bind(&file_id)
            .bind(&route.method)
            .bind(&route.path)
            .bind(&route.framework)
            .bind(handler_id)
            .bind(&obs.path)
            .bind(route.line as i64)
            .bind(1.0_f64)
            .bind(resolution)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Close the current versions of `paths` (the files are gone or no
    /// longer indexed), with their symbols and routes.
    pub async fn retire_files(&self, repo_id: Uuid, paths: &[String], now: &str) -> Result<(), Error> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut tx = self.begin_write().await?;
        close_file_versions(&mut tx, &repo_id.to_string(), paths, now).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Everything the derived graph is computed from: the repo's current file
    /// versions and what was observed in them.
    pub async fn current_observations(&self, repo_id: Uuid) -> Result<Observations, Error> {
        let rid = repo_id.to_string();
        let files = sqlx::query("SELECT id, path FROM files WHERE repo_id = ? AND valid_to IS NULL")
            .bind(&rid)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| (r.get("id"), r.get("path")))
            .collect();
        let symbols = sqlx::query(
            r#"SELECT s.id, s.file_id, s.name, s.kind, s.line, s.end_line
               FROM symbols s JOIN files f ON f.id = s.file_id
               WHERE f.repo_id = ? AND f.valid_to IS NULL"#,
        )
        .bind(&rid)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|r| ObsSymbol {
            id: r.get("id"),
            file_id: r.get("file_id"),
            name: r.get("name"),
            kind: r.get("kind"),
            line: r.get("line"),
            end_line: r.get("end_line"),
        })
        .collect();
        let refs = sqlx::query(
            r#"SELECT r.file_id, r.from_name, r.to_name, r.to_file, r.edge_type, r.recv
               FROM symbol_refs r JOIN files f ON f.id = r.file_id
               WHERE f.repo_id = ? AND f.valid_to IS NULL
               ORDER BY r.file_id, r.ordinal"#,
        )
        .bind(&rid)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|r| ObsRef {
            file_id: r.get("file_id"),
            from_name: r.get("from_name"),
            to_name: r.get("to_name"),
            to_file: r.get("to_file"),
            edge_type: r.get("edge_type"),
            recv: r.get("recv"),
        })
        .collect();
        let bindings = sqlx::query(
            r#"SELECT b.file_id, b.scope, b.var, b.type_name
               FROM symbol_bindings b JOIN files f ON f.id = b.file_id
               WHERE f.repo_id = ? AND f.valid_to IS NULL"#,
        )
        .bind(&rid)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|r| ObsBinding {
            file_id: r.get("file_id"),
            scope: r.get("scope"),
            var: r.get("var"),
            type_name: r.get("type_name"),
        })
        .collect();
        Ok(Observations { files, symbols, refs, bindings })
    }

    /// Bring the open `symbol_edges` and `file_imports` rows in line with a
    /// fresh derivation: rows no longer derived are closed, newly derived
    /// ones inserted, unchanged ones left alone. One transaction. Returns
    /// `(closed, inserted)`.
    pub async fn reconcile_derived_graph(
        &self,
        repo_id: Uuid,
        edges: &[DerivedEdge],
        imports: &[DerivedImport],
        now: &str,
    ) -> Result<(usize, usize), Error> {
        let rid = repo_id.to_string();
        let open_edges: Vec<(String, String)> = sqlx::query(
            "SELECT id, from_id, to_id, to_name, edge_type, confidence, resolution
             FROM symbol_edges WHERE repo_id = ? AND valid_to IS NULL",
        )
        .bind(&rid)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|r| {
            let key = format!(
                "{}|{}|{}|{}|{}|{:.2}",
                r.get::<String, _>("from_id"),
                r.get::<String, _>("edge_type"),
                r.get::<Option<String>, _>("to_id").unwrap_or_default(),
                r.get::<Option<String>, _>("to_name").unwrap_or_default(),
                r.get::<String, _>("resolution"),
                r.get::<f64, _>("confidence"),
            );
            (r.get("id"), key)
        })
        .collect();
        let open_imports: Vec<(String, String)> = sqlx::query(
            "SELECT id, from_file_id, imported_name, module_spec, to_file_id, to_symbol_id
             FROM file_imports WHERE repo_id = ? AND valid_to IS NULL",
        )
        .bind(&rid)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|r| {
            let key = format!(
                "{}|{}|{}|{}|{}",
                r.get::<String, _>("from_file_id"),
                r.get::<String, _>("imported_name"),
                r.get::<Option<String>, _>("module_spec").unwrap_or_default(),
                r.get::<Option<String>, _>("to_file_id").unwrap_or_default(),
                r.get::<Option<String>, _>("to_symbol_id").unwrap_or_default(),
            );
            (r.get("id"), key)
        })
        .collect();

        let want_edges: std::collections::HashSet<String> = edges.iter().map(DerivedEdge::key).collect();
        let want_imports: std::collections::HashSet<String> =
            imports.iter().map(DerivedImport::key).collect();
        let have_edges: std::collections::HashSet<&str> =
            open_edges.iter().map(|(_, k)| k.as_str()).collect();
        let have_imports: std::collections::HashSet<&str> =
            open_imports.iter().map(|(_, k)| k.as_str()).collect();

        let mut closed = 0;
        let mut inserted = 0;
        let mut tx = self.begin_write().await?;
        for (id, key) in &open_edges {
            if !want_edges.contains(key) {
                sqlx::query("UPDATE symbol_edges SET valid_to = ? WHERE id = ?")
                    .bind(now)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                closed += 1;
            }
        }
        for (id, key) in &open_imports {
            if !want_imports.contains(key) {
                sqlx::query("UPDATE file_imports SET valid_to = ? WHERE id = ?")
                    .bind(now)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                closed += 1;
            }
        }
        for e in edges.iter().filter(|e| !have_edges.contains(e.key().as_str())) {
            sqlx::query(
                r#"INSERT INTO symbol_edges
                   (id, repo_id, from_id, to_id, to_name, edge_type, confidence, resolution, valid_from)
                   VALUES (?,?,?,?,?,?,?,?,?)"#,
            )
            .bind(Uuid::new_v4().to_string())
            .bind(&rid)
            .bind(&e.from_id)
            .bind(&e.to_id)
            .bind(&e.to_name)
            .bind(&e.edge_type)
            .bind(e.confidence)
            .bind(e.resolution)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            inserted += 1;
        }
        for i in imports.iter().filter(|i| !have_imports.contains(i.key().as_str())) {
            sqlx::query(
                r#"INSERT INTO file_imports
                   (id, repo_id, from_file_id, imported_name, module_spec, to_file_id, to_symbol_id, valid_from)
                   VALUES (?,?,?,?,?,?,?,?)"#,
            )
            .bind(Uuid::new_v4().to_string())
            .bind(&rid)
            .bind(&i.from_file_id)
            .bind(&i.imported_name)
            .bind(&i.module_spec)
            .bind(&i.to_file_id)
            .bind(&i.to_symbol_id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            inserted += 1;
        }
        tx.commit().await?;
        Ok((closed, inserted))
    }

    /// Bring the open communities in line with a fresh detection. A
    /// community's identity is its member set: one whose members are
    /// unchanged is left alone. `communities` holds `(label, member ids)`.
    pub async fn reconcile_communities(
        &self,
        repo_id: Uuid,
        communities: &[(String, Vec<String>)],
        now: &str,
    ) -> Result<(), Error> {
        let rid = repo_id.to_string();
        let rows = sqlx::query(
            r#"SELECT c.id AS id, cm.symbol_id AS symbol_id
               FROM communities c JOIN community_members cm ON cm.community_id = c.id
               WHERE c.repo_id = ? AND c.valid_to IS NULL"#,
        )
        .bind(&rid)
        .fetch_all(&self.pool)
        .await?;
        let mut open: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for r in rows {
            open.entry(r.get("id")).or_default().push(r.get("symbol_id"));
        }
        let member_key = |ids: &[String]| {
            let mut v = ids.to_vec();
            v.sort();
            v.join(",")
        };
        let open_by_key: std::collections::HashMap<String, String> = open
            .iter()
            .map(|(id, members)| (member_key(members), id.clone()))
            .collect();
        let wanted: std::collections::HashSet<String> =
            communities.iter().map(|(_, m)| member_key(m)).collect();

        let mut tx = self.begin_write().await?;
        // Communities left with no member rows are closed too.
        sqlx::query(
            "UPDATE communities SET valid_to = ?1 WHERE repo_id = ?2 AND valid_to IS NULL
               AND id NOT IN (SELECT community_id FROM community_members)",
        )
        .bind(now)
        .bind(&rid)
        .execute(&mut *tx)
        .await?;
        for (key, id) in &open_by_key {
            if !wanted.contains(key) {
                sqlx::query("UPDATE communities SET valid_to = ? WHERE id = ?")
                    .bind(now)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        for (label, members) in communities {
            if open_by_key.contains_key(&member_key(members)) {
                continue;
            }
            let id = Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO communities (id, repo_id, label, size, valid_from) VALUES (?,?,?,?,?)",
            )
            .bind(&id)
            .bind(&rid)
            .bind(label)
            .bind(members.len() as i64)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            for m in members {
                sqlx::query("INSERT INTO community_members (community_id, symbol_id) VALUES (?,?)")
                    .bind(&id)
                    .bind(m)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
}

impl SqliteStore {
    // -----------------------------------------------------------------------
    // Symbol edges (call graph)
    // -----------------------------------------------------------------------

    /// Files with a symbol that calls one defined in `file_paths` (one hop),
    /// as believed at `valid_at`. Only calls resolved with confidence 0.5 or
    /// better: an unresolved name is not a caller.
    pub async fn find_one_hop_caller_files(
        &self,
        repo_id: Uuid,
        file_paths: &[String],
        valid_at: Option<&str>,
    ) -> Result<Vec<String>, Error> {
        let at = valid_at.unwrap_or("9999-12-31T23:59:59Z");
        let paths = serde_json::to_string(file_paths).expect("strings serialize");
        Ok(sqlx::query_scalar(
            r#"SELECT DISTINCT f_caller.path
               FROM files f_callee
               JOIN symbols s_callee ON s_callee.file_id = f_callee.id
               JOIN resolved_symbol_edges se ON se.to_id = s_callee.id
               JOIN symbols s_caller ON s_caller.id = se.from_id
               JOIN files f_caller ON f_caller.id = s_caller.file_id
               WHERE f_callee.repo_id = ?1
                 AND f_callee.path IN (SELECT value FROM json_each(?2))
                 AND se.edge_type = 'calls' AND se.confidence >= 0.5
                 AND s_callee.valid_from <= ?3 AND (s_callee.valid_to IS NULL OR s_callee.valid_to > ?3)
                 AND se.valid_from <= ?3 AND (se.valid_to IS NULL OR se.valid_to > ?3)
                 AND s_caller.valid_from <= ?3 AND (s_caller.valid_to IS NULL OR s_caller.valid_to > ?3)
               ORDER BY f_caller.path"#,
        )
        .bind(repo_id.to_string())
        .bind(paths)
        .bind(at)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Return true if the repository has any symbol edges (call graph available).
    pub async fn has_symbol_edges(&self, repo_id: Uuid) -> Result<bool, Error> {
        let row = sqlx::query(
            "SELECT COUNT(*) AS count FROM symbol_edges WHERE repo_id = ? AND valid_to IS NULL LIMIT 1",
        )
        .bind(repo_id.to_string())
        .fetch_one(&self.pool)
        .await?;

        let count: i64 = row.get("count");
        Ok(count > 0)
    }

    // -----------------------------------------------------------------------
    // Routes
    // -----------------------------------------------------------------------

    pub async fn find_routes_for_repo(
        &self,
        repo_id: Uuid,
    ) -> Result<Vec<(String, Option<String>, String, Option<String>)>, Error> {
        let rows = sqlx::query(
            "SELECT file_path, method, path, framework FROM routes WHERE repo_id = ? AND valid_to IS NULL",
        )
        .bind(repo_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        let result = rows
            .into_iter()
            .map(|r| {
                let file_path: String = r.get("file_path");
                let method: Option<String> = r.get("method");
                let path: String = r.get("path");
                let framework: Option<String> = r.get("framework");
                (file_path, method, path, framework)
            })
            .collect();
        Ok(result)
    }

}

/// Close the current versions of `paths` with their symbols and routes.
async fn close_file_versions(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    repo_id: &str,
    paths: &[String],
    now: &str,
) -> Result<(), Error> {
    for path in paths {
        let Some(file_id): Option<String> = sqlx::query_scalar(
            "SELECT id FROM files WHERE repo_id = ? AND path = ? AND valid_to IS NULL",
        )
        .bind(repo_id)
        .bind(path)
        .fetch_optional(&mut **tx)
        .await?
        else {
            continue;
        };
        for sql in [
            "UPDATE symbols SET valid_to = ?1 WHERE file_id = ?2 AND valid_to IS NULL",
            "UPDATE routes SET valid_to = ?1 WHERE file_id = ?2 AND valid_to IS NULL",
            "UPDATE files SET valid_to = ?1 WHERE id = ?2",
        ] {
            sqlx::query(sql).bind(now).bind(&file_id).execute(&mut **tx).await?;
        }
    }
    Ok(())
}
