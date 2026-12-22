//! C-ONTO1-O2b: `neighbors` (graph::query) enters at the note a question names by number, and adds
//! the notes it is linked to — `mentions` and `supersedes`, both directions, capped with the full
//! count. A question with no number, or a number with no note, answers as before. The same
//! scenario runs on pgvector and on `backend=surreal`.
//!
//! pg:      BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!          cargo test --test neighbors_linked_integration pg_
//! Surreal: the same plus BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \
//!          cargo test --test neighbors_linked_integration surreal_ -- --ignored --test-threads=1
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::many_single_char_names,
    clippy::await_holding_lock
)]

use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use drudge::config::{BoringConfig, SurrealConfig};
use drudge::graph::{self, LINKED_CAP};
use drudge::ingest::{DefaultChunker, Embed, FrontmatterGraphExtractor, run_with};
use drudge::store::{
    CLAIM_BATCH, Store, SurrealClient, VectorRoute, brief_sql, claim_sql, decision_sql,
    known_documents_sql, link_edge_sql,
};
use serde_json::json;
use tempfile::tempdir;
use tokio_postgres::NoTls;

const DIM: usize = 1024;

/// `pg_store` empties the shared database, so the pg tests of this file run one at a time.
static PG_SERIAL: Mutex<()> = Mutex::new(());

fn pg_serial() -> MutexGuard<'static, ()> {
    PG_SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The same non-zero vector for every question. Counts its calls.
struct FixedEmbed(AtomicUsize);

