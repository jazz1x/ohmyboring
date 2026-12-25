//! C-ENTITY3-RS: the reads and the one write `/repairs/concept-variants` is built from, once per
//! route. pg answers with SQL over `node` / `edge` / `document`; `backend=surreal` answers from
//! the copies of the same tables. Both hand back plain rows — the rule and the ranking live in
//! `crate::concept_variants`, so the two routes cannot drift apart in what they compute.

use std::collections::HashSet;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::Store;
use super::vector_route::VectorRoute;
use super::vector_surreal::{SurrealClient, first_statement, text, texts};

/// Values per `IN [...]` list: a request body over 1 MiB is refused (HTTP 413).
const IN_BATCH: usize = 500;
const EDGE_IN_BATCH: usize = 32;
const DOC_PREFIX: &str = "doc:";

impl Store {
    /// Every concept node as `(slug, label)`.
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn concept_variant_nodes(&self) -> Result<Vec<(String, String)>> {
        let rows = match &self.vector_route {
            VectorRoute::Pgvector => self.concept_variant_nodes_pg().await?,
            VectorRoute::Surreal(client) => client.concept_variant_nodes().await?,
        };
        Ok(rows
            .into_iter()
            .filter_map(|(id, label)| {
                crate::concept_variants::slug_of(&id).map(|s| (s.to_owned(), label))
            })
            .collect())
    }

    /// Distinct `(slug, source_path)` `about` pairs of the given concept slugs, for notes that
    /// exist in `document`.
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn concept_variant_about(&self, slugs: &[String]) -> Result<Vec<(String, String)>> {
        if slugs.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<String> = slugs
            .iter()
            .map(|s| format!("{}{s}", crate::concept_variants::CONCEPT_PREFIX))
            .collect();
        let rows = match &self.vector_route {
            VectorRoute::Pgvector => self.concept_variant_about_pg(&ids).await?,
            VectorRoute::Surreal(client) => client.concept_variant_about(&ids).await?,
        };
        Ok(rows
            .into_iter()
            .filter_map(|(id, path)| {
                crate::concept_variants::slug_of(&id).map(|s| (s.to_owned(), path))
            })
            .collect())
    }

    /// Blank the notes' `sha` so the next sync reads them again; the number of notes blanked.
    ///
    /// # Errors
    /// The backend's write failed.
    pub async fn concept_variant_blank_sha(&self, paths: &[String]) -> Result<u64> {
        if paths.is_empty() {
            return Ok(0);
        }
        match &self.vector_route {
            VectorRoute::Pgvector => self
                .db()
                .await?
                .execute(crate::split_subjects::BLANK_SHA_SQL, &[&paths])
                .await
                .context("blank concept-variant notes' sha"),
            VectorRoute::Surreal(client) => client.concept_variant_blank_sha(paths).await,
        }
    }

    async fn concept_variant_nodes_pg(&self) -> Result<Vec<(String, String)>> {
        let rows = self
            .db()
            .await?
            .query("SELECT id, label FROM node WHERE kind = 'concept';", &[])
            .await
            .context("concept variant nodes")?;
        Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
    }

    async fn concept_variant_about_pg(&self, ids: &[String]) -> Result<Vec<(String, String)>> {
        let rows = self
            .db()
            .await?
            .query(
                "SELECT DISTINCT e.dst, d.source_path FROM edge e
                 JOIN document d ON d.source_path = substr(e.src, 5)
                 WHERE e.kind = 'about' AND e.src LIKE 'doc:%' AND e.dst = ANY($1);",
                &[&ids],
            )
            .await
            .context("concept variant about pairs")?;
        Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
    }
}

#[derive(Deserialize)]
struct NodeRow {
    #[serde(default)]
    cid: Option<String>,
    #[serde(default)]
    label: Option<String>,
}

#[derive(Deserialize)]
struct PairRow {
    src: String,
    dst: String,
}

/// The record of an edge's source note — absent when the note is not in `document`.
const EXISTING_DOC: &str = "type::record('document', string::slice(src, 4)).cid != NONE";

fn about_statements(ids: &[String]) -> impl Iterator<Item = String> + '_ {
    ids.chunks(EDGE_IN_BATCH).map(|batch| {
        format!(
            "SELECT src, dst FROM edge
             WHERE kind = 'about' AND dst IN {} AND {EXISTING_DOC};",
            texts(batch)
        )
    })
}

impl SurrealClient {
    async fn concept_variant_nodes(&self) -> Result<Vec<(String, String)>> {
        let sql = "SELECT cid, label FROM node WHERE kind = 'concept';";
        Ok(first_statement(sql, self.rows::<NodeRow>(sql).await?)?
            .into_iter()
            .filter_map(|n| Some((n.cid?, n.label?)))
            .collect())
    }

    async fn concept_variant_about(&self, ids: &[String]) -> Result<Vec<(String, String)>> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for sql in about_statements(ids) {
            for e in first_statement(&sql, self.rows::<PairRow>(&sql).await?)? {
                if let Some(path) = e.src.strip_prefix(DOC_PREFIX) {
                    let pair = (e.dst, path.to_owned());
                    if seen.insert(pair.clone()) {
                        out.push(pair);
                    }
                }
            }
        }
        Ok(out)
    }

    async fn concept_variant_blank_sha(&self, paths: &[String]) -> Result<u64> {
        self.run("DEFINE FIELD IF NOT EXISTS via ON document TYPE option<string>;")
            .await?;
        let mut blanked = 0_u64;
        for batch in paths.chunks(IN_BATCH) {
            let literal: Vec<String> = batch.iter().map(|p| text(p)).collect();
            let sql = format!(
                "UPDATE document SET sha = '', via = 'surreal' WHERE source_path INSIDE [{}] RETURN source_path;",
                literal.join(",")
            );
            let answers = self.run(&sql).await?;
            blanked += answers
                .last()
                .and_then(|v| v.as_array())
                .map_or(0, |a| a.len() as u64);
        }
        Ok(blanked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_about_read_names_more_ids_than_the_server_takes_to_the_index() {
        let ids: Vec<String> = (0..100).map(|i| format!("concept:c{i:03}")).collect();
        let statements: Vec<String> = about_statements(&ids).collect();
        for sql in &statements {
            let named = sql.matches("concept:c").count();
            assert!(named <= 32, "{named} ids in one IN list");
        }
        let all: usize = statements
            .iter()
            .map(|s| s.matches("concept:c").count())
            .sum();
        assert_eq!(all, ids.len());
    }
}
