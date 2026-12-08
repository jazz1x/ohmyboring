//! C-ENTITY-RS: the `entity` tool — look a concept up by name (`find`) or list the established
//! concepts closest to one note (`propose`). Deterministic, no LLM: `propose` only ranks, the
//! calling agent picks. Both modes read through `Store`, so the pg and Surreal routes run the same
//! counting and ranking over the rows each hands back.

use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use serde_json::{Value, json};

use crate::ingest::slugify;
use crate::store::{ConceptNode, EntityDoc, Store};

pub const DEFAULT_LIMIT: usize = 10;
pub const MAX_LIMIT: usize = 50;
/// Near-name suggestions on a miss.
const SUGGESTIONS: usize = 5;
/// Co-occurring concepts returned by `find`.
const CO_OCCURRING: usize = 8;
/// Candidates returned by `propose`.
pub const CANDIDATES: usize = 10;
/// A concept is "established" once this many notes use it.
const ESTABLISHED_MIN_NOTES: usize = 2;
const CONCEPT_PREFIX: &str = "concept:";

#[derive(Debug, thiserror::Error)]
pub enum EntityError {
    /// The caller's arguments cannot name anything.
    #[error("{0}")]
    BadInput(String),
    #[error("{0:#}")]
    Store(#[from] anyhow::Error),
}

/// What the caller asked for — exactly one of the two.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    Find(String),
    Propose(String),
}

/// Parse the tool arguments once at the boundary.
///
/// # Errors
/// Neither or both of `name` / `source_path`, a blank value, or a name with no `[a-z0-9]`.
pub fn parse_ask(name: Option<&str>, source_path: Option<&str>) -> Result<Ask, EntityError> {
    let name = name.map(str::trim);
    let source_path = source_path.map(str::trim);
    match (name, source_path) {
        (Some(_), Some(_)) | (None, None) => Err(EntityError::BadInput(
            "pass exactly one of `name` or `source_path`".to_owned(),
        )),
        (Some(n), None) if slugify(n).is_empty() => Err(EntityError::BadInput(
            "`name` has no [a-z0-9] characters to match".to_owned(),
        )),
        (Some(n), None) => Ok(Ask::Find(n.to_owned())),
        (None, Some("")) => Err(EntityError::BadInput(
            "`source_path` must be non-empty".to_owned(),
        )),
        (None, Some(p)) => Ok(Ask::Propose(p.to_owned())),
    }
}

#[must_use]
pub fn clamp_limit(limit: Option<u64>) -> usize {
    limit
        .and_then(|n| usize::try_from(n).ok())
        .map_or(DEFAULT_LIMIT, |n| n.clamp(1, MAX_LIMIT))
}

/// Run one ask against the store the process runs on.
///
/// # Errors
/// Bad input, or the store's read failed.
pub async fn answer(
    store: &Store,
    ask: &Ask,
    limit: usize,
    exclude_origins: &[String],
) -> Result<Value, EntityError> {
    match ask {
        Ask::Find(name) => find(store, name, limit, exclude_origins).await,
        Ask::Propose(path) => propose(store, path, exclude_origins).await,
    }
}

fn slug_of(id: &str) -> &str {
    id.strip_prefix(CONCEPT_PREFIX).unwrap_or(id)
}

fn rfc3339(t: SystemTime) -> String {
    let datetime: chrono::DateTime<chrono::Utc> = t.into();
    datetime.to_rfc3339()
}

/// Newest first; ties by path so the order is one way.
fn newest_first(mut docs: Vec<EntityDoc>) -> Vec<EntityDoc> {
    docs.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.source_path.cmp(&b.source_path))
    });
    docs
}

/// Other concepts on the same notes, most shared notes first (ties by id).
fn co_occurring(pairs: &[(String, String)], own_id: &str) -> Vec<(String, usize)> {
    let mut notes: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (path, concept) in pairs {
        if concept != own_id {
            notes.entry(concept).or_default().insert(path);
        }
    }
    let mut counted: Vec<(String, usize)> = notes
        .into_iter()
        .map(|(id, set)| (id.to_owned(), set.len()))
        .collect();
    counted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    counted
}

/// Near names for a miss: slug starts with the query, then the query starts with the slug, then
/// contains it. Shorter names first inside a grade.
fn near_names<'a>(slug: &str, nodes: &'a [ConceptNode]) -> Vec<&'a ConceptNode> {
    let mut graded: Vec<(u8, &ConceptNode)> = nodes
        .iter()
        .filter_map(|n| {
            let other = slug_of(&n.id);
            if other == slug {
                None
            } else if other.starts_with(slug) {
                Some((0, n))
            } else if other.len() >= 2 && slug.starts_with(other) {
                Some((1, n))
            } else if other.contains(slug) {
                Some((2, n))
            } else {
                None
            }
        })
        .collect();
    graded.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.id.len().cmp(&b.1.id.len()))
            .then_with(|| a.1.id.cmp(&b.1.id))
    });
    graded.into_iter().take(SUGGESTIONS).map(|g| g.1).collect()
}

