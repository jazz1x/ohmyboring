//! C-ONTO1-O2: a note's body names other notes by number (`wiki-` + 11 digits) and the graph
//! holds a `mentions` edge for each one that exists. The same scenario runs on pgvector and on
//! `backend=surreal`; both must answer the same.
//!
//! pg:      BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!          cargo test --test mentions_integration pg_
//! Surreal: the same plus BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \
//!          cargo test --test mentions_integration surreal_ -- --ignored --test-threads=1
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use drudge::config::{BoringConfig, SurrealConfig};
use drudge::ingest::{DefaultChunker, Embed, FrontmatterGraphExtractor, Stats, run_with};
use drudge::store::{Store, SurrealClient, VectorRoute};
use serde_json::json;
use tempfile::tempdir;
use tokio_postgres::NoTls;

const DIM: usize = 1024;

/// Counts embed calls: a re-read of unchanged notes must make none.
struct CountingEmbed(AtomicUsize);

impl Embed for CountingEmbed {
    fn embed(
        &self,
        _text: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<f32>>> + Send {
        self.0.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(vec![0.0_f32; DIM]))
    }
}

enum Reader {
    Pg(tokio_postgres::Client),
    Surreal(SurrealClient),
}

impl Reader {
    /// Sorted `dst` of the edges of `kind` leaving `path`, read without the engine's own readers.
    async fn dsts(&self, path: &str, kind: &str) -> Vec<String> {
        let src = format!("doc:{path}");
        let mut out: Vec<String> = match self {
            Self::Pg(db) => db
                .query(
                    "SELECT dst FROM edge WHERE src = $1 AND kind = $2;",
                    &[&src, &kind],
                )
                .await
                .unwrap()
                .iter()
                .map(|r| r.get(0))
                .collect(),
            Self::Surreal(c) => {
                let sql = format!(
                    "SELECT VALUE dst FROM edge WHERE src = {} AND kind = {};",
                    serde_json::to_string(&src).unwrap(),
                    serde_json::to_string(kind).unwrap()
                );
                let reply = c.run(&sql).await.unwrap();
                reply[0]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_owned())
                    .collect()
            }
        };
        out.sort();
        out
    }
}

fn nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

fn note(body: &str) -> String {
    format!(
        "---\norigin: personal\nproject: \"\"\nkind: note\ntags: []\ntools: []\nconcepts: []\nclaims: []\n---\n\n{body}\n"
    )
}

async fn sync(store: &Store, embed: &CountingEmbed, dir: &str) -> Stats {
    run_with::<DefaultChunker, FrontmatterGraphExtractor, _>(
        store,
        embed,
        &BoringConfig::default(),
        &[dir.to_owned()],
    )
    .await
    .expect("sync")
}

async fn pg_store() -> (Store, Reader) {
    let dsn = std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL");
    let store = Store::open(&dsn, DIM).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
    tokio::spawn(conn);
    (store, Reader::Pg(db))
}

async fn surreal_store() -> (Store, Reader) {
    let dsn = std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let ns = format!("onto2_{}", nanos());
    let config: SurrealConfig = serde_json::from_value(json!({
        "url": std::env::var("BORING_TEST_SURREAL_URL").expect("BORING_TEST_SURREAL_URL"),
        "namespace": ns, "database": ns,
    }))
    .unwrap();
    let client = SurrealClient::new(config.settings(&|n| std::env::var(n).ok()).unwrap()).unwrap();
    client.fill_from(&pg).await.expect("lay the tables down");
    let routed = Store::open(&dsn, DIM)
        .await
        .unwrap()
        .with_vector_route(VectorRoute::Surreal(client.clone()));
    (routed, Reader::Surreal(client))
}

