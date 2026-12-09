//! C-PORT-S1: the one read the `slice_history` tool is built from, once per route. pg joins
//! `claim` to `document` (a claim of a note that is gone does not count, an excluded origin is
//! hidden); `backend=surreal` reads the `claim_row` copy, whose `origin` is set exactly when the
//! note exists. Both hand back plain rows — ordering and counting live in `crate::slice_history`.

use anyhow::{Context, Result};
use serde::Deserialize;

use super::Store;
use super::vector_route::VectorRoute;
use super::vector_surreal::{SurrealClient, first_statement, micros_to_time, texts};
use crate::slice_history::{KEY_PREFIX, RUN_PREDICATE, SliceRunRow};

impl Store {
    /// Every `slice/*` `run` claim, superseded ones included, minus the excluded origins.
    /// Unordered.
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn slice_run_rows(&self, exclude_origins: &[String]) -> Result<Vec<SliceRunRow>> {
        match &self.vector_route {
            VectorRoute::Pgvector => self.slice_run_rows_pg(exclude_origins).await,
            VectorRoute::Surreal(client) => client.slice_run_rows(exclude_origins).await,
        }
    }

    async fn slice_run_rows_pg(&self, exclude_origins: &[String]) -> Result<Vec<SliceRunRow>> {
        let rows = self
            .db()
            .await?
            .query(
                "SELECT c.subject, c.value, c.valid_from, c.superseded_at IS NOT NULL, c.source_path
                 FROM claim c JOIN document d ON d.source_path = c.source_path
                 WHERE c.predicate = $1 AND starts_with(c.subject, $2)
                   AND NOT (d.origin = ANY($3));",
                &[&RUN_PREDICATE, &KEY_PREFIX, &exclude_origins],
            )
            .await
            .context("slice run rows")?;
        Ok(rows
            .iter()
            .map(|r| SliceRunRow {
                subject: r.get(0),
                value: r.get(1),
                valid_from: r.get(2),
                superseded: r.get(3),
                source_path: r.get(4),
            })
            .collect())
    }
}

#[derive(Deserialize)]
struct RunRow {
    subject: String,
    value: String,
    valid_from_us: i64,
    #[serde(default)]
    superseded_us: Option<i64>,
    source_path: String,
}

impl SurrealClient {
    async fn slice_run_rows(&self, exclude_origins: &[String]) -> Result<Vec<SliceRunRow>> {
        let sql = format!(
            "SELECT subject, value, valid_from_us, superseded_us, source_path FROM claim_row
             WHERE predicate = '{RUN_PREDICATE}' AND string::starts_with(subject, '{KEY_PREFIX}')
               AND origin != NONE AND !(origin IN {});",
            texts(exclude_origins)
        );
        first_statement(&sql, self.rows::<RunRow>(&sql).await?)?
            .into_iter()
            .map(|r| {
                Ok(SliceRunRow {
                    subject: r.subject,
                    value: r.value,
                    valid_from: micros_to_time(r.valid_from_us, "claim_row valid_from_us")?,
                    superseded: r.superseded_us.is_some(),
                    source_path: r.source_path,
                })
            })
            .collect()
    }
}
