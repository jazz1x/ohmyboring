//! C-PORT-NODB1: the reads three hand-run measurement scripts (`secretary_daily.py`,
//! `uptake-by-note.py`, `uptake-verdict.py --source paged`, once `--source db`) used to make with `docker exec psql`.
//! Each is the SQL that script ran, once per backend: pg as written there, `backend=surreal` out
//! of the `claim_row` / `edge` / `document` rows. Read-only; plain rows come back and the
//! scripts do the counting.
//!
//! Seconds are `round(epoch)` on both sides, the cast `extract(epoch FROM …)::bigint` made.

use std::time::SystemTime;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::Store;
use super::vector_route::VectorRoute;
use super::vector_surreal::{SurrealClient, first_statement, texts};

/// One `handed` edge: the session, the note path, when the edge was first seen and when the note
/// was last updated (epoch seconds; `None` = the column is NULL / the note row is gone).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandedEdge {
    pub session_id: String,
    pub path: String,
    pub handed_at: Option<i64>,
    pub updated_at: Option<i64>,
}

/// Closed-claim counts of one window: every `닫힘:` claim, and those of kind `next` or `decision`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClosedClaims {
    pub total: i64,
    pub next_decision: i64,
}

/// What `uptake-by-note` reads of the graph for a set of sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UptakeEdges {
    pub handed: Vec<HandedEdge>,
    /// `(note path, epoch seconds or None)` of every `supersedes` edge onto a note.
    pub superseded: Vec<(String, Option<i64>)>,
    /// `handed` edges whose `first_seen_at` is NULL, and all `handed` edges.
    pub handed_null: i64,
    pub handed_total: i64,
}

/// Epoch microseconds → epoch seconds, rounded half up like pg's `::bigint` on a numeric.
fn secs(us: i64) -> i64 {
    (us + 500_000).div_euclid(1_000_000)
}

impl Store {
    /// Claims whose value starts `닫힘:` and whose `valid_from` is in `[lo, hi)`.
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn closed_claims(&self, lo: SystemTime, hi: SystemTime) -> Result<ClosedClaims> {
        match &self.vector_route {
            VectorRoute::Pgvector => {
                let row = self
                    .db()
                    .await?
                    .query_one(
                        "SELECT count(*), count(*) FILTER (WHERE kind IN ('next','decision')) \
                         FROM claim WHERE value LIKE '닫힘:%' AND valid_from >= $1 AND valid_from < $2;",
                        &[&lo, &hi],
                    )
                    .await
                    .context("closed claims")?;
                Ok(ClosedClaims {
                    total: row.get(0),
                    next_decision: row.get(1),
                })
            }
            VectorRoute::Surreal(client) => client.closed_claims(lo, hi).await,
        }
    }

    /// The graph rows `uptake-by-note` joins for these sessions.
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn uptake_edges(&self, session_ids: &[String]) -> Result<UptakeEdges> {
        match &self.vector_route {
            VectorRoute::Pgvector => self.uptake_edges_pg(session_ids).await,
            VectorRoute::Surreal(client) => client.uptake_edges(session_ids).await,
        }
    }

    async fn uptake_edges_pg(&self, session_ids: &[String]) -> Result<UptakeEdges> {
        let db = self.db().await?;
        let srcs: Vec<String> = session_ids.iter().map(|s| format!("session:{s}")).collect();
        let handed = db
            .query(
                "SELECT substr(e.src, 9), substr(e.dst, 5), \
                        round(extract(epoch FROM e.first_seen_at) * 1000000)::bigint, \
                        round(extract(epoch FROM d.updated_at) * 1000000)::bigint \
                 FROM edge e LEFT JOIN document d ON 'doc:' || d.source_path = e.dst \
                 WHERE e.kind = 'handed' AND e.src = ANY($1) ORDER BY 1, 2;",
                &[&srcs],
            )
            .await
            .context("handed edges")?
            .iter()
            .map(|r| HandedEdge {
                session_id: r.get(0),
                path: r.get(1),
                handed_at: r.get::<_, Option<i64>>(2).map(secs),
                updated_at: r.get::<_, Option<i64>>(3).map(secs),
            })
            .collect();
        let superseded = db
            .query(
                "SELECT substr(dst, 5), round(extract(epoch FROM first_seen_at) * 1000000)::bigint \
                 FROM edge WHERE kind = 'supersedes' AND dst LIKE 'doc:%';",
                &[],
            )
            .await
            .context("supersedes edges")?
            .iter()
            .map(|r| (r.get(0), r.get::<_, Option<i64>>(1).map(secs)))
            .collect();
        let counts = db
            .query_one(
                "SELECT count(*) FILTER (WHERE first_seen_at IS NULL), count(*) \
                 FROM edge WHERE kind = 'handed';",
                &[],
            )
            .await
            .context("handed edge counts")?;
        Ok(UptakeEdges {
            handed,
            superseded,
            handed_null: counts.get(0),
            handed_total: counts.get(1),
        })
    }
}

