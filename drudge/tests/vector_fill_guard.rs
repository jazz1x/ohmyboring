//! C-SUR-SAFE1: `drudge vector-fill` must not wipe a Surreal store that holds what pg lacks, and
//! `drudge vector-check` must say something true after the engine started writing Surreal directly
//! (pg is frozen from then on). Everything goes through the built binary: the refusal lives
//! between the command line and the first `REMOVE TABLE`.
//!
//! Needs a throwaway pgvector (each test makes its own database beside it) and a throwaway
//! SurrealDB (each test uses its own namespace). Run:
//!   BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!   BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \
//!   cargo test --test vector_fill_guard -- --ignored --test-threads=1
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use drudge::config::SurrealConfig;
use drudge::store::{
    EdgeChange, GraphOp, NoteChunk, NoteWrite, Store, SurrealClient, TX_RETRIES, TxPlace,
    VectorRoute, Wipe,
};
use serde_json::json;
use tokio_postgres::NoTls;

const DIM: usize = 16;
const EMB: [f32; DIM] = [0.25; DIM];

struct Rig {
    name: String,
    dsn: String,
    config: std::path::PathBuf,
    surreal: SurrealClient,
    pg: tokio_postgres::Client,
}

struct Said {
    ok: bool,
    text: String,
}

fn env(name: &str) -> String {
    std::env::var(name).expect(name)
}

impl Rig {
    /// A fresh pg database with two notes (a chunk and a claim each, one edge between them) and a
    /// Surreal namespace nobody has touched.
    async fn new(case: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("fill_guard_{case}_{nanos}");
        let admin_dsn = env("BORING_TEST_DATABASE_URL");
        let (admin, conn) = tokio_postgres::connect(&admin_dsn, NoTls).await.unwrap();
        tokio::spawn(conn);
        admin
            .batch_execute(&format!("CREATE DATABASE {name}"))
            .await
            .unwrap();
        let (server, _) = admin_dsn.rsplit_once('/').unwrap();
        let dsn = format!("{server}/{name}");
        Store::open(&dsn, DIM).await.expect("schema");
        let (pg, conn) = tokio_postgres::connect(&dsn, NoTls).await.unwrap();
        tokio::spawn(conn);
        let emb = format!("[{}]", vec!["0.25"; DIM].join(","));
        for note in ["a", "b"] {
            pg.batch_execute(&format!(
                "INSERT INTO document (source_path, origin, project, kind, tags, sha)
                   VALUES ('/w/{note}.md', 'personal', 'guard', 'note', '{{}}', 'sha');
                 INSERT INTO chunk (id, source_path, chunk_idx, origin, project, content, embedding)
                   VALUES ('/w/{note}.md#0', '/w/{note}.md', 0, 'personal', 'guard', 'text {note}', '{emb}');
                 INSERT INTO claim (subject, predicate, value, source_path, valid_from, embedding, kind, confidence)
                   VALUES ('subject-{note}', 'goal', 'a value', '/w/{note}.md', now(), '{emb}', 'decision', 'certain');
                 INSERT INTO node (id, kind, label) VALUES ('doc:/w/{note}.md', 'doc', '{note}');"
            ))
            .await
            .expect("seed pg");
        }
        pg.batch_execute(
            "INSERT INTO edge (src, dst, kind) VALUES ('doc:/w/a.md', 'doc:/w/b.md', 'about');",
        )
        .await
        .expect("seed edge");

        let url = env("BORING_TEST_SURREAL_URL");
        let surreal = json!({"url": url, "namespace": name, "database": name});
        let settings = serde_json::from_value::<SurrealConfig>(surreal.clone())
            .unwrap()
            .settings(&|k| std::env::var(k).ok())
            .unwrap();
        let config = std::env::temp_dir().join(format!("{name}.json"));
        std::fs::write(
            &config,
            json!({"schema_version": 2, "llm": {"embed_dim": DIM},
                   "vector": {"backend": "surreal", "surreal": surreal}})
            .to_string(),
        )
        .unwrap();
        Self {
            name,
            dsn,
            config,
            surreal: SurrealClient::new(settings).unwrap(),
            pg,
        }
    }

    /// The store the engine runs on once `backend=surreal`.
    async fn routed(&self) -> Store {
        Store::open(&self.dsn, DIM)
            .await
            .expect("open")
            .with_vector_route(VectorRoute::Surreal(self.surreal.clone()))
    }

    /// A fill that dies after the chunks: pg's claim table is away while it runs.
    async fn die_halfway(&self) {
        let store = Store::open(&self.dsn, DIM).await.expect("open");
        let away = "ALTER TABLE claim RENAME TO claim_away;";
        self.pg.batch_execute(away).await.unwrap();
        self.surreal.fill_from(&store).await.expect_err("dies");
        let back = "ALTER TABLE claim_away RENAME TO claim;";
        self.pg.batch_execute(back).await.unwrap();
    }

    async fn owner_edges(&self) -> usize {
        let out = self
            .surreal
            .run("SELECT VALUE cid FROM edge WHERE judge = 'owner';")
            .await
            .expect("edges");
        out[0].as_array().unwrap().len()
    }

    fn command(&self, url: &str, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_drudge"));
        command
            .args(args)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", std::env::temp_dir())
            .env("BORING_CONFIG", &self.config)
            .env("BORING_VECTOR", "on")
            .env("PG_DSN", &self.dsn)
            .env("BORING_SURREAL_URL", url)
            .env("BORING_SURREAL_PASSWORD", env("BORING_SURREAL_PASSWORD"));
        command
    }

    fn drudge_at(&self, url: &str, args: &[&str]) -> Said {
        let out = self.command(url, args).output().expect("run drudge");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        println!("--- drudge {args:?} ok={}\n{text}", out.status.success());
        Said {
            ok: out.status.success(),
            text,
        }
    }

    fn drudge(&self, args: &[&str]) -> Said {
        self.drudge_at(&env("BORING_TEST_SURREAL_URL"), args)
    }

    #[track_caller]
    fn passes(&self, args: &[&str]) -> Said {
        let said = self.drudge(args);
        assert!(said.ok, "{args:?} failed:\n{}", said.text);
        said
    }

    #[track_caller]
    fn fails(&self, args: &[&str]) -> Said {
        let said = self.drudge(args);
        assert!(!said.ok, "{args:?} passed:\n{}", said.text);
        said
    }

    async fn paths(&self) -> Vec<String> {
        let out = self
            .surreal
            .run("SELECT VALUE source_path FROM document ORDER BY source_path;")
            .await
            .expect("documents");
        serde_json::from_value(out[0].clone()).unwrap()
    }

    /// What the live engine does for a new note once `backend=surreal`.
    async fn engine_writes_note(&self, path: &str) {
        self.surreal
            .write_note(&NoteWrite {
                path,
                origin: "personal",
                project: "guard",
                kind: "note",
                title: None,
                tags: &[],
                sha: "sha-new",
                author: "owner",
                updated_us: 1_790_000_000_000_000,
                chunks: &[NoteChunk {
                    id: &format!("{path}#0"),
                    content: "written after the cutover",
                    embedding: &EMB,
                }],
                dim: DIM,
            })
            .await
            .expect("engine write");
    }

