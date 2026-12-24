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
use super::vector_surreal::{
    SurrealClient, first_statement, floats, index_batches, micros_to_time, text, texts,
};

/// Values per `IN [...]` list: a request body over 1 MiB is refused (HTTP 413).
const IN_BATCH: usize = 500;
const DOC_PREFIX: &str = "doc:";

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

/// What `entity_note_vector` found.
#[derive(Debug, Clone, PartialEq)]
pub enum NoteVector {
    Hidden,
    /// The note exists but has no embedded chunk.
    Bare,
    Mean(Vec<f32>),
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

    /// The labels of the named concept nodes, by id; an id with no node is absent. Reads the ids
    /// asked for, never the node table.
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn entity_concept_labels(&self, ids: &[String]) -> Result<HashMap<String, String>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        match &self.vector_route {
            VectorRoute::Pgvector => self.entity_concept_labels_pg(ids).await,
            VectorRoute::Surreal(client) => client.entity_concept_labels(ids).await,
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

    /// Distinct `(source_path, concept id)` `about` pairs of the given notes that exist and are
    /// not of an excluded origin.
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn entity_about_pairs(
        &self,
        paths: &[String],
        exclude_origins: &[String],
    ) -> Result<Vec<(String, String)>> {
        match &self.vector_route {
            VectorRoute::Pgvector => self.entity_about_pairs_pg(paths, exclude_origins).await,
            VectorRoute::Surreal(client) => client.entity_about_pairs(paths, exclude_origins).await,
        }
    }

    /// The note's mean chunk embedding. A note that does not exist, or is of an excluded origin,
    /// is `Hidden` — the two look the same to the caller.
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn entity_note_vector(
        &self,
        path: &str,
        exclude_origins: &[String],
    ) -> Result<NoteVector> {
        match &self.vector_route {
            VectorRoute::Pgvector => self.entity_note_vector_pg(path, exclude_origins).await,
            VectorRoute::Surreal(client) => client.entity_note_vector(path, exclude_origins).await,
        }
    }

    /// Cosine between `note` and each group's centroid — the mean of the mean chunk embeddings of
    /// the group's notes — computed inside the store, so only one score per group comes back. A
    /// group none of whose notes has an embedded chunk is absent. The caller bounds the groups.
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn entity_centroid_scores(
        &self,
        note: &[f32],
        groups: &[(String, Vec<String>)],
    ) -> Result<Vec<(String, f64)>> {
        match &self.vector_route {
            VectorRoute::Pgvector => self.entity_centroid_scores_pg(note, groups).await,
            VectorRoute::Surreal(client) => client.entity_centroid_scores(note, groups).await,
        }
    }

    async fn entity_concept_labels_pg(&self, ids: &[String]) -> Result<HashMap<String, String>> {
        let rows = self
            .db()
            .await?
            .query(
                "SELECT id, label FROM node WHERE kind = 'concept' AND id = ANY($1);",
                &[&ids],
            )
            .await
            .context("entity concept labels")?;
        Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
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
                   AND COALESCE(d.origin, '') <> ALL($2);",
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
        paths: &[String],
        exclude_origins: &[String],
    ) -> Result<Vec<(String, String)>> {
        let rows = self
            .db()
            .await?
            .query(
                "SELECT DISTINCT d.source_path, e.dst FROM edge e
                 JOIN document d ON d.source_path = substr(e.src, 5)
                 WHERE e.kind = 'about' AND e.src LIKE 'doc:%' AND e.dst LIKE 'concept:%'
                   AND COALESCE(d.origin, '') <> ALL($1) AND d.source_path = ANY($2);",
                &[&exclude_origins, &paths],
            )
            .await
            .context("entity about pairs")?;
        Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
    }

    async fn entity_note_vector_pg(
        &self,
        path: &str,
        exclude_origins: &[String],
    ) -> Result<NoteVector> {
        let rows = self
            .db()
            .await?
            .query(
                "SELECT avg(c.embedding) FROM document d
                 LEFT JOIN chunk c ON c.source_path = d.source_path AND c.embedding IS NOT NULL
                 WHERE d.source_path = $1 AND COALESCE(d.origin, '') <> ALL($2) GROUP BY d.source_path;",
                &[&path, &exclude_origins],
            )
            .await
            .context("entity note vector")?;
        Ok(match rows.first() {
            None => NoteVector::Hidden,
            Some(row) => row
                .get::<_, Option<Vector>>(0)
                .map_or(NoteVector::Bare, |v| NoteVector::Mean(v.to_vec())),
        })
    }

    async fn entity_centroid_scores_pg(
        &self,
        note: &[f32],
        groups: &[(String, Vec<String>)],
    ) -> Result<Vec<(String, f64)>> {
        let (concepts, paths): (Vec<&str>, Vec<&str>) = groups
            .iter()
            .flat_map(|(c, ps)| ps.iter().map(move |p| (c.as_str(), p.as_str())))
            .unzip();
        let rows = self
            .db()
            .await?
            .query(
                "SELECT g.concept, 1 - (avg(dm.v) <=> $1)
                 FROM unnest($2::text[], $3::text[]) AS g(concept, path)
                 JOIN (SELECT source_path, avg(embedding) AS v FROM chunk
                       WHERE source_path = ANY($3::text[]) AND embedding IS NOT NULL
                       GROUP BY source_path) dm ON dm.source_path = g.path
                 GROUP BY g.concept;",
                &[&Vector::from(note.to_vec()), &concepts, &paths],
            )
            .await
            .context("entity centroid scores")?;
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
struct DocRow {
    #[serde(default)]
    source_path: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    updated_us: Option<i64>,
    #[serde(default)]
    origin: Option<String>,
}

#[derive(Deserialize)]
struct PairRow {
    #[serde(default)]
    cid: String,
    src: String,
    dst: String,
}

impl SurrealClient {
    async fn entity_concept_nodes(&self) -> Result<Vec<ConceptNode>> {
        let sql = "SELECT cid, label FROM node WHERE kind = 'concept';";
        Ok(first_statement(sql, self.rows::<NodeRow>(sql).await?)?
            .into_iter()
            .filter_map(|n| {
                Some(ConceptNode {
                    id: n.cid?,
                    label: n.label?,
                })
            })
            .collect())
    }

    /// `node` has no index on `kind` or `cid`; its record id is the node id, so ask by id.
    async fn entity_concept_labels(&self, ids: &[String]) -> Result<HashMap<String, String>> {
        let mut labels = HashMap::new();
        for batch in ids.chunks(IN_BATCH) {
            let records: Vec<String> = batch
                .iter()
                .map(|id| format!("type::record('node', {})", text(id)))
                .collect();
            let sql = format!(
                "SELECT cid, label FROM [{}] WHERE kind = 'concept';",
                records.join(",")
            );
            for n in first_statement(&sql, self.rows::<NodeRow>(&sql).await?)? {
                if let (Some(id), Some(label)) = (n.cid, n.label) {
                    labels.insert(id, label);
                }
            }
        }
        Ok(labels)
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
            // `document` has no `source_path` index; its record id is the path, so ask by id
            let records: Vec<String> = batch
                .iter()
                .map(|p| format!("type::record('document', {})", text(p)))
                .collect();
            let sql = format!(
                "SELECT source_path, title, updated_us, origin FROM [{}];",
                records.join(",")
            );
            for d in first_statement(&sql, self.rows::<DocRow>(&sql).await?)? {
                let (Some(source_path), Some(updated_us)) = (d.source_path, d.updated_us) else {
                    continue;
                };
                if exclude_origins.contains(&d.origin.unwrap_or_default()) {
                    continue;
                }
                out.push(EntityDoc {
                    updated_at: micros_to_time(updated_us, "document updated_us")?,
                    source_path,
                    title: d.title,
                });
            }
        }
        Ok(out)
    }

    async fn entity_about_pairs(
        &self,
        paths: &[String],
        exclude_origins: &[String],
    ) -> Result<Vec<(String, String)>> {
        let mut rows: Vec<PairRow> = self
            .rows_in_requests::<PairRow>(&about_pair_reads(paths, exclude_origins))
            .await?
            .into_iter()
            .flatten()
            .collect();
        rows.sort_by(|a, b| a.cid.cmp(&b.cid));
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for e in rows {
            if let Some(path) = e.src.strip_prefix(DOC_PREFIX) {
                let pair = (path.to_owned(), e.dst);
                if seen.insert(pair.clone()) {
                    out.push(pair);
                }
            }
        }
        Ok(out)
    }

    async fn entity_note_vector(
        &self,
        path: &str,
        exclude_origins: &[String],
    ) -> Result<NoteVector> {
        let sql = format!(
            "SELECT VALUE origin FROM [type::record('document', {})];",
            text(path)
        );
        let origins = first_statement(&sql, self.rows::<String>(&sql).await?)?;
        if origins.iter().all(|o| exclude_origins.contains(o)) {
            return Ok(NoteVector::Hidden);
        }
        let sql = format!(
            "SELECT VALUE embedding FROM chunk WHERE source_path = {} AND embedding != NONE;",
            text(path)
        );
        let chunks = first_statement(&sql, self.rows::<Vec<f32>>(&sql).await?)?;
        let Some(first) = chunks.first() else {
            return Ok(NoteVector::Bare);
        };
        let dim = first.len();
        let mut sum = vec![0.0_f32; dim];
        let mut used = 0_usize;
        for chunk in chunks.iter().filter(|c| c.len() == dim) {
            for (s, v) in sum.iter_mut().zip(chunk) {
                *s += v;
            }
            used += 1;
        }
        #[allow(clippy::cast_precision_loss)]
        let used = used as f32;
        for s in &mut sum {
            *s /= used;
        }
        Ok(NoteVector::Mean(sum))
    }

    async fn entity_centroid_scores(
        &self,
        note: &[f32],
        groups: &[(String, Vec<String>)],
    ) -> Result<Vec<(String, f64)>> {
        // A group's centroid direction is the sum of its notes' mean embeddings (each chunk
        // weighted 1 / the note's chunk count); cosine does not care about the scale.
        let literal: Vec<String> = groups
            .iter()
            .map(|(id, docs)| format!("{{id: {}, docs: {}}}", text(id), texts(docs)))
            .collect();
        let sql = format!(
            "LET $q = {q};
             RETURN [{groups}].map(|$g| {{
               LET $rows = (SELECT source_path, embedding FROM chunk WHERE source_path IN $g.docs AND embedding != NONE);
               LET $n = object::from_entries((SELECT source_path, count() AS n FROM chunk
                 WHERE source_path IN $g.docs AND embedding != NONE GROUP BY source_path).map(|$r| [$r.source_path, $r.n]));
               LET $sum = array::reduce(
                 $rows.map(|$r| vector::scale($r.embedding, 1.0 / $n[$r.source_path])),
                 |$a, $b| vector::add($a, $b));
               RETURN {{ id: $g.id, score: IF $sum = NONE {{ NONE }} ELSE {{
                 vector::similarity::cosine($sum, $q) }} }};
             }});",
            q = floats(note),
            groups = literal.join(",")
        );
        let last = self
            .run(&sql)
            .await?
            .pop()
            .context("surreal answered no statement to the centroid scores")?;
        let rows: Vec<ScoreRow> =
            serde_json::from_value(last).context("surreal centroid scores shape")?;
        Ok(rows
            .into_iter()
            .filter_map(|r| r.score.map(|s| (r.id, s)))
            .collect())
    }
}

pub(super) fn about_pair_reads(paths: &[String], exclude_origins: &[String]) -> Vec<String> {
    let hidden = texts(exclude_origins);
    index_batches(paths)
        .iter()
        .map(|batch| {
            let srcs: Vec<String> = batch.iter().map(|p| format!("{DOC_PREFIX}{p}")).collect();
            format!(
                "SELECT cid, src, dst FROM edge
                 WHERE kind = 'about' AND string::starts_with(dst, 'concept:') AND src IN {}
                   AND {EXISTING_DOC} AND !({EXISTING_ORIGIN} IN {hidden});",
                texts(&srcs)
            )
        })
        .collect()
}

/// The record of an edge's source note — absent when the note is not in `document`.
const EXISTING_DOC: &str = "type::record('document', string::slice(src, 4)).cid != NONE";
const EXISTING_ORIGIN: &str = "(type::record('document', string::slice(src, 4)).origin ?? '')";

#[derive(Deserialize)]
struct ScoreRow {
    id: String,
    #[serde(default)]
    score: Option<f64>,
}
