//! C-ONTO1-O2: a note's body names other notes by number (`wiki-` + 11 digits) and the graph
//! holds a `mentions` edge for each one that exists. The same scenario runs on pgvector and on
//! `backend=surreal`; both must answer the same. `mentions` is not a shared node: the readers
//! that count nodes two notes share (`related_docs`, `related_doc_content`, the `relates_to`
//! projection) answer as they did before the edges existed.
//!
//! pg:      BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!          cargo test --test mentions_integration pg_
//! Surreal: the same plus BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \
//!          cargo test --test mentions_integration surreal_ -- --ignored --test-threads=1
//!
//! The pg tests share one database and some of them clear `mentions` edges of the whole database
//! (the revert), so each holds `PG_SERIAL` for its whole run and the default parallel run is safe.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::await_holding_lock,
    clippy::many_single_char_names
)]

use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use drudge::config::{BoringConfig, SurrealConfig};
use drudge::ingest::{DefaultChunker, Embed, FrontmatterGraphExtractor, Stats, run_with};
use drudge::store::{Store, SurrealClient, VectorRoute};
use serde_json::json;
use tempfile::tempdir;
use tokio_postgres::NoTls;

const DIM: usize = 1024;

/// A panicked test left nothing to undo: the next one takes the lock over.
static PG_SERIAL: Mutex<()> = Mutex::new(());

fn pg_serial() -> MutexGuard<'static, ()> {
    PG_SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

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

    /// Drop a note's `document` row and nothing else: its edges stay, as when a row goes without
    /// the engine's own delete.
    async fn drop_document_row(&self, path: &str) {
        match self {
            Self::Pg(db) => {
                db.execute("DELETE FROM document WHERE source_path = $1;", &[&path])
                    .await
                    .unwrap();
            }
            Self::Surreal(c) => {
                let sql = format!(
                    "DELETE document WHERE source_path = {};",
                    serde_json::to_string(path).unwrap()
                );
                c.run(&sql).await.unwrap();
            }
        }
    }
}

fn nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

fn note(body: &str) -> String {
    note_with(&[], body)
}