    async fn done(self) {
        let _ = std::fs::remove_file(&self.config);
        self.surreal
            .run(&format!("REMOVE NAMESPACE IF EXISTS {};", self.name))
            .await
            .expect("drop namespace");
        let Self { name, pg, .. } = self;
        drop(pg);
        let (admin, conn) = tokio_postgres::connect(&env("BORING_TEST_DATABASE_URL"), NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        admin
            .batch_execute(&format!("DROP DATABASE {name} WITH (FORCE)"))
            .await
            .expect("drop database");
    }
}

fn start_engine(rig: &Rig) -> Said {
    start_engine_at(rig, &env("BORING_TEST_SURREAL_URL"))
}

fn start_engine_at(rig: &Rig, url: &str) -> Said {
    let log = std::env::temp_dir().join(format!("{}.serve.log", rig.name));
    let err = std::fs::File::create(&log).unwrap();
    let mut child = rig
        .command(url, &["serve"])
        .env("BORING_HTTP_ADDR", "127.0.0.1:0")
        .env("BORING_BRIEF_HOUR", "99")
        .env("BORING_SYNC_DISABLED", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::from(err))
        .spawn()
        .expect("spawn serve");
    let mut ok = false;
    for _ in 0..1200 {
        ok = std::fs::read_to_string(&log)
            .unwrap()
            .contains("[serve] listening on");
        if ok || child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
    let text = std::fs::read_to_string(&log).unwrap();
    let _ = std::fs::remove_file(&log);
    println!("--- drudge serve listening={ok}\n{text}");
    Said { ok, text }
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn the_engine_does_not_start_on_a_store_never_filled_or_half_filled() {
    let rig = Rig::new("unfilled").await;
    let never = start_engine(&rig);
    assert!(
        !never.ok && never.text.contains("vector-fill"),
        "never filled: {}",
        never.text
    );
    rig.die_halfway().await;
    let half = start_engine(&rig);
    assert!(
        !half.ok && half.text.contains("vector-fill"),
        "half filled: {}",
        half.text
    );
    rig.passes(&["vector-fill"]);
    let filled = start_engine(&rig);
    assert!(filled.ok, "control: {}", filled.text);
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_new_install_with_nothing_to_copy_starts_and_starts_again() {
    let rig = Rig::new("fresh").await;
    rig.pg
        .batch_execute(
            "DELETE FROM claim; DELETE FROM document; DELETE FROM edge; DELETE FROM node;",
        )
        .await
        .unwrap();
    let first = start_engine(&rig);
    assert!(first.ok, "{}", first.text);
    rig.engine_writes_note("/w/new.md").await;
    let again = start_engine(&rig);
    assert!(again.ok, "after the engine wrote: {}", again.text);
    let state = rig
        .surreal
        .run("SELECT VALUE state FROM vector_meta:fill;")
        .await
        .unwrap();
    assert_eq!(state[0][0], "done", "the store says it is complete");
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_store_holding_rows_pg_lacks_is_not_filled_over_at_startup() {
    let rig = Rig::new("lastcopy").await;
    rig.passes(&["vector-fill"]);
    rig.pg
        .batch_execute(
            "DELETE FROM claim; DELETE FROM document; DELETE FROM edge; DELETE FROM node;",
        )
        .await
        .unwrap();
    rig.surreal.run("DELETE vector_meta:fill;").await.unwrap();

    let said = start_engine(&rig);

    assert_eq!(
        rig.paths().await,
        ["/w/a.md", "/w/b.md"],
        "the start emptied the only copy"
    );
    assert!(!said.ok && said.text.contains("채움 표시"), "{}", said.text);
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn sync_does_not_write_a_store_never_filled() {
    let rig = Rig::new("nosync").await;
    let vault = tempfile::tempdir().unwrap();
    std::fs::create_dir(vault.path().join("wiki")).unwrap();
    let sync = || {
        let out = rig
            .command(&env("BORING_TEST_SURREAL_URL"), &["sync"])
            .env("BORING_VAULT_DIR", vault.path())
            .output()
            .expect("run sync");
        Said {
            ok: out.status.success(),
            text: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    };

    let never = sync();
    assert!(
        !never.ok && never.text.contains("채움 표시"),
        "never filled: {}",
        never.text
    );
    rig.passes(&["vector-fill"]);
    let filled = sync();
    assert!(filled.ok, "control: {}", filled.text);
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn an_unreachable_surreal_is_named_as_the_startup_check() {
    let rig = Rig::new("unreachable").await;
    let said = start_engine_at(&rig, "http://127.0.0.1:1");
    assert!(
        !said.ok && said.text.contains("시작 검사") && said.text.contains("boring-surreal"),
        "{}",
        said.text
    );
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_fill_that_does_not_match_pg_does_not_open_the_store() {
    let rig = Rig::new("differs").await;
    let mut fill = rig
        .command(&env("BORING_TEST_SURREAL_URL"), &["vector-fill"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    let started = "SELECT VALUE state FROM vector_meta:fill;";
    while !matches!(rig.surreal.run(started).await, Ok(v) if v[0][0] == "running") {
        assert!(fill.try_wait().unwrap().is_none(), "ended before the copy");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    rig.pg
        .batch_execute("BEGIN; LOCK TABLE claim IN ACCESS EXCLUSIVE MODE;")
        .await
        .unwrap();
    let waiting = "SELECT count(*) FROM pg_locks WHERE NOT granted AND relation = 'claim'::regclass
                   AND database = (SELECT oid FROM pg_database WHERE datname = current_database())";
    while rig
        .pg
        .query_one(waiting, &[])
        .await
        .unwrap()
        .get::<_, i64>(0)
        == 0
    {
        assert!(
            fill.try_wait().unwrap().is_none(),
            "the fill ended before the claims: nothing was tested"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    rig.surreal
        .run("DELETE type::record('document', '/w/a.md');")
        .await
        .expect("lose a copied row");
    rig.pg.batch_execute("COMMIT;").await.unwrap();
    let out = fill.wait_with_output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success() && text.contains("DIFFERENT"),
        "{text}"
    );

    let state = rig.surreal.run(started).await.unwrap();
    assert_eq!(state[0][0], "running", "a mismatched copy is not complete");
    let said = start_engine(&rig);
    assert!(!said.ok, "{}", said.text);
    rig.done().await;
}

/// The data loss: a note written only into Surreal after the cutover, then `vector-fill`.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn vector_fill_keeps_a_note_the_engine_wrote_after_the_cutover() {
    let rig = Rig::new("live").await;
    rig.passes(&["vector-fill"]);
    rig.passes(&["vector-check"]);
    rig.engine_writes_note("/w/new.md").await;

    let check = rig.drudge(&["vector-check"]);
    let fill = rig.drudge(&["vector-fill"]);
    assert_eq!(
        rig.paths().await,
        ["/w/a.md", "/w/b.md", "/w/new.md"],
        "vector-fill wiped the note that exists only in Surreal"
    );
    assert!(!fill.ok, "a refusal is a failure: {}", fill.text);
    assert!(
        fill.text.contains("pg 에 없는 행: document 1 · chunk 1")
            && fill.text.contains("엔진이 직접 쓴 흔적: document 1"),
        "the refusal names the counts: {}",
        fill.text
    );
    assert!(check.ok, "red for pg standing still: {}", check.text);
    assert!(
        check.text.contains("전환 뒤") && !check.text.contains("DIFFERENT"),
        "{}",
        check.text
    );

    let forced = rig.drudge(&["vector-fill", "--discard-surreal-writes"]);
    assert!(forced.ok, "{}", forced.text);
    assert_eq!(rig.paths().await, ["/w/a.md", "/w/b.md"], "the override");
    rig.done().await;
}

/// The other things a wipe would lose, one at a time: each must refuse and leave the store alone.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn vector_fill_refuses_each_kind_of_thing_pg_does_not_hold() {
    // A note the engine deleted: every key left is in pg too, and a refill would bring it back.
    let rig = Rig::new("deleted").await;
    rig.passes(&["vector-fill"]);
    rig.surreal.delete_note("/w/b.md").await.expect("delete");
    rig.fails(&["vector-fill"]);
    assert_eq!(rig.paths().await, ["/w/a.md"], "the deletion stands");
    rig.done().await;

    // An edge only: marked as an engine write, so nobody is told pg may have dropped it.
    let rig = Rig::new("edge").await;
    rig.passes(&["vector-fill"]);
    let edge = GraphOp::edge("doc:/w/b.md", "doc:/w/a.md", "supersedes", Some("owner"));
    rig.surreal.graph_write(&[edge]).await.expect("edge");
    let said = rig.drudge(&["vector-fill"]);
    assert!(
        !said.ok
            && said.text.contains("pg 에 없는 행: edge 1")
            && !said.text.contains("pg 에서 지워졌을 수 있음"),
        "{}",
        said.text
    );
    rig.done().await;

    // pg lost a note after a finished fill (restored from an older dump, say).
    let rig = Rig::new("pglost").await;
    rig.passes(&["vector-fill"]);
    rig.pg
        .batch_execute(
            "DELETE FROM claim WHERE source_path = '/w/b.md';
             DELETE FROM document WHERE source_path = '/w/b.md';",
        )
        .await
        .unwrap();
    let check = rig.drudge(&["vector-check"]);
    assert!(
        !check.ok && check.text.contains("DIFFERENT"),
        "{}",
        check.text
    );
    let said = rig.drudge(&["vector-fill"]);
    assert!(
        !said.ok
            && said.text.contains("pg 에서 지워졌을 수 있음")
            && said
                .text
                .contains("pg 에 없는 행: document 1 · chunk 1 · claim_row 1"),
        "no engine mark: the refusal says pg may have dropped them, with counts: {}",
        said.text
    );
    assert_eq!(rig.paths().await, ["/w/a.md", "/w/b.md"]);
    rig.done().await;
}

/// Before the cutover: a fill that died halfway is simply run again, also when pg (still live)
/// dropped a note in between; a finished fill with nothing to lose can be repeated too.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_fill_that_died_halfway_runs_again_without_the_override() {
    let rig = Rig::new("partial").await;
    rig.die_halfway().await;
    rig.pg
        .batch_execute(
            "DELETE FROM claim WHERE source_path = '/w/b.md';
             DELETE FROM document WHERE source_path = '/w/b.md';",
        )
        .await
        .unwrap();
    assert_eq!(rig.paths().await, ["/w/a.md", "/w/b.md"], "half a copy");
    rig.fails(&["vector-check"]); // half a copy is not level

    let again = rig.drudge(&["vector-fill"]);
    assert!(again.ok, "{}", again.text);
    assert_eq!(rig.paths().await, ["/w/a.md"]);
    rig.passes(&["vector-fill"]); // a repeat loses nothing
    rig.done().await;

    // The same half copy, but the engine started writing on it: no longer a mere copy.
    let rig = Rig::new("partial_live").await;
    rig.die_halfway().await;
    rig.engine_writes_note("/w/new.md").await;
    rig.fails(&["vector-fill"]);
    let check = rig.drudge(&["vector-check"]);
    assert!(
        !check.ok && check.text.contains("채우기가 끝나지 않은"),
        "{}",
        check.text
    );
    rig.done().await;
}

const A: &str = "/w/a.md";

/// A filled rig with graph rows to change, and the store the live engine would use on it.
async fn live(case: &str) -> (Rig, Store) {
    let rig = Rig::new(case).await;
    rig.pg
        .batch_execute(
            "INSERT INTO node (id, kind, label) VALUES ('session:old', 'session', 't0'),
               ('concept:c', 'concept', 'c');
             INSERT INTO edge (src, dst, kind, judge) VALUES
               ('session:old', 'doc:/w/a.md', 'used', 'inferred'),
               ('doc:/w/a.md', 'doc:/w/b.md', 'supersedes', 'inferred'),
               ('doc:/w/a.md', 'concept:c', 'about', NULL),
               ('session:old', 'doc:/w/a.md', 'handed', NULL);",
        )
        .await
        .expect("seed graph");
    rig.passes(&["vector-fill"]);
    let store = rig.routed().await;
    (rig, store)
}

/// The owner's verdict on what a session used, as the `verdict` tool records it.
async fn owner_verdict(store: &Store, session: &str, used: &[&str], contested: &[&str]) {
    let own = |paths: &[&str]| paths.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
    let mut conn = store.conn().await.unwrap();
    let tx = conn.transaction().await.unwrap();
    Store::record_consumption_with(
        store.doc_lookup(),
        &tx,
        session,
        "t1",
        &own(used),
        &own(contested),
        &[],
        Some("owner"),
    )
    .await
    .expect("verdict");
    tx.commit().await.unwrap();
}

/// Every way the engine changes the graph alone, each on a fresh fill: none may leave the store
/// looking like a mere copy of pg. Two controls change nothing and must leave no mark.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn every_graph_write_of_the_engine_is_marked() {
    const WRITES: [&str; 11] = [
        "similar edges replaced (C-CONCEPT-SIMILAR1)",
        "verdict on a new session",
        "judge of an existing used edge raised to owner",
        "handed to a new session",
        "handed again to the same session",
        "semantic edges of a note deleted",
        "every edge at a node deleted",
        "node label only",
        "orphan concept collected",
        "nodes deleted with their edges",
        "ingested_us only",
    ];
    let mut unmarked = Vec::new();
    for (i, what) in WRITES.iter().enumerate() {
        let (rig, store) = live(&format!("mark{i}")).await;
        let c = &rig.surreal;
        assert!(!c.engine_marks().await.unwrap().any(), "before: {what}");
        match i {
            0 => {
                let links = [("concept:c".to_owned(), "concept:d".to_owned())];
                assert_eq!(
                    c.replace_edges_of_kind("similar", &links).await.unwrap(),
                    (1, 0)
                );
            }
            1 => owner_verdict(&store, "fresh", &[A], &[]).await,
            2 => owner_verdict(&store, "old", &[A], &[]).await,
            3 => drop(
                store
                    .handover_in_tx("n", "t", &[A.to_owned()])
                    .await
                    .unwrap(),
            ),
            4 => drop(
                store
                    .handover_in_tx("old", "t9", &[A.to_owned()])
                    .await
                    .unwrap(),
            ),
            5 => store.clear_semantic_edges(A).await.unwrap(),
            6 => {
                let id = "session:old".to_owned();
                c.graph_write(&[GraphOp::DeleteEdgesAt { id }])
                    .await
                    .unwrap();
            }
            7 => c
                .graph_write(&[GraphOp::node("concept:c", "concept", "renamed", None)])
                .await
                .unwrap(),
            8 => {
                c.run("DELETE edge WHERE dst = 'concept:c';").await.unwrap();
                assert_eq!(c.gc_orphan_entities().await.unwrap(), (0, 1));
            }
            9 => {
                let ids = ["concept:c".to_owned()];
                assert_eq!(c.delete_nodes_with_edges(&ids).await.unwrap(), 1);
            }
            _ => c
                .bump_ingested_if_edges_changed(
                    A,
                    &[("uses".into(), "tool:q".into())],
                    EdgeChange::Replaced,
                )
                .await
                .unwrap(),
        }
        let marks = c.engine_marks().await.unwrap();
        println!("graph write | {what} | marked={}", marks.any());
        if !marks.any() {
            unmarked.push(*what);
        }
        rig.done().await;
    }
    println!("marked {}/{}", WRITES.len() - unmarked.len(), WRITES.len());
    assert!(unmarked.is_empty(), "left no mark: {unmarked:?}");

    let (rig, store) = live("markless").await;
    assert_eq!(rig.surreal.gc_orphan_entities().await.unwrap(), (0, 0));
    store.catch_up_surreal().await.unwrap();
    store.copy_logs_surreal().await.unwrap();
    assert!(
        !rig.surreal.engine_marks().await.unwrap().any(),
        "a pass that changed nothing must not block the next fill"
    );
    rig.done().await;
}

/// An owner verdict is graph rows only. Raised on an edge the fill copied, every key is in pg too.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn vector_fill_keeps_an_owner_verdict_on_an_edge_pg_also_has() {
    let (rig, store) = live("judge").await;
    owner_verdict(&store, "old", &[A], &[]).await;
    let fill = rig.drudge(&["vector-fill"]);
    assert_eq!(rig.owner_edges().await, 1, "the owner's verdict was wiped");
    assert!(!fill.ok, "{}", fill.text);
    rig.done().await;
}

/// The fill died, the engine came up on the half copy and wrote graph rows alone.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn vector_fill_keeps_an_owner_verdict_written_on_a_half_copy() {
    let rig = Rig::new("half").await;
    rig.die_halfway().await;
    let store = rig.routed().await;
    store.catch_up_surreal().await.expect("engine start");
    owner_verdict(&store, "fresh", &[A], &["/w/b.md"]).await;

    let check = rig.drudge(&["vector-check"]);
    let fill = rig.drudge(&["vector-fill"]);
    assert_eq!(
        rig.owner_edges().await,
        2,
        "the owner's verdicts were wiped"
    );
    assert!(!fill.ok && !check.ok, "{}\n{}", fill.text, check.text);
    for said in [&check.text, &fill.text] {
        assert!(
            said.contains("채우기가 끝나지 않은")
                && said.contains("docker compose stop boring-drudge")
                && said.contains("make backup-surreal"),
            "the way out is named in order: {said}"
        );
    }
    rig.done().await;
}

/// The guard passed, then the engine wrote while the rows were being copied. The pg lock holds the
/// fill at its claims, so the write lands inside the copy on every run.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_write_during_the_copy_fails_the_fill() {
    let rig = Rig::new("race").await;
    rig.pg
        .batch_execute(
            "INSERT INTO node (id, kind, label)
               SELECT 'session:' || g, 'session', 't' FROM generate_series(1, 6000) g;",
        )
        .await
        .unwrap();
    let mut fill = rig
        .command(&env("BORING_TEST_SURREAL_URL"), &["vector-fill"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    let started = "SELECT VALUE state FROM vector_meta:fill;";
    while !matches!(rig.surreal.run(started).await, Ok(v) if v[0][0] == "running") {
        assert!(fill.try_wait().unwrap().is_none(), "ended before the copy");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    rig.pg
        .batch_execute("BEGIN; LOCK TABLE claim IN ACCESS EXCLUSIVE MODE;")
        .await
        .unwrap();
    // `running` is set before the tables are defined again, and a write in that gap fails loudly.
    // Once the fill waits for the claims, every table is there and the edges are copied.
    let waiting = "SELECT count(*) FROM pg_locks WHERE NOT granted AND relation = 'claim'::regclass
                   AND database = (SELECT oid FROM pg_database WHERE datname = current_database())";
    while rig
        .pg
        .query_one(waiting, &[])
        .await
        .unwrap()
        .get::<_, i64>(0)
        == 0
    {
        assert!(
            fill.try_wait().unwrap().is_none(),
            "the fill ended before any write: nothing was tested"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let edge = GraphOp::edge("doc:/w/a.md", "doc:/w/b.md", "about", Some("owner"));
    rig.surreal.graph_write(&[edge]).await.expect("live write");
    assert!(fill.try_wait().unwrap().is_none(), "the copy was running");
    rig.pg.batch_execute("COMMIT;").await.unwrap();
    let out = fill.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "a raced fill reported success");
    assert!(text.contains("채우는 동안 엔진이"), "{text}");
    // The store stays red and is not refilled silently.
    rig.fails(&["vector-check"]);
    rig.fails(&["vector-fill"]);
    rig.done().await;
}

/// The guard saw nothing to lose, then the engine wrote, then the wipe: it is called off and the
/// store is as the engine left it, whether the copy there was finished or had died. Each of the
/// four kinds of mark alone is enough.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_wipe_called_off_leaves_the_store_as_it_was() {
    const ALL: &str =
        "SELECT * FROM vector_meta, document, node, edge, claim_row, claim_gone, claim
                       ORDER BY id; INFO FOR DB;";
    for died in [false, true] {
        for write in [
            "UPSERT vector_meta:graph SET dirty = 1; UPDATE edge SET judge = 'owner';",
            "UPDATE document SET via = 'surreal' WHERE source_path = '/w/a.md';",
            "UPSERT claim_row:x SET cid = 'x', subject = 's', predicate = 'p', value = 'v',
               source_path = '/w/a.md', valid_from_us = 1, kind = 'fact', confidence = 'certain',
               era = 'unanchored', via = 'surreal';",
            "DEFINE TABLE IF NOT EXISTS claim_gone; UPSERT claim_gone:x SET cid = 'x';",
        ] {
            let rig = Rig::new("calledoff").await;
            if died {
                rig.die_halfway().await;
            } else {
                rig.passes(&["vector-fill"]);
            }
            let store = Store::open(&rig.dsn, DIM).await.expect("open");
            assert!(!rig.surreal.wipe_loss(&store).await.unwrap().blocks());
            rig.surreal.run(write).await.expect(write);
            let before = rig.surreal.run(ALL).await.unwrap();

            let said = rig.surreal.fill_with(&store, Wipe::Unwritten).await;
            let said = format!("{:#}", said.expect_err(write));
            assert!(
                said.contains("비우기 전에 엔진이") && said.contains("--discard-surreal-writes"),
                "{said}"
            );
            assert_eq!(rig.surreal.run(ALL).await.unwrap(), before, "{write}");
            rig.fails(&["vector-fill"]); // the next fill refuses too
            rig.done().await;
        }
    }
}

/// A write that is open while the wipe commits. One that changes a row the wipe deletes is told so
/// (the engine sends it again, into the copy); one that only adds a row outlives the wipe, marked.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_write_overlapping_the_wipe_is_seen() {
    let verdict = "UPDATE edge SET judge = 'owner' WHERE kind = 'about';
                   IF !record::exists(vector_meta:graph) { UPSERT vector_meta:graph SET dirty = 1; };";
    let new_row = "UPSERT document:z SET cid = 'z', source_path = '/w/z.md', origin = 'personal',
                     project = 'guard', kind = 'note', tags = [], sha = 's', extracted_sha = 's',
                     updated_us = 1, author = 'owner', via = 'surreal';";
    for (write, meets_the_wipe) in [(verdict, true), (new_row, false)] {
        let rig = Rig::new("overlap").await;
        rig.passes(&["vector-fill"]);
        let store = Store::open(&rig.dsn, DIM).await.expect("open");
        let writer = rig.surreal.clone();
        let slow = format!("BEGIN; {write} SLEEP 1500ms; COMMIT;");
        let open = tokio::spawn(async move { writer.run(&slow).await });
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        let filled = rig.surreal.fill_with(&store, Wipe::Unwritten).await;
        let wrote = open.await.unwrap();
        println!("overlap: wrote={wrote:?} filled={}", filled.is_ok());
        if meets_the_wipe {
            wrote.expect_err("a row the wipe deletes: not taken");
            let alone = format!("BEGIN; {write} COMMIT;");
            rig.surreal
                .run(&alone)
                .await
                .expect("taken when sent again");
            assert_eq!(rig.owner_edges().await, 1);
        } else {
            wrote.expect("a new row meets nothing");
            let rows = "SELECT VALUE source_path FROM document WITH NOINDEX;";
            let kept = rig.surreal.run(rows).await.expect("documents").remove(0);
            let mut kept: Vec<String> = serde_json::from_value(kept).unwrap();
            kept.sort();
            assert_eq!(kept, ["/w/a.md", "/w/b.md", "/w/z.md"]);
            assert!(rig.surreal.engine_marks().await.unwrap().any());
        }
        rig.done().await;
    }
}

/// The built command, stopped between its guard and its wipe by a lock in pg.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_verdict_between_the_guard_and_the_wipe_is_kept() {
    let rig = Rig::new("gap").await;
    rig.pg
        .batch_execute(
            "INSERT INTO node (id, kind, label)
               SELECT 'session:' || g, 'session', 't' FROM generate_series(1, 2000) g;
             INSERT INTO edge (src, dst, kind, judge)
               SELECT 'session:' || g, 'doc:/w/a.md', 'used', 'inferred'
                 FROM generate_series(1, 2000) g;",
        )
        .await
        .unwrap();
    rig.passes(&["vector-fill"]);
    // Inside a transaction pg_stat_activity answers from its first reading until it is cleared.
    let count = async |sql: &str| {
        let clear = "SELECT pg_stat_clear_snapshot();";
        rig.pg.batch_execute(clear).await.unwrap();
        rig.pg.query_one(sql, &[]).await.unwrap().get::<_, i64>(0)
    };
    // The guard's last read of pg is the claim keys; the fill's first is the chunks' projects.
    let guard_left_pg = "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database()
                           AND pid <> pg_backend_pid()
                           AND query LIKE 'SELECT subject, predicate, %FROM claim;'";
    let held = "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database()
                  AND wait_event_type = 'Lock'";
    let in_the_gap = format!("{held} AND query LIKE 'SELECT DISTINCT c.project%'");
    let pause = || tokio::time::sleep(std::time::Duration::from_millis(2));
    // A lap whose lock came too late is an undisturbed refill: try again.
    let mut met = false;
    for _ in 0..20 {
        let mut fill = rig
            .command(&env("BORING_TEST_SURREAL_URL"), &["vector-fill"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        while count(guard_left_pg).await == 0 && fill.try_wait().unwrap().is_none() {
            pause().await;
        }
        let lock = "BEGIN; LOCK TABLE chunk IN ACCESS EXCLUSIVE MODE;";
        rig.pg.batch_execute(lock).await.unwrap();
        while count(held).await == 0 && fill.try_wait().unwrap().is_none() {
            pause().await;
        }
        met = count(&in_the_gap).await == 1;
        if met {
            let edge = GraphOp::edge("session:7", "doc:/w/a.md", "used", Some("owner"));
            rig.surreal.graph_write(&[edge]).await.expect("verdict");
        }
        rig.pg.batch_execute("COMMIT;").await.unwrap();
        let out = fill.wait_with_output().unwrap();
        if met {
            let said = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "filled over a verdict: {said}");
            assert!(said.contains("비우기 전에 엔진이"), "{said}");
            assert_eq!(rig.owner_edges().await, 1, "the verdict was wiped");
            break;
        }
    }
    assert!(met, "no lap stopped in the gap: nothing was tested");
    rig.done().await;
}

/// The refill writes over the old chunk tables: what pg changed, moved to another project or
/// dropped since is so here too, in the rows and in the indexes, and a vector index left by another
/// embedding model is replaced.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_refill_leaves_no_old_chunk_behind() {
    let refill = ["vector-fill", "--discard-surreal-writes"];
    let rig = Rig::new("over").await;
    let read = async |sql: &str| rig.surreal.run(sql).await.unwrap().remove(0);
    let with_word = async |word: &str| {
        read(&format!(
            "SELECT VALUE cid FROM chunk WHERE content @@ '{word}';"
        ))
        .await
    };
    let change = async |sql: &str| {
        rig.pg.batch_execute(sql).await.unwrap();
        let said = rig.drudge(&refill);
        assert!(said.ok, "{}", said.text);
    };
    change("UPDATE chunk SET project = 'old' WHERE source_path = '/w/b.md';").await;
    assert_eq!(with_word("b").await, json!(["/w/b.md#0"]));

    change(
        "UPDATE chunk SET content = 'newer words' WHERE source_path = '/w/a.md';
         UPDATE chunk SET project = 'guard' WHERE source_path = '/w/b.md';",
    )
    .await;
    assert_eq!(with_word("a").await, json!([]));
    assert_eq!(with_word("newer").await, json!(["/w/a.md#0"]));
    let tables = read("INFO FOR DB;").await["tables"].to_string();
    assert!(!tables.contains("chunk_p_old"), "{tables}");

    change(
        "INSERT INTO chunk (id, source_path, chunk_idx, origin, project, content, embedding)
           SELECT id || 'x', source_path, 1, origin, 'other', content, embedding FROM chunk
             WHERE source_path = '/w/a.md';
         UPDATE chunk SET project = 'other' WHERE source_path = '/w/b.md';",
    )
    .await;
    change("DELETE FROM chunk WHERE id = '/w/a.md#0x';").await;
    let keys = "SELECT VALUE cid FROM ";
    for (table, left) in [
        ("chunk", json!(["/w/a.md#0", "/w/b.md#0"])),
        ("chunk_p_guard", json!(["/w/a.md#0"])),
        ("chunk_p_other", json!(["/w/b.md#0"])),
    ] {
        assert_eq!(read(&format!("{keys}{table};")).await, left, "{table}");
        rig.surreal
            .run(&format!(
                "DELETE {table}; REMOVE INDEX {table}_embedding ON {table};
                 DEFINE INDEX {table}_embedding ON {table} FIELDS embedding
                   HNSW DIMENSION 8 DIST COSINE TYPE F32 EFC 64 M 16;"
            ))
            .await
            .unwrap();
    }
    change("SELECT 1;").await;
    for table in ["chunk", "chunk_p_guard", "chunk_p_other"] {
        let info = read(&format!("INFO FOR TABLE {table};")).await;
        let indexes = info["indexes"].to_string();
        assert!(
            indexes.contains("HNSW DIMENSION 16 ") && indexes.matches(" HNSW ").count() == 1,
            "{indexes}"
        );
    }
    rig.done().await;
}

/// A record delete costs time for every table of the database, and `REMOVE TABLE` of a full table
/// frees every row in memory. So a refill writes over `node`, `edge` and `claim`, and deletes only
/// the rows pg lacks.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_refill_writes_over_graph_and_claim_rows_and_deletes_only_what_pg_lacks() {
    let rig = Rig::new("overwrite").await;
    rig.passes(&["vector-fill"]);
    let tables = ["node", "edge", "claim"];
    let count = |table: &'static str| {
        let surreal = rig.surreal.clone();
        async move {
            surreal
                .run(&format!("RETURN count(SELECT VALUE cid FROM {table});"))
                .await
                .unwrap()[0]
                .as_u64()
                .unwrap()
        }
    };
    let mut held = Vec::new();
    for table in tables {
        let n = count(table).await;
        assert!(n > 0, "{table} is empty before the refill");
        held.push(n);
        rig.surreal
            .run(&format!(
                "LET $r = (SELECT * OMIT id FROM ONLY {table} LIMIT 1);
                 UPSERT type::record('{table}', 'zz-extra')
                   CONTENT object::extend($r, {{ cid: 'zz-extra' }});
                 DEFINE EVENT zz_gone ON TABLE {table} WHEN $event = 'DELETE'
                   THEN (UPSERT type::record('zz_gone', '{table}') SET n = (n ?? 0) + 1);"
            ))
            .await
            .unwrap();
    }
    rig.passes(&["vector-fill", "--discard-surreal-writes"]);
    for (table, n) in tables.into_iter().zip(held) {
        let gone = rig
            .surreal
            .run(&format!(
                "RETURN type::record('zz_gone', '{table}').n ?? 0;"
            ))
            .await
            .unwrap()[0]
            .clone();
        assert_eq!(gone, json!(1), "{table}: only the row pg lacks is deleted");
        assert_eq!(count(table).await, n, "{table}: rows after the refill");
    }
    rig.done().await;
}

impl Rig {
    /// Leaves the text index defined and its build at `indexing`, `per_chunk` for each chunk: ten
    /// minutes is what a server killed half way leaves (defined, not ready, not moving).
    async fn slow_text_index(&self, per_chunk: &str) {
        self.surreal
            .run(&format!(
                "DEFINE FUNCTION OVERWRITE fn::slow($s: string) {{ SLEEP {per_chunk}; RETURN $s }};
                 DEFINE ANALYZER OVERWRITE omb_simple FUNCTION fn::slow TOKENIZERS blank, punct
                   FILTERS lowercase;
                 REMOVE INDEX chunk_content_ft ON chunk;"
            ))
            .await
            .unwrap();
        self.surreal
            .run(
                "DEFINE INDEX chunk_content_ft ON chunk FIELDS content
                   FULLTEXT ANALYZER omb_simple BM25 CONCURRENTLY;",
            )
            .await
            .unwrap();
        // On rocksdb the build is at `cleaning` first.
        self.until_build("chunk", "chunk_content_ft", "indexing")
            .await;
    }

    async fn until_build(&self, table: &str, index: &str, status: &str) {
        for _ in 0..50 {
            if self.build(table, index).await == json!(status) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(self.build(table, index).await, json!(status), "{index}");
    }

    /// A build that ends in `error`: the rows have another dimension.
    async fn dead_vector_index(&self, table: &str, index: &str) {
        let define = format!(
            "DEFINE INDEX {index} ON {table} FIELDS embedding
               HNSW DIMENSION 8 DIST COSINE TYPE F32 EFC 64 M 16 CONCURRENTLY;"
        );
        self.surreal.run(&define).await.unwrap();
        self.until_build(table, index, "error").await;
    }

    async fn build(&self, table: &str, index: &str) -> serde_json::Value {
        let info = format!("INFO FOR INDEX {index} ON {table};");
        self.surreal.run(&info).await.unwrap()[0]["building"]["status"].clone()
    }

    /// Names of the chunk table's vector and text indexes. They and the plain ones, all there,
    /// are ready.
    async fn ready_indexes(&self, table: &str) -> Vec<String> {
        let info = format!("INFO FOR TABLE {table};");
        let info = self.surreal.run(&info).await.unwrap().remove(0);
        let mut names: Vec<String> = info["indexes"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        for name in &names {
            assert_eq!(self.build(table, name).await, json!("ready"), "{name}");
        }
        let mut plain = vec!["source_path", "updated"];
        if table == "chunk" {
            plain.push("project");
        }
        for name in plain.iter().map(|suffix| format!("{table}_{suffix}")) {
            assert!(names.contains(&name), "{name}: {names:?}");
            names.retain(|n| *n != name);
        }
        names
    }
}

/// A store filled by an older engine lacks the indexes that came later, and its chunk tables are
/// written over, not laid down anew: the next fill builds them there and leaves the others alone.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_refill_builds_the_plain_indexes_an_older_store_lacks() {
    let rig = Rig::new("older").await;
    rig.passes(&["vector-fill"]);
    let older = "REMOVE INDEX chunk_project ON chunk; REMOVE INDEX chunk_updated ON chunk;
                 REMOVE INDEX chunk_p_guard_updated ON chunk_p_guard;
                 DEFINE INDEX chunk_p_guard_updated ON chunk_p_guard FIELDS cid;
                 REMOVE INDEX claim_project ON claim; REMOVE INDEX claim_anchor ON claim;";
    rig.surreal.run(older).await.unwrap();
    rig.passes(&["vector-fill"]);

    let chunk = ["chunk_content_ft", "chunk_embedding"];
    assert_eq!(rig.ready_indexes("chunk").await, chunk);
    assert_eq!(
        rig.ready_indexes("chunk_p_guard").await,
        ["chunk_p_guard_embedding"]
    );
    let guard = rig.surreal.run("INFO FOR TABLE chunk_p_guard;").await;
    let on = &guard.unwrap()[0]["indexes"]["chunk_p_guard_updated"];
    assert!(on.as_str().unwrap().contains("doc_updated_us"), "{on}");
    for index in ["claim_project", "claim_anchor", "claim_embedding"] {
        assert_eq!(rig.build("claim", index).await, json!("ready"), "{index}");
    }
    // `initial` is the rows a build found: none when the index came with the empty table.
    for (index, rows) in [("chunk_source_path", 0), ("chunk_updated", 2)] {
        let info = format!("INFO FOR INDEX {index} ON chunk;");
        let info = rig.surreal.run(&info).await.unwrap().remove(0);
        assert_eq!(info["building"]["initial"], json!(rows), "{index}");
    }
    rig.done().await;
}

/// A server killed while it built an index leaves the definition and a build standing still: the
/// check says so although the rows are equal, and the next fill builds it anew.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_build_a_killed_server_left_is_built_anew_by_the_next_fill() {
    let rig = Rig::new("stuck").await;
    rig.passes(&["vector-fill"]);
    rig.slow_text_index("10m").await;
    rig.dead_vector_index("chunk", "chunk_embedding_g1").await;
    let project = "REMOVE INDEX chunk_p_guard_embedding ON chunk_p_guard;";
    rig.surreal.run(project).await.unwrap();
    rig.dead_vector_index("chunk_p_guard", "chunk_p_guard_embedding_g1")
        .await;

    let check = rig.fails(&["vector-check"]);
    for stuck in [
        "chunk.chunk_content_ft: 짓다 멈춤",
        "chunk.chunk_embedding_g1: 짓다 멈춤",
        "chunk_p_guard.chunk_p_guard_embedding_g1: 짓다 멈춤",
    ] {
        assert!(check.text.contains(stuck), "{stuck}\n{}", check.text);
    }

    let fill = rig.passes(&["vector-fill"]);
    assert!(
        !fill.text.contains("짓다 죽은"),
        "they went before the copy, not after a wait behind it: {}",
        fill.text
    );
    let chunk = ["chunk_content_ft", "chunk_embedding"];
    assert_eq!(rig.ready_indexes("chunk").await, chunk);
    assert_eq!(rig.ready_indexes("chunk_p_guard").await.len(), 1);
    let found = "SELECT VALUE cid FROM chunk WHERE content @@ 'text' ORDER BY cid;";
    let found = rig.surreal.run(found).await.unwrap().remove(0);
    assert_eq!(found, json!(["/w/a.md#0", "/w/b.md#0"]));
    rig.passes(&["vector-check"]);

    let gone = "REMOVE INDEX chunk_content_ft ON chunk;";
    rig.surreal.run(gone).await.unwrap();
    let check = rig.fails(&["vector-check"]).text;
    assert!(check.contains("chunk: FULLTEXT 인덱스 없음"), "{check}");
    rig.done().await;
}

/// The engine may meet a build at work: that one it waits for, a dead one it replaces.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn the_engine_replaces_a_dead_build_and_waits_for_one_at_work() {
    let rig = Rig::new("atwork").await;
    let many = "INSERT INTO chunk (id, source_path, chunk_idx, origin, project, content, embedding)
                  SELECT source_path || '#' || g, source_path, g, origin, project, 'more', embedding
                    FROM chunk, generate_series(1, 1500) g WHERE source_path = '/w/a.md';";
    rig.pg.batch_execute(many).await.unwrap();
    let spoil = async {
        let copied = "SELECT VALUE count() FROM chunk LIMIT 1;";
        while rig
            .surreal
            .run(copied)
            .await
            .map_or(true, |v| v[0] == json!([]))
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let late = "DEFINE INDEX late ON node FIELDS label HNSW DIMENSION 8 CONCURRENTLY;";
        rig.surreal.run(late).await.unwrap();
    };
    let store = Store::open(&rig.dsn, DIM).await.unwrap();
    let (filled, ()) = tokio::join!(rig.surreal.fill_from(&store), spoil);
    let said = format!(
        "{:#}",
        filled.expect_err("an index of a filled table is dead")
    );
    assert!(said.contains("node.late: 짓다 멈춤"), "{said}");
    rig.passes(&["vector-fill"]); // and the next one is whole

    rig.dead_vector_index("chunk", "chunk_embedding_g1").await;
    rig.slow_text_index("5ms").await;
    let check = rig.drudge(&["vector-check"]);
    assert!(
        !check.ok && check.text.contains("chunk.chunk_content_ft: 아직 짓는 중"),
        "{}",
        check.text
    );
    let swaps = rig.surreal.swap_if_changed().await.unwrap();
    assert!(!swaps.iter().any(drudge::store::Swap::failed), "{swaps:?}");
    let names = ["chunk_content_ft", "chunk_embedding"];
    assert_eq!(rig.ready_indexes("chunk").await, names);
    let db = rig.surreal.run("INFO FOR DB;").await.unwrap().remove(0);
    let analyzer = db["analyzers"]["omb_simple"].as_str().unwrap();
    assert!(
        analyzer.contains("fn::slow"),
        "the build at work was not started over: {analyzer}"
    );

    // A swap whose server died, and whose next index that server then built to the end.
    let next = "DEFINE INDEX chunk_embedding_g1 ON chunk FIELDS embedding
                  HNSW DIMENSION 16 DIST COSINE TYPE F32 EFC 64 M 16 CONCURRENTLY;";
    rig.surreal.run(next).await.unwrap();
    while rig.build("chunk", "chunk_embedding_g1").await != json!("ready") {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let swaps = rig.surreal.swap_if_changed().await.unwrap();
    assert!(!swaps.iter().any(drudge::store::Swap::failed), "{swaps:?}");
    let names = ["chunk_content_ft", "chunk_embedding_g1"];
    assert_eq!(rig.ready_indexes("chunk").await, names);

    let only = "REMOVE INDEX chunk_embedding_g1 ON chunk;";
    rig.surreal.run(only).await.unwrap();
    rig.dead_vector_index("chunk", "chunk_embedding_g1").await;
    rig.surreal.catch_up(&store).await.unwrap();
    assert_eq!(rig.ready_indexes("chunk").await.len(), 2);
    rig.passes(&["vector-check"]);
    rig.done().await;
}

/// Before the cutover the check compares with pg, which has no project tables: one that lacks rows
/// is told by itself, and the next fill completes it.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_project_table_that_lacks_rows_is_told_and_refilled() {
    let rig = Rig::new("short").await;
    let other = "INSERT INTO chunk (id, source_path, chunk_idx, origin, project, content, embedding)
                   SELECT id || 'x', source_path, 1, origin, 'other', content, embedding FROM chunk;";
    rig.pg.batch_execute(other).await.unwrap();
    rig.passes(&["vector-fill"]);
    rig.passes(&["vector-check"]);

    let hurt = "DELETE chunk_p_guard WHERE cid = '/w/b.md#0'; DELETE chunk_p_other;";
    rig.surreal.run(hurt).await.unwrap();
    let check = rig.drudge(&["vector-check"]);
    assert!(!check.ok && !check.text.contains("못 잼"), "{}", check.text);
    for short in ["chunk_p_guard 1/2", "chunk_p_other 2/2"] {
        assert!(
            check
                .text
                .contains(&format!("프로젝트 표에 빠진 chunk: {short}")),
            "{}",
            check.text
        );
    }
    rig.passes(&["vector-fill"]);
    rig.passes(&["vector-check"]);

    // A project without a table is searched in `chunk`: nothing is lacking.
    rig.surreal
        .run("REMOVE TABLE chunk_p_other;")
        .await
        .unwrap();
    rig.passes(&["vector-check"]);

    let unreadable = "DEFINE TABLE chunk_p_odd SCHEMALESS; CREATE chunk_p_odd SET cid = 5;";
    rig.surreal.run(unreadable).await.unwrap();
    let check = rig.drudge(&["vector-check"]);
    assert!(!check.ok && check.text.contains("못 잼"), "{}", check.text);
    rig.done().await;
}

/// What the server in front of `SurrealDB` answers to one request.
enum Answer {
    /// As the server behind it does.
    Passed,
    /// With this error, and the server behind it never sees the request.
    Refused(&'static str),
    /// With this error, after the server behind it ran every statement.
    RanAndRefused(&'static str),
    /// To `INFO FOR INDEX`: a build that moves on from one look to the next.
    Indexing,
}

const BUSY: &str = "Transaction conflict: Resource busy. This transaction can be retried";

fn writes(sql: &str) -> bool {
    let reads = ["SELECT", "INFO", "RETURN"];
    !sql.is_empty() && !reads.iter().any(|r| sql.starts_with(r))
}

/// A client whose every request goes by `answer(sql, times this sql came before)`.
async fn behind(
    rig: &Rig,
    answer: impl Fn(&str, usize) -> Answer + Clone + Send + Sync + 'static,
) -> SurrealClient {
    let upstream = env("BORING_TEST_SURREAL_URL");
    let seen = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let http = reqwest::Client::new();
    let relay = move |request: axum::extract::Request| {
        let (upstream, seen) = (upstream.clone(), seen.clone());
        let (http, answer) = (http.clone(), answer.clone());
        async move {
            let (parts, body) = request.into_parts();
            let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let asked: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let sql = asked["params"][0].as_str().unwrap_or_default().to_owned();
            let before = {
                let mut seen = seen.lock().unwrap();
                let times = seen.entry(sql.clone()).or_default();
                *times += 1;
                *times - 1
            };
            let answer = answer(&sql, before);
            let reply = |status: &str, result: serde_json::Value| {
                let first = json!({"status": status, "result": result, "time": "0ns"});
                json!({"id": 1, "result": [first]}).to_string()
            };
            match answer {
                Answer::Refused(said) => return reply("ERR", json!(said)),
                Answer::Indexing => {
                    let building = json!({"status": "indexing", "initial": before, "pending": 0});
                    return reply("OK", json!({"building": building}));
                }
                Answer::Passed | Answer::RanAndRefused(_) => {}
            }
            let to = format!("{upstream}{}", parts.uri);
            let sent = http.request(parts.method, to).headers(parts.headers);
            let got = sent.body(body).send().await.unwrap().text().await.unwrap();
            match answer {
                Answer::RanAndRefused(said) => reply("ERR", json!(said)),
                _ => got,
            }
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().fallback(relay))
            .await
            .unwrap();
    });
    let settings = json!({"url": url, "namespace": rig.name, "database": rig.name});
    let settings = serde_json::from_value::<SurrealConfig>(settings).unwrap();
    SurrealClient::new(settings.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap()
}

/// `RocksDB` refuses a fill's writes now and then, though nobody else writes. Every write is
/// refused as often as the cap allows, then every one runs twice: the rows come out the same.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_fill_sends_a_refused_write_again_and_the_rows_come_out_the_same() {
    let rig = Rig::new("busy").await;
    let store = Store::open(&rig.dsn, DIM).await.unwrap();
    let cap = usize::try_from(TX_RETRIES).unwrap();
    let refused = behind(&rig, move |sql, before| {
        if writes(sql) && before % (cap + 1) < cap {
            Answer::Refused(BUSY)
        } else {
            Answer::Passed
        }
    })
    .await;
    // Not the index that builds in the background: the server has it or has it not.
    let twice = behind(&rig, |sql, before| {
        if writes(sql) && before % 2 == 0 && !sql.ends_with(" CONCURRENTLY;") {
            Answer::RanAndRefused(BUSY)
        } else {
            Answer::Passed
        }
    })
    .await;
    let come = "INSERT INTO chunk (id, source_path, chunk_idx, origin, project, content, embedding)
                  SELECT '/w/a.md#' || g, source_path, g, origin, 'gone', content, embedding
                    FROM chunk, generate_series(1, 3) g WHERE id = '/w/a.md#0';";
    let go = "DELETE FROM chunk WHERE project = 'gone';";
    for client in [refused, twice] {
        for pg in [come, go] {
            rig.pg.batch_execute(pg).await.unwrap();
            client.fill_from(&store).await.unwrap();
            rig.passes(&["vector-check"]);
            // The next fill builds them anew.
            let names = rig.ready_indexes("chunk").await;
            assert!(names.len() == 2, "{names:?}");
            for name in names {
                let gone = format!("REMOVE INDEX {name} ON chunk;");
                rig.surreal.run(&gone).await.unwrap();
            }
        }
        let sent_again = client.tx_count(TxPlace::Doc);
        assert!(
            sent_again.retries > 0 && sent_again.exhausted == 0,
            "{sent_again:?}"
        );
    }
    rig.done().await;
}

/// The cap holds, and what is no conflict is not sent again.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_fill_gives_up_on_a_lasting_conflict_and_at_once_on_any_other_error() {
    let rig = Rig::new("givesup").await;
    let store = Store::open(&rig.dsn, DIM).await.unwrap();
    for write in [
        "REMOVE TABLE IF EXISTS `node`;",
        "FOR $r IN",
        "UPSERT vector_meta:fill SET state = 'done'",
    ] {
        for (said, sent) in [(BUSY, 1 + TX_RETRIES), ("disk full", 1)] {
            let came = Arc::new(AtomicU32::new(0));
            let count = came.clone();
            let client = behind(&rig, move |sql, _| {
                if sql.starts_with(write) {
                    count.fetch_add(1, Ordering::Relaxed);
                    Answer::Refused(said)
                } else {
                    Answer::Passed
                }
            })
            .await;
            let error = client.fill_from(&store).await.expect_err(write);
            let error = format!("{error:#}");
            assert!(error.contains(said), "{write}: {error}");
            let came = came.load(Ordering::Relaxed);
            assert_eq!(came, sent, "{write}: {error}");
        }
    }
    rig.passes(&["vector-fill"]);
    rig.done().await;
}

/// A swap meets the next index of another swap, still being built: the one that answers stays.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_swap_leaves_both_indexes_while_the_next_is_being_built() {
    let rig = Rig::new("building").await;
    rig.passes(&["vector-fill"]);
    let next = "DEFINE INDEX chunk_embedding_g1 ON chunk FIELDS embedding
                  HNSW DIMENSION 16 DIST COSINE TYPE F32 EFC 64 M 16 CONCURRENTLY;";
    rig.surreal.run(next).await.unwrap();
    rig.until_build("chunk", "chunk_embedding_g1", "ready")
        .await;
    // The server builds these few rows too fast to be met at it.
    let building = behind(&rig, |sql, _| {
        if sql.starts_with("INFO FOR INDEX `chunk_embedding_g1`") {
            Answer::Indexing
        } else {
            Answer::Passed
        }
    })
    .await;
    let both = ["chunk_content_ft", "chunk_embedding", "chunk_embedding_g1"];
    for (client, left) in [(&building, &both[..]), (&rig.surreal, &[both[0], both[2]])] {
        let swaps = client.swap_if_changed().await.unwrap();
        assert!(!swaps.iter().any(drudge::store::Swap::failed), "{swaps:?}");
        assert_eq!(rig.ready_indexes("chunk").await, left);
    }
    rig.done().await;
}

/// pg without rows, Surreal without rows: equal, and nothing was measured.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn two_empty_sides_are_not_measured() {
    let rig = Rig::new("empty").await;
    rig.pg
        .batch_execute(
            "DELETE FROM claim; DELETE FROM edge; DELETE FROM node; DELETE FROM document;",
        )
        .await
        .unwrap();
    rig.passes(&["vector-fill"]);
    let check = rig.drudge(&["vector-check"]);
    assert!(!check.ok && check.text.contains("못 잼"), "{}", check.text);
    rig.done().await;
}

/// The graph mark is one record every graph write looks at. The first writers race to make it; the
/// cost is bounded by one resend each, and nobody gives up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn the_first_graph_writers_pay_at_most_one_resend_each() {
    const WRITERS: usize = 16;
    for lap in ["first", "later"] {
        let (rig, _store) = live(&format!("burst_{lap}")).await;
        if lap == "later" {
            let node = GraphOp::node("session:w", "session", "t", None);
            rig.surreal.graph_write(&[node]).await.unwrap();
        }
        let before = rig.surreal.tx_count(TxPlace::Doc);
        let writers: Vec<_> = (0..WRITERS)
            .map(|i| {
                let c = rig.surreal.clone();
                tokio::spawn(async move {
                    let edge = GraphOp::edge(&format!("session:{i}"), "doc:/w/a.md", "used", None);
                    c.graph_write(&[edge]).await
                })
            })
            .collect();
        for w in writers {
            w.await.unwrap().expect("no writer gives up");
        }
        let after = rig.surreal.tx_count(TxPlace::Doc);
        let resent = after.retries - before.retries;
        println!("graph mark | {lap} | writers={WRITERS} resends={resent}");
        assert!(resent <= WRITERS as u64, "{lap}: {resent} resends");
        assert!(lap == "first" || resent == 0, "{lap}: {resent} resends");
        rig.done().await;
    }
}

/// After the cutover the check reads Surreal against itself: broken is red with the table named,
/// and what cannot be measured says 「못 잼」 instead of passing.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn vector_check_after_the_cutover_judges_surreal_by_itself() {
    let rig = Rig::new("after").await;
    rig.passes(&["vector-fill"]);
    rig.engine_writes_note("/w/new.md").await;
    for (what, hurt, heal) in [
        (
            "claim(open) 어긋남 1",
            "LET $k = (SELECT * FROM claim LIMIT 1)[0]; CREATE keep:c SET r = $k; DELETE $k.id;",
            "LET $k = (SELECT VALUE r FROM keep:c)[0]; UPSERT $k.id CONTENT $k; DELETE keep;",
        ),
        (
            "chunk 의 문서 없음 1",
            "UPDATE chunk SET source_path = '/w/gone.md' WHERE cid = '/w/a.md#0';",
            "UPDATE chunk SET source_path = '/w/a.md' WHERE cid = '/w/a.md#0';",
        ),
        (
            "프로젝트 표의 chunk 없음 1",
            "UPSERT chunk_p_guard:x CONTENT (SELECT * OMIT id FROM chunk_p_guard LIMIT 1)[0]; \
             UPDATE chunk_p_guard:x SET cid = 'nowhere';",
            "DELETE chunk_p_guard:x;",
        ),
        (
            "프로젝트 표에 빠진 chunk chunk_p_guard 2/3 | 어긋남",
            "DELETE chunk_p_guard WHERE cid != '/w/a.md#0';",
            "FOR $r IN (SELECT * OMIT id FROM chunk) \
               { UPSERT type::record('chunk_p_guard', $r.cid) CONTENT $r; };",
        ),
    ] {
        rig.surreal
            .write_retrying(TxPlace::Doc, hurt)
            .await
            .expect(what);
        let check = rig.drudge(&["vector-check"]);
        assert!(!check.ok && check.text.contains(what), "{}", check.text);
        assert!(!check.text.contains("못 잼"), "wrong: {}", check.text);
        rig.surreal
            .write_retrying(TxPlace::Doc, heal)
            .await
            .expect(what);
        rig.passes(&["vector-check"]);
    }

