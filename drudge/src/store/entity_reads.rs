//! C-ENTITY-RS: the four graph reads the `entity` tool is built from, once per route. pg answers
//! with SQL over `document` / `edge` / `node` / `chunk`; `backend=surreal` answers from the copies
//! of the same tables. Both hand back plain rows — the ranking and counting live in
//! `crate::entity`, so the two routes cannot drift apart in what they compute.

use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use anyhow::{Context, Result};
use pgvector::Vector;
use serde::Deserialize;

use super::Store;
use super::vector_route::VectorRoute;
use super::vector_surreal::{SurrealClient, first_statement, micros_to_time, texts};

/// Values per `IN [...]` list: a request body over 1 MiB is refused (HTTP 413).
const IN_BATCH: usize = 500;
/// Notes per chunk-embedding read on Surreal (a chunk is ~11 KB of JSON).
const EMBED_BATCH: usize = 100;
const DOC_PREFIX: &str = "doc:";
const CONCEPT_PREFIX: &str = "concept:";

/// One note linked to a concept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityDoc {
    pub source_path: String,
    pub title: Option<String>,
    pub updated_at: SystemTime,
}

/// A `concept:<slug>` graph node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConceptNode {
    pub id: String,
    pub label: String,
}

impl Store {
    /// Every concept node.
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn entity_concept_nodes(&self) -> Result<Vec<ConceptNode>> {
        match &self.vector_route {
            VectorRoute::Pgvector => self.entity_concept_nodes_pg().await,
            VectorRoute::Surreal(client) => client.entity_concept_nodes().await,
        }
    }

    /// Distinct notes with an `about` edge to `concept_id`, minus the excluded origins.
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn entity_docs_about(
        &self,
        concept_id: &str,
        exclude_origins: &[String],
    ) -> Result<Vec<EntityDoc>> {
        match &self.vector_route {
            VectorRoute::Pgvector => self.entity_docs_about_pg(concept_id, exclude_origins).await,
            VectorRoute::Surreal(client) => {
                client.entity_docs_about(concept_id, exclude_origins).await
            }
        }
    }

    /// Distinct `(source_path, concept id)` `about` pairs, minus the excluded origins. `paths`
    /// narrows to those notes; `None` reads every note.
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn entity_about_pairs(
        &self,
        paths: Option<&[String]>,
        exclude_origins: &[String],
    ) -> Result<Vec<(String, String)>> {
        match &self.vector_route {
            VectorRoute::Pgvector => self.entity_about_pairs_pg(paths, exclude_origins).await,
            VectorRoute::Surreal(client) => client.entity_about_pairs(paths, exclude_origins).await,
        }
    }

    /// Per-note mean of its chunk embeddings; a note with no embedded chunk is absent.
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn entity_doc_means(&self, paths: &[String]) -> Result<HashMap<String, Vec<f32>>> {
        match &self.vector_route {
            VectorRoute::Pgvector => self.entity_doc_means_pg(paths).await,
            VectorRoute::Surreal(client) => client.entity_doc_means(paths).await,
        }
    }

    async fn entity_concept_nodes_pg(&self) -> Result<Vec<ConceptNode>> {
        let rows = self
            .db()
            .await?
            .query("SELECT id, label FROM node WHERE kind = 'concept';", &[])
            .await
            .context("entity concept nodes")?;
        Ok(rows
            .iter()
            .map(|r| ConceptNode {
                id: r.get(0),
                label: r.get(1),
            })
            .collect())
    }

    async fn entity_docs_about_pg(
        &self,
        concept_id: &str,
        exclude_origins: &[String],
    ) -> Result<Vec<EntityDoc>> {
        let rows = self
            .db()
            .await?
            .query(
                "SELECT DISTINCT d.source_path, d.title, d.updated_at FROM edge e
                 JOIN document d ON d.source_path = substr(e.src, 5)
                 WHERE e.dst = $1 AND e.kind = 'about' AND e.src LIKE 'doc:%'
                   AND NOT (d.origin = ANY($2));",
                &[&concept_id, &exclude_origins],
            )
            .await
            .context("entity docs about")?;
        Ok(rows
            .iter()
            .map(|r| EntityDoc {
                source_path: r.get(0),
                title: r.get(1),
                updated_at: r.get(2),
            })
            .collect())
    }

    async fn entity_about_pairs_pg(
        &self,
        paths: Option<&[String]>,
        exclude_origins: &[String],
    ) -> Result<Vec<(String, String)>> {
        let sql = "SELECT DISTINCT d.source_path, e.dst FROM edge e
                   JOIN document d ON d.source_path = substr(e.src, 5)
                   WHERE e.kind = 'about' AND e.src LIKE 'doc:%' AND e.dst LIKE 'concept:%'
                     AND NOT (d.origin = ANY($1))";
        let db = self.db().await?;
        let rows = match paths {
            None => db.query(&format!("{sql};"), &[&exclude_origins]).await,
            Some(paths) => {
                db.query(
                    &format!("{sql} AND d.source_path = ANY($2);"),
                    &[&exclude_origins, &paths],
                )
                .await
            }
        }
        .context("entity about pairs")?;
        Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
    }

