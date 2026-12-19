//! Graph — one note as the entry (named by number, else the vector top-1), then what it is linked to.
//!
//! This is the `neighbors` tool and its HTTP/CLI twins. It names what a document is linked to; it
//! does not feed the answers `recall`, `ask` or the hooks hand over on their own. The traversal that
//! changes those lives in `store::related_docs`/`related_doc_content` (two hops, shared-neighbour
//! count >= 2), which `ask` injects as `# Graph-linked documents`. `retrieve` never reads an edge.
//!
//! Entry: a question that names a note (`wiki-NNNN`, any width `named_recall` accepts) whose note is
//! in the store answers about that note, with no embedding call. Otherwise the vector top-1.
//!
//! Cross-reference: design decision D2 (deterministic graph) · ENFORCEMENT.md §B (one-way flow).
//!
//! SRP: `query()` is pure logic (returns data), `run()` is the CLI I/O shell.
use std::collections::HashSet;
use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::ingest::Embed;
use crate::llm::Llm;
use crate::named_recall;
use crate::store::{LinkEdge, NoteBrief, Store};
use crate::vector::VectorIndex;

/// Most linked notes one answer carries. A note many others name is cut here, never silently:
/// [`GraphOut::linked_total`] says how many there are.
pub const LINKED_CAP: usize = 40;

/// One note linked to the entry note by a `supersedes` or `mentions` edge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinkedNote {
    pub path: String,
    pub title: Option<String>,
    /// `supersedes` or `mentions`.
    pub relation: String,
    /// `out`: the entry note names / replaced this note. `in`: this note names / replaced the entry.
    pub direction: &'static str,
    /// The note's own `kind` front matter value.
    pub kind: String,
    pub decision: bool,
    pub handoff: bool,
}

/// `query()` return value — used by both the HTTP handler and the CLI.
#[derive(Debug)]
pub struct GraphOut {
    pub hit: String,
    pub graph_neighbors: Vec<String>,
    pub semantic_neighbors: Vec<String>,
    /// At most [`LINKED_CAP`], `supersedes` before `mentions`, outgoing before incoming, by path.
    pub linked: Vec<LinkedNote>,
    /// Every link the entry note has, shown or not.
    pub linked_total: usize,
    /// The numbers the question names (`wiki-NNNN`, as written, in question order) that no stored
    /// note answers to. Empty when the question names no number or every number has its note.
    /// The entry note is the first number that has a note; when this list is not empty the
    /// question named a note that is not here, whatever `hit` is. When no vault directory was
    /// given to place a number in, every number the question names is listed.
    pub named_not_found: Vec<String>,
}

impl GraphOut {
    fn empty() -> Self {
        Self {
            hit: String::new(),
            graph_neighbors: vec![],
            semantic_neighbors: vec![],
            linked: vec![],
            linked_total: 0,
            named_not_found: vec![],
        }
    }

    /// Whether `linked` shows fewer notes than the entry note has links.
    #[must_use]
    pub fn linked_truncated(&self) -> bool {
        self.linked.len() < self.linked_total
    }
}

/// The path of the first note `question` names by number that the store holds, looked up under
/// `wiki_dir` in every width spelling `named_recall` knows. `None`: no number, no such note, or no
/// vault directory to build the path from. Every spelling of every number is asked in one read.
pub async fn named_anchor(
    store: &Store,
    wiki_dir: Option<&Path>,
    question: &str,
) -> Result<(Option<String>, Vec<String>)> {
    let ids = named_recall::named_ids(question);
    let Some(dir) = wiki_dir else {
        return Ok((None, ids));
    };
    // Most questions name no number: those ask the store nothing.
    if ids.is_empty() {
        return Ok((None, ids));
    }
    let mut anchor = None;
    let mut missing = Vec::new();
    // Every spelling of every number, asked in one read.
    let spelled: Vec<Vec<String>> = ids
        .iter()
        .map(|id| {
            named_recall::spellings(id)
                .into_iter()
                .map(|name| {
                    dir.join(format!("{name}.md"))
                        .to_string_lossy()
                        .into_owned()
                })
                .collect()
        })
        .collect();
    let asked: Vec<String> = spelled.iter().flatten().cloned().collect();
    let present = store.docs_present(&asked).await?;
    for (id, candidates) in ids.into_iter().zip(spelled) {
        match candidates.into_iter().find(|p| present.contains(p)) {
            Some(found) => {
                anchor.get_or_insert(found);
            }
            None => missing.push(id),
        }
    }
    Ok((anchor, missing))
}