impl Embed for FixedEmbed {
    fn embed(
        &self,
        _text: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<f32>>> + Send {
        self.0.fetch_add(1, Ordering::SeqCst);
        let mut v = vec![0.0_f32; DIM];
        v[0] = 1.0;
        std::future::ready(Ok(v))
    }
}

/// Notes turn away from the question's vector by an angle their text decides, so the bodies of
/// `scenario` do not tie and the vector top-1 is one note. With one vector for every note, the first
/// of the tied chunks changed between two identical questions while Surreal's index was settling.
struct NoteEmbed;

impl Embed for NoteEmbed {
    fn embed(
        &self,
        text: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<f32>>> + Send {
        let hash = text
            .bytes()
            .fold(7_u16, |h, b| h.wrapping_mul(31).wrapping_add(b.into()))
            // Spreads one-letter bodies ("b", "c") apart: their hashes are neighbours.
            .wrapping_mul(40_503);
        let angle = 0.1 + f32::from(hash) / f32::from(u16::MAX);
        let mut v = vec![0.0_f32; DIM];
        v[0] = angle.cos();
        v[1] = angle.sin();
        std::future::ready(Ok(v))
    }
}

fn nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// Raw access to the backend under the store, for states the engine's own calls never leave.
enum Raw {
    Pg(tokio_postgres::Client),
    Surreal(SurrealClient),
}

impl Raw {
    /// Drop a note's `document` row and nothing else: its edges stay, as when a delete dies
    /// half way.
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

async fn pg_store() -> (Store, Raw) {
    let dsn = std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL");
    let store = Store::open(&dsn, DIM).await.expect("open store");
    // Notes of other tests would be a second vector top-1.
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
    tokio::spawn(conn);
    db.batch_execute(
        "DELETE FROM claim; DELETE FROM edge; DELETE FROM node; DELETE FROM document;",
    )
    .await
    .unwrap();
    (store, Raw::Pg(db))
}

async fn surreal_store() -> (Store, Raw) {
    let dsn = std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let ns = format!("onto2b_{}", nanos());
    let config: SurrealConfig = serde_json::from_value(json!({
        "url": std::env::var("BORING_TEST_SURREAL_URL").expect("BORING_TEST_SURREAL_URL"),
        "namespace": ns, "database": ns,
    }))
    .unwrap();
    let client = SurrealClient::new(config.settings(&|n| std::env::var(n).ok()).unwrap()).unwrap();
    client.fill_from(&pg).await.expect("lay the tables down");
    let store = Store::open(&dsn, DIM)
        .await
        .unwrap()
        .with_vector_route(VectorRoute::Surreal(client.clone()));
    (store, Raw::Surreal(client))
}

fn note(title: &str, tags: &[&str], claim_kind: Option<&str>, body: &str) -> String {
    let tags = if tags.is_empty() {
        "[]".to_owned()
    } else {
        format!(
            "\n{}",
            tags.iter()
                .map(|t| format!("  - {t}"))
                .collect::<Vec<_>>()
                .join("\n")
        )
    };
    let claims = claim_kind.map_or_else(
        || "[]".to_owned(),
        |k| {
            format!(
                "\n  - subject: subj{n}\n    predicate: axis\n    value: v1\n    kind: {k}\n    confidence: certain",
                n = nanos()
            )
        },
    );
    format!(
        "---\ntitle: {title}\norigin: personal\nproject: onto2b\nkind: note\ntags: {tags}\ntools: []\nconcepts: []\nclaims: {claims}\n---\n\n{body}\n"
    )
}

async fn sync(store: &Store, embed: &NoteEmbed, dir: &str) {
    for _ in 0..2 {
        run_with::<DefaultChunker, FrontmatterGraphExtractor, _>(
            store,
            embed,
            &BoringConfig::default(),
            &[dir.to_owned()],
        )
        .await
        .expect("sync");
    }
}

async fn scenario(store: &Store, raw: &Raw) {
    // Small numbers, so the same note is also reachable as `wiki-7001` (four digits).
    let id = |n: u32| format!("wiki-{:011}", 7000 + n);
    let dir = tempdir().expect("vault dir");
    let root = dir.path().to_string_lossy().into_owned();
    let path = |n: u32| format!("{root}/{}.md", id(n));
    // 1 = the anchor A. It names B (2, holds a decision) and C (3). D (4, a hand-over) names A.
    // A replaced F (6); G (7) replaced A. E (5) names nobody and is named by nobody.
    let (a, b, c, d, e, f, g) = (
        path(1),
        path(2),
        path(3),
        path(4),
        path(5),
        path(6),
        path(7),
    );
    fs::write(
        &a,
        note(
            "anchor",
            &[],
            None,
            &format!("a names {} and {}", id(2), id(3)),
        ),
    )
    .unwrap();
    fs::write(&b, note("decided", &[], Some("decision"), "b")).unwrap();
    fs::write(&c, note("plain", &[], None, "c")).unwrap();
    fs::write(
        &d,
        note(
            "handover",
            &["session-handoff"],
            None,
            &format!("d names {}", id(1)),
        ),
    )
    .unwrap();
    fs::write(&e, note("alone", &[], None, "e")).unwrap();
    fs::write(&f, note("older", &[], None, "f")).unwrap();
    fs::write(&g, note("newer", &[], None, "g")).unwrap();
    let embed = NoteEmbed;
    sync(store, &embed, &root).await;
    store
        .supersedes_in_tx(&[[a.clone(), f.clone()], [g.clone(), a.clone()]], None)
        .await
        .expect("supersedes");
    let ask = FixedEmbed(AtomicUsize::new(0));
    let wiki = Some(dir.path());

    // A number the question names enters at that note, in either width, with no embedding call.
    for question in [
        format!("what happened in {}?", id(1)),
        "tell me about wiki-7001".to_owned(),
    ] {
        let out = graph::query(store, &ask, wiki, &question).await.unwrap();
        assert_eq!(out.hit, format!("{a} (onto2b)"), "entry for {question}");
        let shown: Vec<(&str, &str, &str, &str, bool, bool)> = out
            .linked
            .iter()
            .map(|l| {
                (
                    l.relation.as_str(),
                    l.direction,
                    l.path.as_str(),
                    l.title.as_deref().unwrap_or(""),
                    l.decision,
                    l.handoff,
                )
            })
            .collect();
        assert_eq!(
            shown,
            vec![
                ("supersedes", "out", f.as_str(), "older", false, false),
                ("supersedes", "in", g.as_str(), "newer", false, false),
                ("mentions", "out", b.as_str(), "decided", true, false),
                ("mentions", "out", c.as_str(), "plain", false, false),
                ("mentions", "in", d.as_str(), "handover", false, true),
            ],
            "linked of {question}"
        );
        assert_eq!(out.linked_total, 5);
        assert!(!out.linked_truncated());
        assert_eq!(
            out.graph_neighbors,
            store.graph_neighbors(&a).await.unwrap(),
            "old fields keep their meaning"
        );
    }
    assert_eq!(
        ask.0.load(Ordering::SeqCst),
        0,
        "a named note needs no embedding"
    );

    // A note nobody links to has an empty list, not an error.
    let alone = graph::query(store, &ask, wiki, &id(5)).await.unwrap();
    assert!(alone.linked.is_empty() && alone.linked_total == 0);

    // No number, or a number with no note: the vector top-1, as before.
    let plain = graph::query(store, &ask, wiki, "anything at all")
        .await
        .unwrap();
    let missing = graph::query(store, &ask, wiki, "wiki-7999 anything at all")
        .await
        .unwrap();
    assert!(
        !plain.hit.is_empty(),
        "control: the vector path found a note"
    );
    assert_eq!(
        missing.hit, plain.hit,
        "an unknown number falls back to the vector top-1"
    );
    assert_eq!(missing.graph_neighbors, plain.graph_neighbors);
    assert_eq!(missing.semantic_neighbors, plain.semantic_neighbors);
    assert_eq!(
        ask.0.load(Ordering::SeqCst),
        2,
        "one embedding per vector question"
    );
    let nowhere = graph::query(store, &ask, None, &id(1)).await.unwrap();
    assert_eq!(
        nowhere.hit, plain.hit,
        "without a vault directory the number cannot be placed"
    );

    // A number with no note is said, not answered by another note in silence.
    assert!(plain.named_not_found.is_empty(), "no number, none missing");
    assert_eq!(missing.named_not_found, ["wiki-7999"], "the unknown number");
    let found = graph::query(store, &ask, wiki, &id(1)).await.unwrap();
    assert!(found.named_not_found.is_empty(), "a number with its note");
    let some = graph::query(
        store,
        &ask,
        wiki,
        &format!("wiki-7998 then {} and wiki-7999", id(1)),
    )
    .await
    .unwrap();
    assert_eq!(
        some.hit, found.hit,
        "the number that has a note is the entry"
    );
    assert_eq!(
        some.named_not_found,
        ["wiki-7998", "wiki-7999"],
        "only the numbers with no note, in question order"
    );
    let two_found = graph::query(store, &ask, wiki, &format!("{} then {}", id(2), id(1)))
        .await
        .unwrap();
    assert!(
        two_found.hit.starts_with(&b) && two_found.named_not_found.is_empty(),
        "two notes named: the first one in the question is the entry: {}",
        two_found.hit
    );
    let same_note_twice = graph::query(store, &ask, wiki, "wiki-7001 and wiki-00000007001")
        .await
        .unwrap();
    assert!(
        same_note_twice.named_not_found.is_empty(),
        "one note under two spellings is one number"
    );
    assert_eq!(
        nowhere.named_not_found,
        [id(1)],
        "no vault directory to place a number in: it is listed"
    );

    // Links to a note whose `document` row is gone (a delete that died half way leaves the
    // edges): the note is not shown and not counted, in either direction.
    let (ghost_in, ghost_out) = (path(8), path(9));
    fs::write(
        &ghost_in,
        note("ghost in", &[], None, &format!("names {}", id(1))),
    )
    .unwrap();
    fs::write(&ghost_out, note("ghost out", &[], None, "ghost out")).unwrap();
    sync(store, &embed, &root).await;
    store
        .supersedes_in_tx(&[[a.clone(), ghost_out.clone()]], None)
        .await
        .unwrap();
    let before = graph::query(store, &ask, wiki, &id(1)).await.unwrap();
    assert_eq!(
        before.linked_total, 7,
        "control: both ghosts are linked while their rows exist"
    );
    raw.drop_document_row(&ghost_in).await;
    raw.drop_document_row(&ghost_out).await;
    // Gone from the vault too, or the next sync reads them back.
    fs::remove_file(&ghost_in).unwrap();
    fs::remove_file(&ghost_out).unwrap();
    let after = graph::query(store, &ask, wiki, &id(1)).await.unwrap();
    assert_eq!(after.linked_total, 5, "a note with no row is not counted");
    assert!(
        after
            .linked
            .iter()
            .all(|l| l.path != ghost_in && l.path != ghost_out),
        "a note with no row is not shown: {:?}",
        after.linked
    );
    assert_eq!(after.linked.len(), 5);

    // The same pair linked both ways: one row per edge kind, each counted.
    let (m, n) = (path(21), path(22));
    fs::write(&m, note("m", &[], None, &format!("m names {}", id(22)))).unwrap();
    fs::write(&n, note("n", &[], None, "n")).unwrap();
    sync(store, &embed, &root).await;
    store
        .supersedes_in_tx(&[[m.clone(), n.clone()]], None)
        .await
        .unwrap();
    let pair = graph::query(store, &ask, wiki, &id(21)).await.unwrap();
    let shown: Vec<(&str, &str, &str)> = pair
        .linked
        .iter()
        .map(|l| (l.relation.as_str(), l.direction, l.path.as_str()))
        .collect();
    assert_eq!(
        shown,
        vec![
            ("supersedes", "out", n.as_str()),
            ("mentions", "out", n.as_str())
        ],
        "the same note twice, once per kind"
    );
    assert_eq!(pair.linked_total, 2);

    // A note many name: capped, total said.
    for n in 0..45_u32 {
        fs::write(
            format!("{root}/wiki-{:011}.md", 8000 + n),
            note("fan", &[], None, &format!("names {}", id(1))),
        )
        .unwrap();
    }
    sync(store, &embed, &root).await;
    let busy = graph::query(store, &ask, wiki, &id(1)).await.unwrap();
    assert_eq!(busy.linked_total, 5 + 45);
    assert_eq!(busy.linked.len(), LINKED_CAP);
    assert!(busy.linked_truncated());
    assert_eq!(
        busy.linked
            .iter()
            .take(5)
            .map(|l| l.relation.as_str())
            .collect::<Vec<_>>(),
        [
            "supersedes",
            "supersedes",
            "mentions",
            "mentions",
            "mentions"
        ],
        "the cut keeps supersedes first, then outgoing before incoming"
    );
    // The whole cut, by path: supersedes out, supersedes in, mentions out, then the notes that
    // name the entry note in path order. Computed here, so both backends meet the same list.
    let mut namers: Vec<String> = (0..45_u32)
        .map(|k| format!("{root}/wiki-{:011}.md", 8000 + k))
        .collect();
    namers.push(d.clone());
    namers.sort();
    let expected: Vec<(String, &str, String)> = [
        ("supersedes", "out", f.clone()),
        ("supersedes", "in", g.clone()),
        ("mentions", "out", b.clone()),
        ("mentions", "out", c.clone()),
    ]
    .into_iter()
    .map(|(r, dir, p)| (r.to_owned(), dir, p))
    .chain(namers.into_iter().map(|p| ("mentions".to_owned(), "in", p)))
    .take(LINKED_CAP)
    .collect();
    let got: Vec<(String, &str, String)> = busy
        .linked
        .iter()
        .map(|l| (l.relation.clone(), l.direction, l.path.clone()))
        .collect();
    assert_eq!(got, expected, "the cut list, in order");

    for n in [1, 2, 3, 4, 5, 6, 7, 8, 9, 21, 22] {
        store.delete_document(&path(n)).await.unwrap();
    }
    for n in 0..45_u32 {
        store
            .delete_document(&format!("{root}/wiki-{:011}.md", 8000 + n))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn pg_neighbors_enter_at_a_named_note_and_list_its_links() {
    if std::env::var("BORING_TEST_DATABASE_URL").is_err() {
        eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
        return;
    }
    let _serial = pg_serial();
    let (store, raw) = pg_store().await;
    scenario(&store, &raw).await;
}

#[tokio::test]
#[ignore = "needs a throwaway pg + surreal: see the run command in this file's header"]
async fn surreal_neighbors_enter_at_a_named_note_and_list_its_links() {
    let (store, raw) = surreal_store().await;
    scenario(&store, &raw).await;
}

/// The plan of one statement, as text (`EXPLAIN` goes before the closing `;`).
async fn plan_of(client: &SurrealClient, sql: &str) -> String {
    let explain = format!("{} EXPLAIN;", sql.trim_end().trim_end_matches(';'));
    client
        .run(&explain)
        .await
        .expect("explain")
        .remove(0)
        .to_string()
}

/// No read of a `neighbors` answer walks a whole table or an index of every row, on Surreal.
/// The planner turns an `INSIDE` list of 33 or more values into a table scan, which is why the
/// claim read takes 32 notes at a time; the control below shows the check can see a scan.
#[tokio::test]
#[ignore = "needs a throwaway pg + surreal: see the run command in this file's header"]
async fn surreal_neighbors_reads_walk_no_table() {
    let (_store, raw) = surreal_store().await;
    let client = match raw {
        Raw::Surreal(client) => Some(client),
        Raw::Pg(_) => None,
    }
    .expect("the Surreal fixture hands out a Surreal client");
    let paths: Vec<String> = (0..40).map(|n| format!("/vault/wiki-{n:011}.md")).collect();
    let many: Vec<String> = (0..500)
        .map(|n| format!("/vault/wiki-{n:011}.md"))
        .collect();
    let mut statements = vec![
        (
            "outgoing links",
            link_edge_sql(&paths[0], true),
            "IndexScan",
        ),
        (
            "incoming links",
            link_edge_sql(&paths[0], false),
            "IndexScan",
        ),
        ("document rows", brief_sql(&paths), "SourceExpr"),
        ("known documents", known_documents_sql(&paths), "SourceExpr"),
        (
            "known documents, a full batch",
            known_documents_sql(&many),
            "SourceExpr",
        ),
        ("decision nodes", decision_sql(&paths), "SourceExpr"),
    ];
    // 1 to 40 notes shown: every size the answer sends, in the batches it sends them in.
    for shown in [1, 5, 32, 33, 40] {
        for chunk in paths[..shown].chunks(CLAIM_BATCH) {
            statements.push(("claims", claim_sql(chunk), "IndexScan"));
        }
    }
    for (what, sql, wanted) in &statements {
        let plan = plan_of(&client, sql).await;
        for scan in ["TableScan", "DynamicScan"] {
            assert!(
                !plan.contains(scan),
                "{what} reads a whole table ({scan}): {plan}"
            );
        }
        assert!(
            plan.contains(wanted),
            "{what} does not show {wanted}: {plan}"
        );
        assert!(
            !plan.contains("starts_with"),
            "{what} filters every row it reaches by a function: {plan}"
        );
    }
    let past_the_batch = plan_of(&client, &claim_sql(&paths[..=CLAIM_BATCH])).await;
    assert!(
        past_the_batch.contains("TableScan"),
        "control: one note past the batch is a table scan: {past_the_batch}"
    );
}

/// A question that names many numbers is answered by one lookup, and the answer is what the
/// numbers say one by one: the first number that has a note is the entry, the others with no note
/// are listed in question order. Notes sit at eleven digits, the question names four.
async fn many_numbers(store: &Store) {
    let dir = tempdir().expect("vault dir");
    let root = dir.path().to_string_lossy().into_owned();
    let number = |i: u32| 3000 + i;
    let stored = |i: u32| i % 3 == 1;
    let path = |i: u32| format!("{root}/wiki-{:011}.md", number(i));
    for i in (0..500).filter(|i| stored(*i)) {
        fs::write(path(i), note(&format!("n{i}"), &[], None, "body")).unwrap();
    }
    let embed = NoteEmbed;
    sync(store, &embed, &root).await;
    let wiki = Some(dir.path());
    for count in [0_u32, 1, 33, 118, 500] {
        let question = (0..count)
            .map(|i| format!("wiki-{:04}", number(i)))
            .collect::<Vec<_>>()
            .join(" ");
        let (anchor, missing) = graph::named_anchor(store, wiki, &question).await.unwrap();
        let want_anchor = (0..count).find(|i| stored(*i)).map(path);
        let want_missing: Vec<String> = (0..count)
            .filter(|i| !stored(*i))
            .map(|i| format!("wiki-{:04}", number(i)))
            .collect();
        assert_eq!(anchor, want_anchor, "{count} numbers: the entry note");
        assert_eq!(missing, want_missing, "{count} numbers: the unanswered");
        if count >= 33 {
            let ask = FixedEmbed(AtomicUsize::new(0));
            let out = graph::query(store, &ask, wiki, &question).await.unwrap();
            assert_eq!(out.named_not_found, want_missing, "{count} numbers: answer");
            assert!(
                out.hit.starts_with(&path(1)),
                "{count} numbers: {}",
                out.hit
            );
            assert_eq!(
                ask.0.load(Ordering::SeqCst),
                0,
                "no embedding for a named note"
            );
        }
    }
    for i in (0..500).filter(|i| stored(*i)) {
        store.delete_document(&path(i)).await.unwrap();
    }
}

#[tokio::test]
async fn pg_many_numbers_in_one_question() {
    if std::env::var("BORING_TEST_DATABASE_URL").is_err() {
        eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
        return;
    }
    let _serial = pg_serial();
    let (store, _raw) = pg_store().await;
    many_numbers(&store).await;
}

#[tokio::test]
#[ignore = "needs a throwaway pg + surreal: see the run command in this file's header"]
async fn surreal_many_numbers_in_one_question() {
    let (store, _raw) = surreal_store().await;
    many_numbers(&store).await;
}