    let gone = "REMOVE INDEX chunk_content_ft ON chunk;";
    rig.surreal.run(gone).await.unwrap();
    let check = rig.fails(&["vector-check"]).text;
    for said in ["전환 뒤", "| 맞음", "chunk: FULLTEXT 인덱스 없음"] {
        assert!(check.contains(said), "{said}\n{check}");
    }
    rig.surreal.swap_if_changed().await.unwrap();
    rig.passes(&["vector-check"]);

    let down = rig.drudge_at("http://127.0.0.1:9", &["vector-check"]);
    assert!(!down.ok && down.text.contains("못 잼"), "{}", down.text);
    rig.surreal
        .run("DELETE claim_row; DELETE claim;")
        .await
        .unwrap();
    let empty = rig.drudge(&["vector-check"]);
    assert!(!empty.ok && empty.text.contains("못 잼"), "{}", empty.text);
    rig.done().await;
}

struct FlatEmbed;

impl drudge::ingest::Embed for FlatEmbed {
    fn embed(&self, _: &str) -> impl std::future::Future<Output = anyhow::Result<Vec<f32>>> + Send {
        std::future::ready(Ok(EMB.to_vec()))
    }
}

async fn merge_name(rig: &Rig, group_key: &str, representative: &str) {
    rig.pg
        .execute(
            "INSERT INTO claim_subject_alias (group_key, representative) VALUES ($1, $2)",
            &[&group_key, &representative],
        )
        .await
        .expect("merge");
}