/// The whole contract on one backend. Ids are 11 digits and unique per run, so notes of other
/// tests in the same database never match.
async fn scenario(store: &Store, read: &Reader) {
    let base = (nanos() % 90_000_000_000) + 1;
    let id = |n: u128| format!("wiki-{:011}", base + n);
    let dir = tempdir().expect("vault dir");
    let root = dir.path().to_string_lossy().into_owned();
    let path = |n: u128| format!("{root}/{}.md", id(n));
    let (a, b, c) = (path(0), path(1), path(2));
    let ghost = format!("wiki-{:011}", base + 9_000);

    // A names B (twice, once inside a code fence), C, itself, a note that does not exist, a
    // short number and a 12-digit run. Front matter names C too (a tag) and must not count.
    let a_body = format!(
        "see {b} and {c}; self {a_self}; ghost {ghost}; short wiki-00037041; long {b}0;\n```\n{b}\n```\n",
        a_self = id(0)
    );
    let mut a_text = note(&a_body);
    a_text = a_text.replacen("tags: []", &format!("tags:\n  - {}", id(2)), 1);
    fs::write(&a, a_text).unwrap();
    fs::write(&b, note("b names nobody")).unwrap();
    fs::write(&c, note(&format!("c names a: {}", id(0)))).unwrap();

    let embed = CountingEmbed(AtomicUsize::new(0));
    sync(store, &embed, &root).await;
    // First pass: whichever of A, B, C came first saw targets that were not there yet.
    // The second pass is the unchanged-note path, and it must finish the job.
    let second = sync(store, &embed, &root).await;
    let embeds = embed.0.load(Ordering::SeqCst);
    assert_eq!(
        read.dsts(&a, "mentions").await,
        vec![format!("doc:{b}"), format!("doc:{c}")],
        "A: B and C only (not itself, not the ghost, not the 12-digit run, not front matter)"
    );
    assert_eq!(read.dsts(&b, "mentions").await, Vec::<String>::new());
    assert_eq!(read.dsts(&c, "mentions").await, vec![format!("doc:{a}")]);

    // Same pair: supersedes beside mentions, each its own edge.
    store
        .supersedes_in_tx(&[[a.clone(), b.clone()]], None)
        .await
        .expect("supersedes");
    assert_eq!(read.dsts(&a, "supersedes").await, vec![format!("doc:{b}")]);

    // A third pass changes nothing and calls no model.
    let third = sync(store, &embed, &root).await;
    assert_eq!(third.mentions, 0, "nothing to heal: {third:?}");
    assert_eq!(
        embed.0.load(Ordering::SeqCst),
        embeds,
        "no embedding on a re-read"
    );
    assert_eq!(read.dsts(&a, "supersedes").await, vec![format!("doc:{b}")]);

    // Notes ingested before `mentions` existed: edges gone, files unchanged. A re-read fills
    // them with no embedding call, and leaves supersedes alone.
    let held = store.mention_edge_count().await.unwrap();
    assert!(held >= 3, "control: the scenario holds mentions ({held})");
    let removed = store.clear_mention_edges().await.unwrap();
    assert_eq!(
        removed, held,
        "the revert deletes all of them and says how many"
    );
    assert_eq!(read.dsts(&a, "mentions").await, Vec::<String>::new());
    assert_eq!(read.dsts(&a, "supersedes").await, vec![format!("doc:{b}")]);
    let refill = sync(store, &embed, &root).await;
    assert!(refill.mentions >= 3, "refill counted: {refill:?}");
    assert_eq!(
        embed.0.load(Ordering::SeqCst),
        embeds,
        "refill made no embedding call"
    );
    assert_eq!(
        read.dsts(&a, "mentions").await,
        vec![format!("doc:{b}"), format!("doc:{c}")]
    );
    assert_eq!(read.dsts(&a, "supersedes").await, vec![format!("doc:{b}")]);

    // A number that leaves the body takes its edge with it; the other stays.
    fs::write(&a, note(&format!("see {b} only"))).unwrap();
    sync(store, &embed, &root).await;
    assert_eq!(read.dsts(&a, "mentions").await, vec![format!("doc:{b}")]);
    assert_eq!(read.dsts(&a, "supersedes").await, vec![format!("doc:{b}")]);

    // A target that is deleted loses the edges that reach it.
    store.delete_document(&b).await.unwrap();
    assert_eq!(read.dsts(&a, "mentions").await, Vec::<String>::new());
    assert_eq!(read.dsts(&c, "mentions").await, vec![format!("doc:{a}")]);
    // The count after the delete, then the clean-up of what this run wrote.
    store.delete_document(&a).await.unwrap();
    store.delete_document(&c).await.unwrap();
    let _ = second;
}

