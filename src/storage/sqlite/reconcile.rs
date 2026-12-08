//! The one lifecycle both build lanes share: make the open rows an observation
//! covers equal what it saw, and leave every other open row alone.
//!
//! What the lanes do not share is what a row means. Cargo reports a whole
//! workspace; a Bazel capture reports the targets it was asked about. The
//! caller states the scope (which open rows this observation speaks for), so a
//! narrower or partial observation never reads as the absence of what it did
//! not look at. A row is its columns: a changed row is a closed one and an
//! inserted one, never an update.

use std::collections::{BTreeMap, BTreeSet};

use sqlx::{Row, Sqlite, Transaction};
use uuid::Uuid;

use crate::error::Error;

/// One row's values, in the order of the columns named to [`reconcile`].
pub(super) type Values = Vec<Option<String>>;

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Reconciled {
    pub opened: usize,
    pub closed: usize,
    /// Open rows the observation did not speak for, so left as they were.
    pub kept: usize,
}

/// Whose rows, and when the observation was made.
#[derive(Clone, Copy)]
pub(super) struct Observation<'a> {
    pub repo: &'a str,
    /// The build system, for the tables that carry one.
    pub system: Option<&'a str>,
    pub at: &'a str,
}

/// Close the open rows of `table` (of `repo`, and of `system` when the table
/// has that column) that `in_scope` claims and `wanted` does not contain, and
/// insert the wanted rows that are not open.
pub(super) async fn reconcile(
    tx: &mut Transaction<'_, Sqlite>,
    table: &str,
    columns: &[&str],
    obs: Observation<'_>,
    wanted: &BTreeSet<Values>,
    in_scope: impl Fn(&Values) -> bool,
) -> Result<Reconciled, Error> {
    let Observation { repo, system, at } = obs;
    let select = format!(
        "SELECT id, {} FROM {table} WHERE repo_id = ? {} AND valid_to IS NULL",
        columns.join(", "),
        if system.is_some() { "AND system = ?" } else { "" },
    );
    let mut q = sqlx::query(&select).bind(repo);
    if let Some(s) = system {
        q = q.bind(s);
    }
    let open: BTreeMap<Values, String> = q
        .fetch_all(&mut **tx)
        .await?
        .into_iter()
        .map(|r| {
            let values = columns.iter().map(|c| r.get::<Option<String>, _>(*c)).collect();
            (values, r.get("id"))
        })
        .collect();

    let mut out = Reconciled::default();
    for (values, id) in &open {
        if wanted.contains(values) {
            continue;
        }
        if in_scope(values) {
            sqlx::query(&format!("UPDATE {table} SET valid_to = ? WHERE id = ?"))
                .bind(at)
                .bind(id)
                .execute(&mut **tx)
                .await?;
            out.closed += 1;
        } else {
            out.kept += 1;
        }
    }

    let insert = format!(
        "INSERT INTO {table} (id, repo_id, {}{}, valid_from) VALUES (?, ?, {}{}?)",
        if system.is_some() { "system, " } else { "" },
        columns.join(", "),
        if system.is_some() { "?, " } else { "" },
        "?, ".repeat(columns.len()),
    );
    for values in wanted.iter().filter(|v| !open.contains_key(*v)) {
        let mut q = sqlx::query(&insert).bind(Uuid::new_v4().to_string()).bind(repo);
        if let Some(s) = system {
            q = q.bind(s);
        }
        for v in values {
            q = q.bind(v.clone());
        }
        q.bind(at).execute(&mut **tx).await?;
        out.opened += 1;
    }
    Ok(out)
}
