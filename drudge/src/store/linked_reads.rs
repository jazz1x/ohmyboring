//! C-ONTO1-O2b: the reads the `neighbors` tool adds — the notes one note is linked to by a
//! `mentions` or `supersedes` edge, in both directions, and what each of them is (title, kind,
//! decision, handoff). One read per route: pg SQL on `edge`/`node`/`document`, or the same rows
//! from Surreal. On Surreal no read walks a whole table: the outgoing side is a `src =` point read
//! (index `edge_src`), the incoming side a `dst =` point read (index `edge_dst`), claims are asked
//! for at most `CLAIM_BATCH` sources at a time (past 32 values an `INSIDE` list is planned as a
//! table scan), and `document`/`node` rows are fetched by record id (`records_by_cid`), because a
//! `WHERE source_path IN [...]` or `cid INSIDE [...]` on those tables is a table scan too.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use serde::Deserialize;

use super::vector_route::VectorRoute;
use super::vector_surreal::{SurrealClient, first_statement, records_by_cid, text, texts};
use super::{MENTIONS_KIND, Store};

/// The edge kinds a note is linked to other notes by: what it names and what it replaced.
pub const LINK_KINDS: [&str; 2] = ["supersedes", MENTIONS_KIND];

/// Most sources one `claims` read names: the planner walks an `INSIDE` list through the `edge_src`
/// index up to 32 values and reads the whole table from 33.
pub const CLAIM_BATCH: usize = 32;

/// Tags that mark a session hand-over note (both spellings exist in the vault).
const HANDOFF_TAGS: [&str; 2] = ["session-handoff", "session_handoff"];

/// One link of a note: the other note's path, the edge kind, and which way the edge points.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LinkEdge {
    pub other: String,
    pub relation: String,
    /// `true`: the asked note is the edge's `src` (it names, or replaced, `other`).
    pub outgoing: bool,
}

/// What the store already knows of a note: nothing is read from the vault file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NoteBrief {
    pub title: Option<String>,
    pub project: String,
    pub kind: String,
    /// A `session-handoff` / `session_handoff` tag.
    pub handoff: bool,
    /// The note states a claim of kind `decision` (its claim node's `outcome`).
    pub decision: bool,
}

impl NoteBrief {
    fn of(title: Option<String>, project: String, kind: String, tags: &[String]) -> Self {
        Self {
            title,
            project,
            kind,
            handoff: tags.iter().any(|t| HANDOFF_TAGS.contains(&t.as_str())),
            decision: false,
        }
    }
}

impl Store {
    /// The paths among `paths` that have a `document` row.
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn docs_present(&self, paths: &[String]) -> Result<HashSet<String>> {
        match &self.vector_route {
            VectorRoute::Pgvector => Ok(self
                .db()
                .await?
                .query(
                    "SELECT source_path FROM document WHERE source_path = ANY($1);",
                    &[&paths],
                )
                .await
                .context("docs present")?
                .iter()
                .map(|r| r.get(0))
                .collect()),
            VectorRoute::Surreal(client) => client.known_paths(paths).await,
        }
    }

    /// Every `mentions` and `supersedes` link of `path`, both directions, each once, sorted.
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn link_edges(&self, path: &str) -> Result<Vec<LinkEdge>> {
        let mut edges = match &self.vector_route {
            VectorRoute::Pgvector => self.link_edges_pg(path).await?,
            VectorRoute::Surreal(client) => client.link_edges(path).await?,
        };
        edges.sort();
        edges.dedup();
        Ok(edges)
    }

    async fn link_edges_pg(&self, path: &str) -> Result<Vec<LinkEdge>> {
        let doc_id = format!("doc:{path}");
        let kinds: Vec<String> = LINK_KINDS.iter().map(|k| (*k).to_owned()).collect();
        let rows = self
            .db()
            .await?
            .query(
                "SELECT dst, kind, true FROM edge WHERE src = $1 AND kind = ANY($2)
                 UNION ALL
                 SELECT src, kind, false FROM edge WHERE dst = $1 AND kind = ANY($2)
                                                     AND src LIKE 'doc:%';",
                &[&doc_id, &kinds],
            )
            .await
            .context("link edges")?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                let other: String = r.get(0);
                Some(LinkEdge {
                    other: other.strip_prefix("doc:")?.to_owned(),
                    relation: r.get(1),
                    outgoing: r.get(2),
                })
            })
            .collect())
    }

    /// The briefs of `paths`, keyed by path (a path with no `document` row is absent).
    ///
    /// # Errors
    /// The backend's query failed.
    pub async fn note_briefs(&self, paths: &[String]) -> Result<HashMap<String, NoteBrief>> {
        match &self.vector_route {
            VectorRoute::Pgvector => {
                let rows = self
                    .db()
                    .await?
                    .query(
                        "SELECT d.source_path, d.title, d.project, d.kind, d.tags,
                                EXISTS (SELECT 1 FROM edge e JOIN node n ON n.id = e.dst
                                        WHERE e.src = 'doc:' || d.source_path
                                          AND e.kind = 'claims' AND n.outcome = 'decision')
                         FROM document d WHERE d.source_path = ANY($1);",
                        &[&paths],
                    )
                    .await
                    .context("note briefs")?;
                Ok(rows
                    .iter()
                    .map(|r| {
                        let tags: Vec<String> = r.get(4);
                        let mut brief = NoteBrief::of(r.get(1), r.get(2), r.get(3), &tags);
                        brief.decision = r.get(5);
                        (r.get(0), brief)
                    })
                    .collect())
            }
            VectorRoute::Surreal(client) => client.note_briefs(paths).await,
        }
    }
}

