//! C-ENTITY-RS: the `entity` tool — look a concept up by name (`find`) or list the established
//! concepts closest to one note (`propose`). Deterministic, no LLM: `propose` only ranks, the
//! calling agent picks. Both modes read through `Store`, so the pg and Surreal routes run the same
//! counting and ranking over the rows each hands back.

use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use serde_json::{Value, json};

use crate::ingest::slugify;
use crate::store::{ConceptNode, EntityDoc, NoteVector, Store};
use crate::vector::VectorIndex;

pub const DEFAULT_LIMIT: usize = 10;
pub const MAX_LIMIT: usize = 50;
/// Near-name suggestions on a miss.
const SUGGESTIONS: usize = 5;
/// Co-occurring concepts returned by `find`.
const CO_OCCURRING: usize = 8;
/// Candidates returned by `propose`.
pub const CANDIDATES: usize = 10;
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
    let mut labels = store
        .entity_concept_labels(std::slice::from_ref(&id))
        .await?;
    let Some(label) = labels.remove(&id) else {
        // only a miss reads every concept name: the near-name search has to
        let nodes = store.entity_concept_nodes().await?;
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
        store.entity_about_pairs(&paths, exclude_origins).await?
    };
    let top: Vec<(String, usize)> = co_occurring(&pairs, &id)
        .into_iter()
        .take(CO_OCCURRING)
        .collect();
    let top_ids: Vec<String> = top.iter().map(|(c, _)| c.clone()).collect();
    let co_labels = store.entity_concept_labels(&top_ids).await?;
    let co: Vec<Value> = top
        .into_iter()
        .map(|(cid, shared)| {
            json!({
                "id": cid, "slug": slug_of(&cid), "label": co_labels.get(&cid),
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
        "query": name, "slug": slug, "found": true, "id": id, "label": label,
        "note_count": note_count, "recent_notes": recent, "co_occurring": co,
        "limit_applied": limit,
    }))
}

/// Notes of the other notes' chunks nearest to the note: the pool the candidates come from.
const POOL_CHUNKS: usize = 40;
/// Concepts scored per call, taken in order of how many pool notes carry them.
const MAX_CANDIDATES: usize = 30;
/// A concept's centroid is taken over its newest notes, at most this many.
const CENTROID_NOTES: usize = 20;
/// A concept is established once this many visible notes carry it.
const ESTABLISHED_MIN_NOTES: usize = 2;

/// The notes nearest to the note's own chunks, deduplicated in nearness order, minus the note
/// itself and the origins the policy hides.
fn pool_paths(hits: &[crate::store::Hit], own: &str, exclude_origins: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    hits.iter()
        .filter(|h| h.source_path != own && !exclude_origins.contains(&h.origin))
        .filter(|h| seen.insert(h.source_path.as_str()))
        .map(|h| h.source_path.clone())
        .collect()
}

/// Concepts the pool notes carry that the note is not on, most-carried first (ties by id).
fn candidate_concepts(
    pool_pairs: &[(String, String)],
    own: &HashSet<&str>,
    take: usize,
) -> Vec<String> {
    let mut support: HashMap<&str, HashSet<&str>> = HashMap::new();
    for (path, concept) in pool_pairs {
        if !own.contains(concept.as_str()) {
            support.entry(concept).or_default().insert(path);
        }
    }
    let mut counted: Vec<(&str, usize)> = support.into_iter().map(|(c, s)| (c, s.len())).collect();
    counted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    counted
        .into_iter()
        .take(take)
        .map(|(c, _)| c.to_owned())
        .collect()
}

/// Per call: one nearest-chunk search of `POOL_CHUNKS` rows, the pool notes' `about` edges, at
/// most `MAX_CANDIDATES` concepts each read for its notes (paths only), and one scoring request
/// over at most `MAX_CANDIDATES * CENTROID_NOTES` notes that returns one score per concept.
/// Nothing grows with the size of the corpus except the concept's own note list.
async fn propose(
    store: &Store,
    source_path: &str,
    exclude_origins: &[String],
) -> Result<Value, EntityError> {
    let note_vec = match store
        .entity_note_vector(source_path, exclude_origins)
        .await?
    {
        // a missing note and one the policy hides read the same: the caller learns nothing extra
        NoteVector::Hidden => {
            return Err(EntityError::BadInput(format!(
                "no note with source_path {source_path:?}"
            )));
        }
        NoteVector::Bare => {
            return Ok(json!({
                "source_path": source_path, "candidates": [], "considered_concepts": 0,
                "reason": "the note has no chunk embedding",
            }));
        }
        NoteVector::Mean(v) => v,
    };
    let hits = store.vector_search(&note_vec, POOL_CHUNKS).await?;
    let pool = pool_paths(&hits, source_path, exclude_origins);
    let pool_pairs = store.entity_about_pairs(&pool, exclude_origins).await?;
    let own_pairs = store
        .entity_about_pairs(&[source_path.to_owned()], exclude_origins)
        .await?;
    let own: HashSet<&str> = own_pairs.iter().map(|(_, c)| c.as_str()).collect();
    let mut sizes: HashMap<String, usize> = HashMap::new();
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for concept in candidate_concepts(&pool_pairs, &own, MAX_CANDIDATES) {
        let docs = store.entity_docs_about(&concept, exclude_origins).await?;
        if docs.len() < ESTABLISHED_MIN_NOTES {
            continue;
        }
        sizes.insert(concept.clone(), docs.len());
        let newest = newest_first(docs)
            .into_iter()
            .take(CENTROID_NOTES)
            .map(|d| d.source_path)
            .collect();
        groups.push((concept, newest));
    }
    let considered = groups.len();
    let mut scored = if groups.is_empty() {
        Vec::new()
    } else {
        store.entity_centroid_scores(&note_vec, &groups).await?
    };
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scored.truncate(CANDIDATES);
    let ids: Vec<String> = scored.iter().map(|(id, _)| id.clone()).collect();
    let labels = store.entity_concept_labels(&ids).await?;
    let candidates: Vec<Value> = scored
        .into_iter()
        .map(|(id, score)| {
            json!({
                "slug": slug_of(&id), "label": labels.get(&id),
                "note_count": sizes.get(&id), "score": (score * 10_000.0).round() / 10_000.0,
                "id": id,
            })
        })
        .collect();
    Ok(json!({
        "source_path": source_path, "candidates": candidates, "considered_concepts": considered,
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
}