async fn merged_names(rig: &Rig) -> Vec<String> {
    let out = rig
        .surreal
        .run("SELECT VALUE string::concat(group_key, '=', representative) FROM subject_alias;")
        .await
        .expect("aliases");
    let mut names: Vec<String> = serde_json::from_value(out[0].clone()).unwrap();
    names.sort();
    names
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn vector_fill_carries_a_name_merge_into_the_next_ingest() {
    let rig = Rig::new("alias").await;
    merge_name(&rig, "claude-md", "claude.md").await;
    rig.passes(&["vector-fill"]);

    let vault = tempfile::tempdir().unwrap();
    let path = vault.path().join("late.md");
    let claim = |subject: &str| {
        format!(
            "  - subject: {subject}\n    predicate: axis\n    value: v\n    kind: fact\n    confidence: certain\n"
        )
    };
    std::fs::write(
        &path,
        format!(
            "---\norigin: personal\nproject: guard\nkind: note\nclaims:\n{}{}---\n\nread after the cutover\n",
            claim("claude md"),
            claim("other one"),
        ),
    )
    .unwrap();
    let stats = drudge::ingest::run_with::<
        drudge::ingest::DefaultChunker,
        drudge::ingest::FrontmatterGraphExtractor,
        _,
    >(
        &rig.routed().await,
        &FlatEmbed,
        &drudge::config::BoringConfig::default(),
        &[vault.path().to_string_lossy().into_owned()],
    )
    .await
    .expect("sync");
    assert_eq!(stats.failed, 0);

    let out = rig
        .surreal
        .run(&format!(
            "SELECT VALUE subject FROM claim_row WHERE source_path = '{}';",
            path.display()
        ))
        .await
        .unwrap();
    let mut subjects: Vec<String> = serde_json::from_value(out[0].clone()).unwrap();
    subjects.sort();
    assert_eq!(subjects, ["claude.md", "other-one"]);
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn vector_check_compares_the_name_merges() {
    let rig = Rig::new("aliascheck").await;
    merge_name(&rig, "claude-md", "claude.md").await;
    rig.passes(&["vector-fill"]);
    rig.passes(&["vector-check"]);

    for damage in [
        "UPDATE subject_alias SET representative = 'claude-md';",
        "DELETE subject_alias;",
    ] {
        rig.surreal.run(damage).await.expect(damage);
        let said = rig.fails(&["vector-check"]);
        assert!(
            said.text.contains("subject_alias") && said.text.contains("DIFFERENT"),
            "{damage}: {}",
            said.text
        );
        rig.passes(&["vector-fill"]);
        assert_eq!(
            merged_names(&rig).await,
            ["claude-md=claude.md"],
            "{damage}"
        );
        rig.passes(&["vector-check"]);
    }
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn vector_fill_refuses_a_name_merge_only_surreal_holds() {
    let rig = Rig::new("aliasonly").await;
    rig.passes(&["vector-fill"]);
    rig.surreal
        .run(
            "UPSERT type::record('subject_alias', 'a-b') SET group_key = 'a-b', representative = 'a.b';",
        )
        .await
        .expect("merge on surreal");

    let said = rig.fails(&["vector-fill"]);
    assert!(said.text.contains("subject_alias 1"), "{}", said.text);
    assert_eq!(merged_names(&rig).await, ["a-b=a.b"]);
    rig.passes(&["vector-fill", "--discard-surreal-writes"]);
    assert!(merged_names(&rig).await.is_empty(), "the override");
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn zz_mismatch_message_and_way_out() {
    let rig = Rig::new("zzdiffers").await;
    let mut fill = rig
        .command(&env("BORING_TEST_SURREAL_URL"), &["vector-fill"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    let started = "SELECT VALUE state FROM vector_meta:fill;";
    while !matches!(rig.surreal.run(started).await, Ok(v) if v[0][0] == "running") {
        assert!(fill.try_wait().unwrap().is_none(), "ended before the copy");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    rig.pg
        .batch_execute("BEGIN; LOCK TABLE claim IN ACCESS EXCLUSIVE MODE;")
        .await
        .unwrap();
    let waiting = "SELECT count(*) FROM pg_locks WHERE NOT granted AND relation = 'claim'::regclass
                   AND database = (SELECT oid FROM pg_database WHERE datname = current_database())";
    while rig
        .pg
        .query_one(waiting, &[])
        .await
        .unwrap()
        .get::<_, i64>(0)
        == 0
    {
        assert!(
            fill.try_wait().unwrap().is_none(),
            "the fill ended before the claims: nothing was tested"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    rig.surreal
        .run("DELETE type::record('document', '/w/a.md');")
        .await
        .expect("lose a copied row");
    rig.pg.batch_execute("COMMIT;").await.unwrap();
    let out = fill.wait_with_output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success() && text.contains("DIFFERENT"),
        "{text}"
    );

    let state = rig.surreal.run(started).await.unwrap();
    assert_eq!(state[0][0], "running", "a mismatched copy is not complete");
    let said = start_engine(&rig);
    assert!(!said.ok, "{}", said.text);
    println!("ZZ fill said: {text}");
    println!("ZZ engine said: {}", said.text);
    let check = rig.drudge(&["vector-check"]);
    println!("ZZ check ok={} {}", check.ok, check.text);
    rig.passes(&["vector-fill"]);
    println!("ZZ after refill listening={}", start_engine(&rig).ok);
    rig.done().await;
}