// The Surreal reads of a `neighbors` answer, one function per statement, so the plan of each can
// be asked for (`EXPLAIN`) on exactly the text the engine sends. None of them reads a whole table:
// the edge reads go through `edge_src` / `edge_dst`, the claim read names at most `CLAIM_BATCH`
// sources, and the `document` / `node` rows are fetched by record id.

/// The links of `path` in one direction: it names / replaced `other` (`outgoing`), or `other`
/// names / replaced it.
#[must_use]
pub fn link_edge_sql(path: &str, outgoing: bool) -> String {
    let doc_id = text(&format!("doc:{path}"));
    let kinds: Vec<String> = LINK_KINDS.iter().map(|k| (*k).to_owned()).collect();
    let (shown, held) = if outgoing {
        ("dst", "src")
    } else {
        ("src", "dst")
    };
    format!(
        "SELECT {shown} AS other, kind FROM edge WHERE {held} = {doc_id} AND kind INSIDE {k};",
        k = texts(&kinds)
    )
}

/// `source_path`, `author` and `updated_us` of the `document` rows of `paths` (at most 500), by
/// record id: what `known_paths` and the author reads ask.
#[must_use]
pub fn known_documents_sql(paths: &[String]) -> String {
    format!(
        "SELECT source_path, author, updated_us FROM {};",
        records_by_cid("document", paths)
    )
}

/// The `document` rows of `paths` (at most 500), by record id.
#[must_use]
pub fn brief_sql(paths: &[String]) -> String {
    format!(
        "SELECT source_path, title, project, kind, tags FROM {};",
        records_by_cid("document", paths)
    )
}

/// The `claims` edges of at most [`CLAIM_BATCH`] notes.
#[must_use]
pub fn claim_sql(paths: &[String]) -> String {
    let ids: Vec<String> = paths.iter().map(|p| format!("doc:{p}")).collect();
    format!(
        "SELECT src, dst FROM edge WHERE kind = 'claims' AND src INSIDE {};",
        texts(&ids)
    )
}

/// Which of the claim nodes `claim_ids` (at most 500) state a decision, by record id.
#[must_use]
pub fn decision_sql(claim_ids: &[String]) -> String {
    format!(
        "SELECT cid FROM {} WHERE outcome = 'decision';",
        records_by_cid("node", claim_ids)
    )
}

#[derive(Deserialize)]
struct OtherKind {
    other: String,
    kind: String,
}

#[derive(Deserialize)]
struct BriefRow {
    source_path: String,
    #[serde(default)]
    title: Option<String>,
    project: String,
    kind: String,
    #[serde(default)]
    tags: Vec<String>,
}

#[derive(Deserialize)]
struct EdgeEnds {
    src: String,
    dst: String,
}

#[derive(Deserialize)]
struct Cid {
    cid: String,
}

impl SurrealClient {
    /// `Store::link_edges`.
    pub(super) async fn link_edges(&self, path: &str) -> Result<Vec<LinkEdge>> {
        let sql = format!(
            "{} {}",
            link_edge_sql(path, true),
            link_edge_sql(path, false)
        );
        let mut answers = self.rows::<OtherKind>(&sql).await?.into_iter();
        let mut out = Vec::new();
        for outgoing in [true, false] {
            let rows = answers
                .next()
                .context("link edges answered too few statements")?;
            out.extend(rows.into_iter().filter_map(|r| {
                Some(LinkEdge {
                    other: r.other.strip_prefix("doc:")?.to_owned(),
                    relation: r.kind,
                    outgoing,
                })
            }));
        }
        Ok(out)
    }

    /// `Store::note_briefs`.
    pub(super) async fn note_briefs(&self, paths: &[String]) -> Result<HashMap<String, NoteBrief>> {
        let mut briefs = HashMap::new();
        for batch in paths.chunks(500) {
            let sql = brief_sql(batch);
            for r in first_statement(&sql, self.rows::<BriefRow>(&sql).await?)? {
                briefs.insert(
                    r.source_path,
                    NoteBrief::of(r.title, r.project, r.kind, &r.tags),
                );
            }
        }
        let mut claims: Vec<EdgeEnds> = Vec::new();
        for batch in paths.chunks(CLAIM_BATCH) {
            let edge_sql = claim_sql(batch);
            claims.extend(first_statement(
                &edge_sql,
                self.rows::<EdgeEnds>(&edge_sql).await?,
            )?);
        }
        let mut dsts: Vec<String> = claims.iter().map(|e| e.dst.clone()).collect();
        dsts.sort();
        dsts.dedup();
        let mut decisions: HashSet<String> = HashSet::new();
        for batch in dsts.chunks(500) {
            let node_sql = decision_sql(batch);
            decisions.extend(
                first_statement(&node_sql, self.rows::<Cid>(&node_sql).await?)?
                    .into_iter()
                    .map(|n| n.cid),
            );
        }
        for e in claims.into_iter().filter(|e| decisions.contains(&e.dst)) {
            if let Some(brief) = e.src.strip_prefix("doc:").and_then(|p| briefs.get_mut(p)) {
                brief.decision = true;
            }
        }
        Ok(briefs)
    }
}