async fn find(
    store: &Store,
    name: &str,
    limit: usize,
    exclude_origins: &[String],
) -> Result<Value, EntityError> {
    let slug = slugify(name);
    let id = format!("{CONCEPT_PREFIX}{slug}");
    let nodes = store.entity_concept_nodes().await?;
    let Some(node) = nodes.iter().find(|n| n.id == id) else {
        let mut near = Vec::new();
        for n in near_names(&slug, &nodes) {
            let count = store.entity_docs_about(&n.id, exclude_origins).await?.len();
            near.push(
                json!({"id": n.id, "slug": slug_of(&n.id), "label": n.label, "note_count": count}),
            );
        }
        return Ok(json!({
            "query": name, "slug": slug, "found": false, "near": near, "limit_applied": limit,
        }));
    };
    let docs = store.entity_docs_about(&id, exclude_origins).await?;
    let paths: Vec<String> = docs.iter().map(|d| d.source_path.clone()).collect();
    let pairs = if paths.is_empty() {
        Vec::new()
    } else {
        store
            .entity_about_pairs(Some(&paths), exclude_origins)
            .await?
    };
    let labels: HashMap<&str, &str> = nodes
        .iter()
        .map(|n| (n.id.as_str(), n.label.as_str()))
        .collect();
    let co: Vec<Value> = co_occurring(&pairs, &id)
        .into_iter()
        .take(CO_OCCURRING)
        .map(|(cid, shared)| {
            json!({
                "id": cid, "slug": slug_of(&cid), "label": labels.get(cid.as_str()),
                "shared_notes": shared,
            })
        })
        .collect();
    let note_count = docs.len();
    let recent: Vec<Value> = newest_first(docs)
        .into_iter()
        .take(limit)
        .map(|d| json!({"source_path": d.source_path, "title": d.title, "updated_at": rfc3339(d.updated_at)}))
        .collect();
    Ok(json!({
        "query": name, "slug": slug, "found": true, "id": id, "label": node.label,
        "note_count": note_count, "recent_notes": recent, "co_occurring": co,
        "limit_applied": limit,
    }))
}

fn cosine(a: &[f32], b: &[f32]) -> Option<f64> {
    if a.len() != b.len() || a.is_empty() {
        return None;
    }
    let (mut dot, mut na, mut nb) = (0.0_f64, 0.0_f64, 0.0_f64);
    for (x, y) in a.iter().zip(b) {
        let (x, y) = (f64::from(*x), f64::from(*y));
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = na.sqrt() * nb.sqrt();
    (denom > 0.0).then(|| dot / denom)
}

fn mean(vectors: &[&Vec<f32>]) -> Option<Vec<f32>> {
    let first = vectors.first()?;
    let dim = first.len();
    let mut sum = vec![0.0_f32; dim];
    let mut used = 0_usize;
    for v in vectors.iter().filter(|v| v.len() == dim) {
        sum.iter_mut().zip(v.iter()).for_each(|(s, x)| *s += x);
        used += 1;
    }
    #[allow(clippy::cast_precision_loss)]
    let used = used as f32;
    for s in &mut sum {
        *s /= used;
    }
    Some(sum)
}

/// One ranked candidate.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub id: String,
    pub notes: usize,
    pub score: f64,
}

/// Established concepts (>= 2 notes) the note is not on yet, ranked by cosine between the note's
/// mean chunk embedding and the concept's centroid — the mean of its notes' mean embeddings.
/// Best first; ties by id.
#[must_use]
pub fn rank_candidates(
    note: &str,
    note_vec: &[f32],
    pairs: &[(String, String)],
    means: &HashMap<String, Vec<f32>>,
) -> (usize, Vec<Candidate>) {
    let mut by_concept: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (path, concept) in pairs {
        by_concept.entry(concept).or_default().insert(path);
    }
    let own: HashSet<&str> = by_concept
        .iter()
        .filter(|(_, set)| set.contains(note))
        .map(|(c, _)| *c)
        .collect();
    let established: Vec<(&str, &HashSet<&str>)> = by_concept
        .iter()
        .filter(|(_, set)| set.len() >= ESTABLISHED_MIN_NOTES)
        .map(|(c, set)| (*c, set))
        .collect();
    let mut ranked: Vec<Candidate> = established
        .iter()
        .filter(|(c, _)| !own.contains(c))
        .filter_map(|(c, set)| {
            let vecs: Vec<&Vec<f32>> = set.iter().filter_map(|p| means.get(*p)).collect();
            let centroid = mean(&vecs)?;
            Some(Candidate {
                id: (*c).to_owned(),
                notes: set.len(),
                score: cosine(note_vec, &centroid)?,
            })
        })
        .collect();
    ranked.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
    ranked.truncate(CANDIDATES);
    (established.len(), ranked)
}