    async fn entity_doc_means_pg(&self, paths: &[String]) -> Result<HashMap<String, Vec<f32>>> {
        let rows = self
            .db()
            .await?
            .query(
                "SELECT source_path, avg(embedding) FROM chunk
                 WHERE source_path = ANY($1) AND embedding IS NOT NULL GROUP BY source_path;",
                &[&paths],
            )
            .await
            .context("entity doc means")?;
        Ok(rows
            .iter()
            .map(|r| (r.get::<_, String>(0), r.get::<_, Vector>(1).to_vec()))
            .collect())
    }
}

#[derive(Deserialize)]
struct NodeRow {
    cid: String,
    label: String,
}

#[derive(Deserialize)]
struct DocRow {
    source_path: String,
    #[serde(default)]
    title: Option<String>,
    updated_us: i64,
}

#[derive(Deserialize)]
struct PairRow {
    src: String,
    dst: String,
}

#[derive(Deserialize)]
struct ChunkVec {
    source_path: String,
    embedding: Vec<f32>,
}

impl SurrealClient {
    async fn entity_concept_nodes(&self) -> Result<Vec<ConceptNode>> {
        let sql = "SELECT cid, label FROM node WHERE kind = 'concept';";
        Ok(first_statement(sql, self.rows::<NodeRow>(sql).await?)?
            .into_iter()
            .map(|n| ConceptNode {
                id: n.cid,
                label: n.label,
            })
            .collect())
    }

    async fn entity_docs_about(
        &self,
        concept_id: &str,
        exclude_origins: &[String],
    ) -> Result<Vec<EntityDoc>> {
        let sql = format!(
            "SELECT src, dst FROM edge WHERE dst IN {} AND kind = 'about';",
            texts(&[concept_id.to_owned()])
        );
        let mut paths: Vec<String> = first_statement(&sql, self.rows::<PairRow>(&sql).await?)?
            .into_iter()
            .filter_map(|e| e.src.strip_prefix(DOC_PREFIX).map(str::to_owned))
            .collect();
        paths.sort();
        paths.dedup();
        let mut out = Vec::new();
        for batch in paths.chunks(IN_BATCH) {
            let sql = format!(
                "SELECT source_path, title, updated_us FROM document
                 WHERE source_path IN {} AND !(origin IN {});",
                texts(batch),
                texts(exclude_origins)
            );
            for d in first_statement(&sql, self.rows::<DocRow>(&sql).await?)? {
                out.push(EntityDoc {
                    updated_at: micros_to_time(d.updated_us, "document updated_us")?,
                    source_path: d.source_path,
                    title: d.title,
                });
            }
        }
        Ok(out)
    }

    async fn excluded_paths(&self, exclude_origins: &[String]) -> Result<HashSet<String>> {
        if exclude_origins.is_empty() {
            return Ok(HashSet::new());
        }
        let sql = format!(
            "SELECT VALUE source_path FROM document WHERE origin IN {};",
            texts(exclude_origins)
        );
        Ok(first_statement(&sql, self.rows::<String>(&sql).await?)?
            .into_iter()
            .collect())
    }

    async fn entity_about_pairs(
        &self,
        paths: Option<&[String]>,
        exclude_origins: &[String],
    ) -> Result<Vec<(String, String)>> {
        let excluded = self.excluded_paths(exclude_origins).await?;
        let base = "kind = 'about' AND string::starts_with(dst, 'concept:')";
        let mut edges: Vec<PairRow> = Vec::new();
        match paths {
            None => {
                let sql = format!("SELECT src, dst FROM edge WHERE {base};");
                edges = first_statement(&sql, self.rows::<PairRow>(&sql).await?)?;
            }
            Some(paths) => {
                let srcs: Vec<String> = paths.iter().map(|p| format!("{DOC_PREFIX}{p}")).collect();
                for batch in srcs.chunks(IN_BATCH) {
                    let sql = format!(
                        "SELECT src, dst FROM edge WHERE {base} AND src IN {};",
                        texts(batch)
                    );
                    edges.extend(first_statement(&sql, self.rows::<PairRow>(&sql).await?)?);
                }
            }
        }
        let mut seen = HashSet::new();
        Ok(edges
            .into_iter()
            .filter(|e| e.dst.starts_with(CONCEPT_PREFIX))
            .filter_map(|e| {
                let path = e.src.strip_prefix(DOC_PREFIX)?.to_owned();
                (!excluded.contains(&path)).then_some((path, e.dst))
            })
            .filter(|pair| seen.insert(pair.clone()))
            .collect())
    }

    async fn entity_doc_means(&self, paths: &[String]) -> Result<HashMap<String, Vec<f32>>> {
        let mut sums: HashMap<String, (Vec<f32>, usize)> = HashMap::new();
        for batch in paths.chunks(EMBED_BATCH) {
            let sql = format!(
                "SELECT source_path, embedding FROM chunk WHERE source_path IN {};",
                texts(batch)
            );
            for c in first_statement(&sql, self.rows::<ChunkVec>(&sql).await?)? {
                let (sum, n) = sums
                    .entry(c.source_path)
                    .or_insert_with(|| (vec![0.0; c.embedding.len()], 0));
                if sum.len() == c.embedding.len() {
                    for (s, v) in sum.iter_mut().zip(&c.embedding) {
                        *s += v;
                    }
                    *n += 1;
                }
            }
        }
        Ok(sums
            .into_iter()
            .filter(|(_, (_, n))| *n > 0)
            .map(|(path, (mut sum, n))| {
                #[allow(clippy::cast_precision_loss)]
                let n = n as f32;
                for s in &mut sum {
                    *s /= n;
                }
                (path, sum)
            })
            .collect())
    }
}