#[tokio::test]
async fn pg_mentions_follow_the_body_and_the_notes_that_exist() {
    if std::env::var("BORING_TEST_DATABASE_URL").is_err() {
        eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
        return;
    }
    let (store, read) = pg_store().await;
    scenario(&store, &read).await;
}

#[tokio::test]
#[ignore = "needs a throwaway pg + surreal: see the run command in this file's header"]
async fn surreal_mentions_follow_the_body_and_the_notes_that_exist() {
    let (store, read) = surreal_store().await;
    scenario(&store, &read).await;
}

/// The readers that count shared graph nodes without asking the edge kind (`ask`'s "Graph-linked
/// documents" via `related_doc_content`, the `relates_to` projection via `related_docs`) see a
/// note named by two notes as a node they share. Same question before and after: the answer moves
/// only for a pair that names two of the same notes, and `mentions` alone never links a note to
/// the one it names.
async fn handover_moves(store: &Store) {
    let base = (nanos() % 90_000_000_000) + 1;
    let path_of = |dir: &str, n: u128| format!("{dir}/wiki-{:011}.md", base + n);
    let name = |n: u128| format!("wiki-{:011}", base + n);
    let dir = tempdir().expect("vault dir");
    let root = dir.path().to_string_lossy().into_owned();
    // 0, 1: named by both P and Q. 2: named by Q only. P = 10, Q = 11, lone = 12 names only 0.
    for n in 0..3 {
        fs::write(path_of(&root, n), note(&format!("note {n}"))).unwrap();
    }
    fs::write(
        path_of(&root, 10),
        note(&format!("p: {} {}", name(0), name(1))),
    )
    .unwrap();
    fs::write(
        path_of(&root, 11),
        note(&format!("q: {} {} {}", name(0), name(1), name(2))),
    )
    .unwrap();
    fs::write(path_of(&root, 12), note(&format!("lone: {}", name(0)))).unwrap();
    let embed = CountingEmbed(AtomicUsize::new(0));
    sync(store, &embed, &root).await;
    sync(store, &embed, &root).await;

    let (p, q, lone) = (path_of(&root, 10), path_of(&root, 11), path_of(&root, 12));
    let paths = |docs: Vec<drudge::store::RecentDoc>| -> Vec<String> {
        docs.into_iter().map(|d| d.source_path).collect()
    };
    let after = paths(store.related_doc_content(&p, 5).await.unwrap());
    assert_eq!(
        after,
        vec![q.clone()],
        "P and Q share two named notes; the lone note shares one"
    );
    assert_eq!(store.related_docs(&p, 5).await.unwrap(), vec![q.clone()]);
    assert!(
        store.related_docs(&lone, 5).await.unwrap().is_empty(),
        "one shared named note is below the two-node floor"
    );
    assert!(
        !after.contains(&path_of(&root, 0)),
        "P names note 0, yet note 0 is not among P's graph-linked documents"
    );

    store.clear_mention_edges().await.unwrap();
    assert!(
        store.related_doc_content(&p, 5).await.unwrap().is_empty(),
        "before (no mentions edges) the same question answers nothing"
    );
    for n in [0, 1, 2, 10, 11, 12] {
        store.delete_document(&path_of(&root, n)).await.unwrap();
    }
}

#[tokio::test]
async fn pg_handover_moves_only_for_notes_sharing_two_named_notes() {
    if std::env::var("BORING_TEST_DATABASE_URL").is_err() {
        eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
        return;
    }
    let (store, _read) = pg_store().await;
    handover_moves(&store).await;
}

#[tokio::test]
#[ignore = "needs a throwaway pg + surreal: see the run command in this file's header"]
async fn surreal_handover_moves_only_for_notes_sharing_two_named_notes() {
    let (store, _read) = surreal_store().await;
    handover_moves(&store).await;
}