async fn propose(
    store: &Store,
    source_path: &str,
    exclude_origins: &[String],
) -> Result<Value, EntityError> {
    if store.get_doc_sha(source_path).await?.is_none() {
        return Err(EntityError::BadInput(format!(
            "no note with source_path {source_path:?}"
        )));
    }
    let note = [source_path.to_owned()];
    let own_means = store.entity_doc_means(&note).await?;
    let Some(note_vec) = own_means.get(source_path) else {
        return Ok(json!({
            "source_path": source_path, "candidates": [], "established_concepts": 0,
            "reason": "the note has no chunk embedding",
        }));
    };
    let pairs = store.entity_about_pairs(None, exclude_origins).await?;
    let mut paths: Vec<String> = pairs.iter().map(|(p, _)| p.clone()).collect();
    paths.sort();
    paths.dedup();
    let means = store.entity_doc_means(&paths).await?;
    let (established, ranked) = rank_candidates(source_path, note_vec, &pairs, &means);
    let nodes = store.entity_concept_nodes().await?;
    let labels: HashMap<&str, &str> = nodes
        .iter()
        .map(|n| (n.id.as_str(), n.label.as_str()))
        .collect();
    let candidates: Vec<Value> = ranked
        .into_iter()
        .map(|c| {
            json!({
                "slug": slug_of(&c.id), "id": c.id, "label": labels.get(c.id.as_str()),
                "note_count": c.notes, "score": (c.score * 10_000.0).round() / 10_000.0,
            })
        })
        .collect();
    Ok(json!({
        "source_path": source_path, "candidates": candidates, "established_concepts": established,
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn node(slug: &str) -> ConceptNode {
        ConceptNode {
            id: format!("concept:{slug}"),
            label: slug.to_owned(),
        }
    }

    fn pair(path: &str, slug: &str) -> (String, String) {
        (path.to_owned(), format!("concept:{slug}"))
    }

    #[test]
    fn the_query_is_slugified_like_ingest() {
        assert_eq!(slugify("C++"), "cpp");
        assert_eq!(slugify("Hand-Off"), "handoff");
        assert_eq!(slugify(".NET"), "dotnet");
        assert_eq!(slugify("C#"), "csharp");
    }

    #[test]
    fn exactly_one_of_name_or_source_path() {
        assert!(matches!(parse_ask(Some("x"), None), Ok(Ask::Find(_))));
        assert!(matches!(
            parse_ask(None, Some("/a.md")),
            Ok(Ask::Propose(_))
        ));
        assert!(parse_ask(None, None).is_err());
        assert!(parse_ask(Some("x"), Some("/a.md")).is_err());
        assert!(parse_ask(Some("한글"), None).is_err());
        assert!(parse_ask(None, Some("  ")).is_err());
    }

    #[test]
    fn limit_defaults_and_clamps() {
        assert_eq!(clamp_limit(None), 10);
        assert_eq!(clamp_limit(Some(0)), 1);
        assert_eq!(clamp_limit(Some(999)), 50);
    }

    #[test]
    fn near_names_rank_prefix_before_contains() {
        let nodes = [
            node("handoffs"),
            node("xhandoff"),
            node("hand"),
            node("handoff"),
            node("zzz"),
        ];
        let ids: Vec<&str> = near_names("handoff", &nodes)
            .iter()
            .map(|n| n.id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["concept:handoffs", "concept:hand", "concept:xhandoff"]
        );
    }

    #[test]
    fn co_occurring_counts_distinct_notes_without_the_concept_itself() {
        let pairs = [
            pair("a", "x"),
            pair("a", "y"),
            pair("b", "x"),
            pair("b", "y"),
            pair("b", "z"),
        ];
        assert_eq!(
            co_occurring(&pairs, "concept:x"),
            [("concept:y".to_owned(), 2), ("concept:z".to_owned(), 1)]
        );
    }

    #[test]
    fn candidates_are_established_unowned_and_ranked_by_centroid_cosine() {
        let pairs = [
            pair("n1", "near"),
            pair("n2", "near"),
            pair("n1", "far"),
            pair("n3", "far"),
            pair("n2", "single"),
            pair("me", "mine"),
            pair("n1", "mine"),
        ];
        let means: HashMap<String, Vec<f32>> = [
            ("me", vec![1.0, 0.0]),
            ("n1", vec![0.9, 0.1]),
            ("n2", vec![0.8, 0.0]),
            ("n3", vec![0.0, 1.0]),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let (established, ranked) = rank_candidates("me", &[1.0, 0.0], &pairs, &means);
        assert_eq!(established, 3);
        let ids: Vec<&str> = ranked.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["concept:near", "concept:far"]);
        assert!(ranked[0].score > ranked[1].score);
    }
}