fn note_with(concepts: &[&str], body: &str) -> String {
    let concepts = if concepts.is_empty() {
        "[]".to_owned()
    } else {
        format!(
            "\n{}",
            concepts
                .iter()
                .map(|c| format!("  - {c}"))
                .collect::<Vec<_>>()
                .join("\n")
        )
    };
    format!(
        "---\norigin: personal\nproject: \"\"\nkind: note\ntags: []\ntools: []\nconcepts: {concepts}\nclaims: []\n---\n\n{body}\n"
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

fn dsn() -> String {
    std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL")
}

async fn pg_client() -> tokio_postgres::Client {
    let (db, conn) = tokio_postgres::connect(&dsn(), NoTls)
        .await
        .expect("connect");
    tokio::spawn(conn);
    db
}

async fn pg_store() -> (Store, Reader) {
    let store = Store::open(&dsn(), DIM).await.expect("open store");
    (store, Reader::Pg(pg_client().await))
}

async fn surreal_store() -> (Store, Reader) {
    let pg = Store::open(&dsn(), DIM).await.expect("open store");
    let ns = format!("onto2_{}", nanos());
    let config: SurrealConfig = serde_json::from_value(json!({
        "url": std::env::var("BORING_TEST_SURREAL_URL").expect("BORING_TEST_SURREAL_URL"),
        "namespace": ns, "database": ns,
    }))
    .unwrap();
    let client = SurrealClient::new(config.settings(&|n| std::env::var(n).ok()).unwrap()).unwrap();
    client.fill_from(&pg).await.expect("lay the tables down");
    let routed = Store::open(&dsn(), DIM)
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
    let (a, b, c, x) = (path(0), path(1), path(2), path(3));
    let ghost = format!("wiki-{:011}", base + 9_000);
    // Notes from before the renumbering sit under four-digit names: one names its own number at
    // eleven digits, another is named at eleven digits by A.
    let old_self = format!("{root}/wiki-0042.md");
    let old_named = format!("{root}/wiki-0043.md");

    // A names B (twice, once inside a code fence), C, itself, a note that does not exist, a
    // short number, X only as a 12-digit run, and the four-digit note 43 by its eleven digits.
    // Front matter names C too (a tag) and must not count.
    let a_body = format!(
        "see {b} and {c}; self {a_self}; ghost {ghost}; short wiki-00037041; long {x_id}7; old wiki-00000000043;\n```\n{b}\n```\n",
        a_self = id(0),
        x_id = id(3)
    );
    let mut a_text = note(&a_body);
    a_text = a_text.replacen("tags: []", &format!("tags:\n  - {}", id(2)), 1);
    fs::write(&a, a_text).unwrap();
    fs::write(&b, note("b names nobody")).unwrap();
    fs::write(&c, note(&format!("c names a: {}", id(0)))).unwrap();
    fs::write(&x, note("x is named only by a 12-digit run")).unwrap();
    fs::write(&old_self, note("old names its own number wiki-00000000042")).unwrap();
    fs::write(&old_named, note("old and named")).unwrap();

    let embed = CountingEmbed(AtomicUsize::new(0));
    sync(store, &embed, &root).await;
    // First pass: whichever of A, B, C came first saw targets that were not there yet.
    // The second pass is the unchanged-note path, and it must finish the job.
    let second = sync(store, &embed, &root).await;
    let embeds = embed.0.load(Ordering::SeqCst);
    let mut a_edges = vec![
        format!("doc:{b}"),
        format!("doc:{c}"),
        format!("doc:{old_named}"),
    ];
    a_edges.sort();
    assert_eq!(
        read.dsts(&a, "mentions").await,
        a_edges,
        "A: B, C and the old note only (not itself, the ghost, the 12-digit run or front matter)"
    );
    assert_eq!(read.dsts(&b, "mentions").await, Vec::<String>::new());
    assert_eq!(read.dsts(&c, "mentions").await, vec![format!("doc:{a}")]);
    assert_eq!(
        read.dsts(&old_self, "mentions").await,
        Vec::<String>::new(),
        "an old note naming its own number at another width does not name itself"
    );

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
    assert!(held >= 4, "control: the scenario holds mentions ({held})");
    let removed = store.clear_mention_edges().await.unwrap();
    assert_eq!(
        removed, held,
        "the revert deletes all of them and says how many"
    );
    assert_eq!(read.dsts(&a, "mentions").await, Vec::<String>::new());
    assert_eq!(read.dsts(&a, "supersedes").await, vec![format!("doc:{b}")]);
    let refill = sync(store, &embed, &root).await;
    assert!(refill.mentions >= 4, "refill counted: {refill:?}");
    assert_eq!(
        embed.0.load(Ordering::SeqCst),
        embeds,
        "refill made no embedding call"
    );
    assert_eq!(read.dsts(&a, "mentions").await, a_edges);
    assert_eq!(read.dsts(&a, "supersedes").await, vec![format!("doc:{b}")]);

    // A number that leaves the body takes its edge with it; the other stays.
    fs::write(&a, note(&format!("see {b} and {c}"))).unwrap();
    sync(store, &embed, &root).await;
    assert_eq!(
        read.dsts(&a, "mentions").await,
        vec![format!("doc:{b}"), format!("doc:{c}")]
    );
    fs::write(&a, note(&format!("see {b} only"))).unwrap();
    sync(store, &embed, &root).await;
    assert_eq!(read.dsts(&a, "mentions").await, vec![format!("doc:{b}")]);
    assert_eq!(read.dsts(&a, "supersedes").await, vec![format!("doc:{b}")]);

    // A target whose `document` row went without its edges: the unchanged note that names it
    // drops the edge at the next re-read, though its body still names a number.
    fs::write(&a, note(&format!("see {b} and {c}"))).unwrap();
    sync(store, &embed, &root).await;
    assert_eq!(
        read.dsts(&a, "mentions").await,
        vec![format!("doc:{b}"), format!("doc:{c}")]
    );
    read.drop_document_row(&c).await;
    fs::remove_file(&c).unwrap();
    sync(store, &embed, &root).await;
    assert_eq!(
        read.dsts(&a, "mentions").await,
        vec![format!("doc:{b}")],
        "the edge to a note that is gone is dropped"
    );

    // A target that is deleted loses the edges that reach it.
    store.delete_document(&b).await.unwrap();
    assert_eq!(read.dsts(&a, "mentions").await, Vec::<String>::new());
    // Clean-up of what this run wrote.
    for p in [&a, &x, &old_self, &old_named] {
        store.delete_document(p).await.unwrap();
    }
    let _ = second;
}

/// The revert on a backend that holds more `mentions` edges than one delete batch: all of them
/// go, and the count is the number it removed.
async fn revert_clears_every_batch(store: &Store) {
    let conn = store.conn().await.unwrap();
    let tag = nanos();
    let hub = format!("/onto2-bulk-{tag}/hub.md");
    let targets: Vec<String> = (0..1_230)
        .map(|n| format!("/onto2-bulk-{tag}/t{n}.md"))
        .collect();
    Store::replace_mentions_on(store.doc_lookup(), &conn, &hub, &targets)
        .await
        .unwrap();
    let held = store.mention_edge_count().await.unwrap();
    assert!(held >= 1_230, "control: the edges are there ({held})");
    let removed = store.clear_mention_edges().await.unwrap();
    assert_eq!(removed, held, "every batch was deleted and counted");
    assert_eq!(store.mention_edge_count().await.unwrap(), 0);
}

/// `mentions` is not a shared node. P names Y and also replaced it, Q names Y: the two share one
/// node (Y), below the floor of two, whatever the edge kinds say. Supersedes edges still count
/// as they did: R and S each replaced two of the same notes and are neighbours, with the same
/// score whether or not R names S.
async fn counts_ignore_mentions(store: &Store, read: &Reader) {
    let base = (nanos() % 90_000_000_000) + 1;
    let id = |n: u128| format!("wiki-{:011}", base + n);
    let dir = tempdir().expect("vault dir");
    let root = dir.path().to_string_lossy().into_owned();
    let path = |n: u128| format!("{root}/{}.md", id(n));
    let (y, p, q) = (path(0), path(1), path(2));
    let (y1, y2, r, s) = (path(3), path(4), path(5), path(6));
    fs::write(&y, note("target y")).unwrap();
    fs::write(&p, note(&format!("P names {}", id(0)))).unwrap();
    fs::write(&q, note(&format!("Q names {}", id(0)))).unwrap();
    for (n, file) in [(3, &y1), (4, &y2), (6, &s)] {
        fs::write(file, note(&format!("note {n}"))).unwrap();
    }
    fs::write(&r, note("R replaced two notes")).unwrap();
    // A shared concept pair: the count that must keep working.
    let (k1, k2) = (path(7), path(8));
    let concept = format!("onto2c{base}");
    fs::write(&k1, note_with(&[&concept, &format!("{concept}b")], "k1")).unwrap();
    fs::write(&k2, note_with(&[&concept, &format!("{concept}b")], "k2")).unwrap();
    let embed = CountingEmbed(AtomicUsize::new(0));
    sync(store, &embed, &root).await;
    sync(store, &embed, &root).await;
    assert_eq!(read.dsts(&p, "mentions").await, vec![format!("doc:{y}")]);
    assert_eq!(read.dsts(&q, "mentions").await, vec![format!("doc:{y}")]);

    // Repro: P replaces Y while naming it. The reader must not count Y twice.
    store
        .supersedes_in_tx(&[[p.clone(), y.clone()]], None)
        .await
        .unwrap();
    assert_eq!(read.dsts(&p, "supersedes").await, vec![format!("doc:{y}")]);
    for (who, from) in [("P", &p), ("Q", &q)] {
        assert!(
            store.related_docs(from, 5).await.unwrap().is_empty(),
            "{who}: one shared note is below the floor of two (related_docs)"
        );
        assert!(
            store.related_doc_content(from, 5).await.unwrap().is_empty(),
            "{who}: one shared note is below the floor of two (related_doc_content)"
        );
        assert!(
            store.related_docs_scored(from, 5).await.unwrap().is_empty(),
            "{who}: scored list agrees"
        );
    }
    if let Reader::Surreal(client) = read {
        let reached = client
            .shared_reach(std::slice::from_ref(&p), &HashMap::new())
            .await
            .unwrap();
        assert!(
            !reached.contains(&q),
            "Surreal: Q is not dirtied by P (shared_reach): {reached:?}"
        );
    }

    // Control: supersedes edges and concepts count as before.
    store
        .supersedes_in_tx(
            &[
                [r.clone(), y1.clone()],
                [r.clone(), y2.clone()],
                [s.clone(), y1.clone()],
                [s.clone(), y2.clone()],
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        store.related_docs_scored(&r, 5).await.unwrap(),
        vec![(s.clone(), 2)],
        "two shared replaced notes link R and S"
    );
    assert_eq!(
        store.related_docs_scored(&k1, 5).await.unwrap(),
        vec![(k2.clone(), 2)],
        "two shared concepts link K1 and K2"
    );
    // R now names S too: same list, same score.
    fs::write(
        &r,
        note(&format!("R replaced two notes and names {}", id(6))),
    )
    .unwrap();
    sync(store, &embed, &root).await;
    assert_eq!(read.dsts(&r, "mentions").await, vec![format!("doc:{s}")]);
    assert_eq!(
        store.related_docs_scored(&r, 5).await.unwrap(),
        vec![(s.clone(), 2)],
        "a mention between them adds nothing"
    );
    assert_eq!(
        store.related_docs_scored(&s, 5).await.unwrap(),
        vec![(r.clone(), 2)]
    );

    for file in [&y, &p, &q, &y1, &y2, &r, &s, &k1, &k2] {
        store.delete_document(file).await.unwrap();
    }
}

#[tokio::test]
async fn pg_mentions_follow_the_body_and_the_notes_that_exist() {
    if std::env::var("BORING_TEST_DATABASE_URL").is_err() {
        eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
        return;
    }
    let _serial = pg_serial();
    let (store, read) = pg_store().await;
    scenario(&store, &read).await;
}

#[tokio::test]
#[ignore = "needs a throwaway pg + surreal: see the run command in this file's header"]
async fn surreal_mentions_follow_the_body_and_the_notes_that_exist() {
    let (store, read) = surreal_store().await;
    scenario(&store, &read).await;
}

#[tokio::test]
async fn pg_revert_clears_every_batch_and_only_mentions() {
    if std::env::var("BORING_TEST_DATABASE_URL").is_err() {
        eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
        return;
    }
    let _serial = pg_serial();
    let (store, _read) = pg_store().await;
    revert_clears_every_batch(&store).await;
}

#[tokio::test]
#[ignore = "needs a throwaway pg + surreal: see the run command in this file's header"]
async fn surreal_revert_clears_every_batch_and_only_mentions() {
    let (store, _read) = surreal_store().await;
    revert_clears_every_batch(&store).await;
}

#[tokio::test]
async fn pg_mentions_are_not_shared_nodes() {
    if std::env::var("BORING_TEST_DATABASE_URL").is_err() {
        eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
        return;
    }
    let _serial = pg_serial();
    let (store, read) = pg_store().await;
    counts_ignore_mentions(&store, &read).await;
}

#[tokio::test]
#[ignore = "needs a throwaway pg + surreal: see the run command in this file's header"]
async fn surreal_mentions_are_not_shared_nodes() {
    let (store, read) = surreal_store().await;
    counts_ignore_mentions(&store, &read).await;
}

/// Each side of the count is filtered on its own. One note names X and Y in its body and nothing
/// else; the other replaced X and Y: they share no node of one kind, so neither has a neighbour,
/// as before `mentions` existed. Both directions, asked from both notes: a filter on the asking
/// note's own nodes and a filter on the other note's nodes are each the only thing that keeps
/// one of the four answers empty.
async fn mentions_are_filtered_on_each_side(store: &Store, read: &Reader) {
    for (round, names_first) in [(0_u128, true), (100, false)] {
        let base = (nanos() % 90_000_000_000) + 1 + round;
        let id = |n: u128| format!("wiki-{:011}", base + n);
        let dir = tempdir().expect("vault dir");
        let root = dir.path().to_string_lossy().into_owned();
        let path = |n: u128| format!("{root}/{}.md", id(n));
        let (x, y, p, q) = (path(0), path(1), path(2), path(3));
        // `namer` only names X and Y; `replacer` only replaced them.
        let (namer, replacer) = if names_first { (&p, &q) } else { (&q, &p) };
        fs::write(&x, note("target x")).unwrap();
        fs::write(&y, note("target y")).unwrap();
        for file in [&p, &q] {
            let body = if file == namer {
                format!("names {} and {}", id(0), id(1))
            } else {
                "replaces two notes".to_owned()
            };
            fs::write(file, note(&body)).unwrap();
        }
        let embed = CountingEmbed(AtomicUsize::new(0));
        sync(store, &embed, &root).await;
        sync(store, &embed, &root).await;
        store
            .supersedes_in_tx(
                &[[replacer.clone(), x.clone()], [replacer.clone(), y.clone()]],
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            read.dsts(namer, "mentions").await,
            vec![format!("doc:{x}"), format!("doc:{y}")],
            "control: the namer holds both mentions"
        );
        assert_eq!(
            read.dsts(replacer, "supersedes").await,
            vec![format!("doc:{x}"), format!("doc:{y}")],
            "control: the replacer holds both supersedes"
        );
        for (who, from) in [("namer", namer), ("replacer", replacer)] {
            assert!(
                store.related_docs(from, 5).await.unwrap().is_empty(),
                "round {round} {who}: related_docs"
            );
            assert!(
                store.related_doc_content(from, 5).await.unwrap().is_empty(),
                "round {round} {who}: related_doc_content"
            );
        }
        if let Reader::Surreal(client) = read {
            for (who, changed, other) in [("namer", namer, replacer), ("replacer", replacer, namer)]
            {
                let reached = client
                    .shared_reach(std::slice::from_ref(changed), &HashMap::new())
                    .await
                    .unwrap();
                assert!(
                    !reached.contains(other),
                    "round {round} {who}: shared_reach dirties the other note: {reached:?}"
                );
            }
        }
        for file in [&x, &y, &p, &q] {
            store.delete_document(file).await.unwrap();
        }
    }
}

#[tokio::test]
async fn pg_mentions_are_filtered_on_each_side() {
    if std::env::var("BORING_TEST_DATABASE_URL").is_err() {
        eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
        return;
    }
    let _serial = pg_serial();
    let (store, read) = pg_store().await;
    mentions_are_filtered_on_each_side(&store, &read).await;
}

#[tokio::test]
#[ignore = "needs a throwaway pg + surreal: see the run command in this file's header"]
async fn surreal_mentions_are_filtered_on_each_side() {
    let (store, read) = surreal_store().await;
    mentions_are_filtered_on_each_side(&store, &read).await;
}