/// The links of `path`, capped, with what the store knows of each shown note.
async fn linked_of(store: &Store, path: &str) -> Result<(Vec<LinkedNote>, usize)> {
    let mut edges: Vec<LinkEdge> = store.link_edges(path).await?;
    // An edge can outlive the note it reaches (a delete that died half way): that note is not
    // a link to show, and not one to count.
    let others: Vec<String> = edges.iter().map(|e| e.other.clone()).collect();
    let present = store.docs_present(&others).await?;
    edges.retain(|e| present.contains(&e.other));
    let total = edges.len();
    edges.sort_by(|a, b| {
        (a.relation != "supersedes", !a.outgoing, &a.other).cmp(&(
            b.relation != "supersedes",
            !b.outgoing,
            &b.other,
        ))
    });
    edges.truncate(LINKED_CAP);
    let paths: Vec<String> = edges.iter().map(|e| e.other.clone()).collect();
    let briefs = store.note_briefs(&paths).await?;
    let linked = edges
        .into_iter()
        .map(|e| {
            let brief: NoteBrief = briefs.get(&e.other).cloned().unwrap_or_default();
            LinkedNote {
                path: e.other,
                title: brief.title,
                relation: e.relation,
                direction: if e.outgoing { "out" } else { "in" },
                kind: brief.kind,
                decision: brief.decision,
                handoff: brief.handoff,
            }
        })
        .collect();
    Ok((linked, total))
}

/// Pure logic: graph recall → returns `GraphOut`. No I/O but the store (and the embedder, only
/// when the question names no stored note). If there is no entry note, `hit` is an empty string.
pub async fn query<E: Embed>(
    store: &Store,
    llm: &E,
    wiki_dir: Option<&Path>,
    q: &str,
) -> Result<GraphOut> {
    let (anchor, named_not_found) = named_anchor(store, wiki_dir, q).await?;
    let (hit, entry_path, entry_id) = if let Some(path) = anchor {
        let briefs = store.note_briefs(std::slice::from_ref(&path)).await?;
        let project = briefs
            .get(&path)
            .map(|b| b.project.clone())
            .unwrap_or_default();
        (format!("{path} ({project})"), path.clone(), path)
    } else {
        let qe = llm.embed(q).await?;
        let hits = store.vector_search(&qe, 1).await?;
        let Some(top) = hits.into_iter().next() else {
            return Ok(GraphOut {
                named_not_found,
                ..GraphOut::empty()
            });
        };
        (
            format!("{} ({})", top.source_path, top.project),
            top.source_path.clone(),
            top.id,
        )
    };

    let raw_neighbors = store.graph_neighbors(&entry_id).await?;
    let mut seen = HashSet::new();
    let graph_neighbors: Vec<String> = raw_neighbors
        .into_iter()
        .filter(|n| n != &entry_path && seen.insert(n.clone()))
        .collect();

    let raw_sem = store.semantic_neighbors(&entry_id).await?;
    let mut seen2 = HashSet::new();
    let semantic_neighbors: Vec<String> = raw_sem
        .into_iter()
        .filter(|n| seen2.insert(n.clone()))
        .collect();

    let (linked, linked_total) = linked_of(store, &entry_path).await?;
    Ok(GraphOut {
        hit,
        graph_neighbors,
        semantic_neighbors,
        linked,
        linked_total,
        named_not_found,
    })
}

/// CLI shell: call `query()` then print to stdout.
pub async fn run(store: &Store, llm: &Llm, wiki_dir: Option<&Path>, q: &str) -> Result<()> {
    let gs = store.graph_stats().await?;
    println!(
        "graph: documents {} · chunks {} · project {} · topic {} · edges {}\n",
        gs.documents, gs.chunks, gs.projects, gs.topics, gs.edges
    );

    let out = query(store, llm, wiki_dir, q).await?;
    if out.hit.is_empty() {
        println!("no vector hit");
        return Ok(());
    }
    println!("entry note: {}", out.hit);
    if !out.named_not_found.is_empty() {
        println!("not found by number: {}", out.named_not_found.join(", "));
    }

    println!("\ngraph 1-hop neighbors (same project, single-query traversal):");
    if out.graph_neighbors.is_empty() {
        println!("  (no neighbors)");
    } else {
        for n in &out.graph_neighbors {
            println!("  → {n}");
        }
    }

    println!("\nsemantic neighbors (shared tool/concept, edge-table traversal):");
    if out.semantic_neighbors.is_empty() {
        println!("  (no semantic neighbors — extract not yet run, or no shared tool/concept)");
    } else {
        for n in &out.semantic_neighbors {
            println!("  ~ {n}");
        }
    }

    println!(
        "\nlinked notes (mentions / supersedes, both directions): {} shown of {}",
        out.linked.len(),
        out.linked_total
    );
    for l in &out.linked {
        let arrow = if l.direction == "out" { "→" } else { "←" };
        let flags = [(l.decision, " [decision]"), (l.handoff, " [handoff]")]
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, s)| *s)
            .collect::<String>();
        println!(
            "  {arrow} {} {}  {}{flags}",
            l.relation,
            l.path,
            l.title.as_deref().unwrap_or("")
        );
    }
    Ok(())
}