#[derive(Deserialize)]
struct Count {
    n: i64,
}

#[derive(Deserialize)]
struct HandedRow {
    src: String,
    dst: String,
    #[serde(default)]
    first_seen_us: Option<i64>,
}

#[derive(Deserialize)]
struct DocStamp {
    source_path: String,
    updated_us: i64,
}

#[derive(Deserialize)]
struct SupersedesRow {
    dst: String,
    #[serde(default)]
    first_seen_us: Option<i64>,
}

fn count_of(rows: &[Vec<Count>], i: usize, sql: &str) -> Result<i64> {
    let rows = rows
        .get(i)
        .with_context(|| format!("surreal reply has no statement {i} for: {sql}"))?;
    Ok(rows.first().map_or(0, |c| c.n))
}

fn micros(t: SystemTime) -> Result<i64> {
    let since = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .context("window bound before 1970")?;
    i64::try_from(since.as_micros()).context("window bound overflows micros")
}

impl SurrealClient {
    async fn closed_claims(&self, lo: SystemTime, hi: SystemTime) -> Result<ClosedClaims> {
        let (lo, hi) = (micros(lo)?, micros(hi)?);
        // The pg bounds compare timestamps; `valid_from_us` is the same instant in microseconds.
        let window = format!(
            "string::starts_with(value, '닫힘:') AND valid_from_us >= {lo} AND valid_from_us < {hi}"
        );
        let sql = format!(
            "SELECT count() AS n FROM claim_row WHERE {window} GROUP ALL;
             SELECT count() AS n FROM claim_row WHERE {window} AND kind INSIDE ['next','decision'] GROUP ALL;"
        );
        let counted = self.rows::<Count>(&sql).await?;
        Ok(ClosedClaims {
            total: count_of(&counted, 0, &sql)?,
            next_decision: count_of(&counted, 1, &sql)?,
        })
    }

    async fn uptake_edges(&self, session_ids: &[String]) -> Result<UptakeEdges> {
        let srcs: Vec<String> = session_ids.iter().map(|s| format!("session:{s}")).collect();
        let sql = format!(
            "SELECT src, dst, first_seen_us FROM edge WHERE kind = 'handed' AND src INSIDE {};",
            texts(&srcs)
        );
        let edges: Vec<HandedRow> = first_statement(&sql, self.rows::<HandedRow>(&sql).await?)?;
        let paths: Vec<String> = edges
            .iter()
            .map(|e| e.dst.strip_prefix("doc:").unwrap_or(&e.dst).to_owned())
            .collect();
        let sql = format!(
            "SELECT source_path, updated_us FROM document WHERE source_path INSIDE {};",
            texts(&paths)
        );
        let stamps: Vec<DocStamp> = first_statement(&sql, self.rows::<DocStamp>(&sql).await?)?;
        let updated: std::collections::HashMap<&str, i64> = stamps
            .iter()
            .map(|d| (d.source_path.as_str(), d.updated_us))
            .collect();
        let mut handed: Vec<HandedEdge> = edges
            .iter()
            .map(|e| {
                let path = e.dst.strip_prefix("doc:").unwrap_or(&e.dst).to_owned();
                HandedEdge {
                    session_id: e.src.strip_prefix("session:").unwrap_or(&e.src).to_owned(),
                    updated_at: updated.get(path.as_str()).copied().map(secs),
                    path,
                    handed_at: e.first_seen_us.map(secs),
                }
            })
            .collect();
        handed.sort_by(|a, b| (&a.session_id, &a.path).cmp(&(&b.session_id, &b.path)));

        let sql = "SELECT dst, first_seen_us FROM edge WHERE kind = 'supersedes' AND string::starts_with(dst, 'doc:');";
        let superseded = first_statement(sql, self.rows::<SupersedesRow>(sql).await?)?
            .into_iter()
            .map(|e| {
                (
                    e.dst.strip_prefix("doc:").unwrap_or(&e.dst).to_owned(),
                    e.first_seen_us.map(secs),
                )
            })
            .collect();

        let sql = "SELECT count() AS n FROM edge WHERE kind = 'handed' AND first_seen_us = NONE GROUP ALL;
                   SELECT count() AS n FROM edge WHERE kind = 'handed' GROUP ALL;";
        let counted = self.rows::<Count>(sql).await?;
        Ok(UptakeEdges {
            handed,
            superseded,
            handed_null: count_of(&counted, 0, sql)?,
            handed_total: count_of(&counted, 1, sql)?,
        })
    }
}
