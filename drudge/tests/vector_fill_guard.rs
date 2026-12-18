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

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use drudge::config::SurrealConfig;
use drudge::store::{GraphOp, NoteChunk, NoteWrite, Store, SurrealClient};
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

    fn drudge_at(&self, url: &str, args: &[&str]) -> Said {
        let out = Command::new(env!("CARGO_BIN_EXE_drudge"))
            .args(args)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", std::env::temp_dir())
            .env("BORING_CONFIG", &self.config)
            .env("BORING_VECTOR", "on")
            .env("PG_DSN", &self.dsn)
            .env("BORING_SURREAL_URL", url)
            .env("BORING_SURREAL_PASSWORD", env("BORING_SURREAL_PASSWORD"))
            .output()
            .expect("run drudge");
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

/// The data loss: a note written only into Surreal after the cutover, then `vector-fill`.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn vector_fill_keeps_a_note_the_engine_wrote_after_the_cutover() {
    let rig = Rig::new("live").await;
    assert!(rig.drudge(&["vector-fill"]).ok, "first fill, empty store");
    assert!(rig.drudge(&["vector-check"]).ok, "level right after it");
    rig.engine_writes_note("/w/new.md").await;

    let check = rig.drudge(&["vector-check"]);
    let fill = rig.drudge(&["vector-fill"]);
    assert_eq!(
        rig.paths().await,
        ["/w/a.md", "/w/b.md", "/w/new.md"],
        "vector-fill wiped the note that exists only in Surreal"
    );
    assert!(!fill.ok, "a refusal is a failure, not a quiet no-op");
    assert!(
        fill.text.contains("pg 에 없는 행: document 1 · chunk 1")
            && fill.text.contains("엔진이 직접 쓴 흔적: document 1"),
        "the refusal names the counts: {}",
        fill.text
    );
    assert!(check.ok, "a sound store is not red for pg standing still");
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
    assert!(rig.drudge(&["vector-fill"]).ok);
    rig.surreal.delete_note("/w/b.md").await.expect("delete");
    assert!(!rig.drudge(&["vector-fill"]).ok);
    assert_eq!(rig.paths().await, ["/w/a.md"], "the deletion stands");
    rig.done().await;

    // An edge only: graph writes leave no engine mark, the missing key is the evidence.
    let rig = Rig::new("edge").await;
    assert!(rig.drudge(&["vector-fill"]).ok);
    let edge = GraphOp::edge("doc:/w/b.md", "doc:/w/a.md", "supersedes", Some("owner"));
    rig.surreal.graph_write(&[edge]).await.expect("edge");
    let said = rig.drudge(&["vector-fill"]);
    assert!(
        !said.ok && said.text.contains("pg 에 없는 행: edge 1"),
        "{}",
        said.text
    );
    rig.done().await;

    // pg lost a note after a finished fill (restored from an older dump, say).
    let rig = Rig::new("pglost").await;
    assert!(rig.drudge(&["vector-fill"]).ok);
    rig.pg
        .batch_execute(
            "DELETE FROM claim WHERE source_path = '/w/b.md';
             DELETE FROM document WHERE source_path = '/w/b.md';",
        )
        .await
        .unwrap();
    let check = rig.drudge(&["vector-check"]);
    assert!(!check.ok && check.text.contains("DIFFERENT"));
    assert!(!rig.drudge(&["vector-fill"]).ok);
    assert_eq!(rig.paths().await, ["/w/a.md", "/w/b.md"]);
    rig.done().await;
}

/// Before the cutover: a fill that died halfway is simply run again, also when pg (still live)
/// dropped a note in between; a finished fill with nothing to lose can be repeated too.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_fill_that_died_halfway_runs_again_without_the_override() {
    let rig = Rig::new("partial").await;
    let store = Store::open(&rig.dsn, DIM).await.expect("open");
    rig.pg
        .batch_execute("ALTER TABLE claim RENAME TO claim_away;")
        .await
        .unwrap();
    rig.surreal
        .fill_from(&store)
        .await
        .expect_err("the claim table is gone, the fill dies after the chunks");
    rig.pg
        .batch_execute(
            "ALTER TABLE claim_away RENAME TO claim;
             DELETE FROM claim WHERE source_path = '/w/b.md';
             DELETE FROM document WHERE source_path = '/w/b.md';",
        )
        .await
        .unwrap();
    assert_eq!(rig.paths().await, ["/w/a.md", "/w/b.md"], "half a copy");
    assert!(
        !rig.drudge(&["vector-check"]).ok,
        "half a copy is not level"
    );

    let again = rig.drudge(&["vector-fill"]);
    assert!(again.ok, "{}", again.text);
    assert_eq!(rig.paths().await, ["/w/a.md"]);
    assert!(rig.drudge(&["vector-fill"]).ok, "a repeat loses nothing");
    rig.done().await;

    // The same half copy, but the engine started writing on it: no longer a mere copy.
    let rig = Rig::new("partial_live").await;
    let store = Store::open(&rig.dsn, DIM).await.expect("open");
    rig.pg
        .batch_execute("ALTER TABLE claim RENAME TO claim_away;")
        .await
        .unwrap();
    rig.surreal.fill_from(&store).await.expect_err("dies");
    rig.pg
        .batch_execute("ALTER TABLE claim_away RENAME TO claim;")
        .await
        .unwrap();
    rig.surreal
        .run(
            "UPSERT claim_row:x SET cid = 'x', subject = 's', predicate = 'p', value = 'v', \
             source_path = '/w/a.md', valid_from_us = 1, kind = 'fact', confidence = 'certain', \
             era = 'unanchored';",
        )
        .await
        .expect("a claim row, so that only the unfinished fill is left to report");
    rig.engine_writes_note("/w/new.md").await;
    assert!(!rig.drudge(&["vector-fill"]).ok);
    let check = rig.drudge(&["vector-check"]);
    assert!(
        !check.ok && check.text.contains("채우기가 끝나지 않은"),
        "{}",
        check.text
    );
    rig.done().await;
}

/// After the cutover the check reads Surreal against itself: broken is red with the table named,
/// and what cannot be measured says 「못 잼」 instead of passing.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn vector_check_after_the_cutover_judges_surreal_by_itself() {
    let rig = Rig::new("after").await;
    assert!(rig.drudge(&["vector-fill"]).ok);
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
    ] {
        rig.surreal.run(hurt).await.expect(what);
        let check = rig.drudge(&["vector-check"]);
        assert!(!check.ok && check.text.contains(what), "{}", check.text);
        assert!(!check.text.contains("못 잼"), "measured, and wrong");
        rig.surreal.run(heal).await.expect(what);
        assert!(rig.drudge(&["vector-check"]).ok, "healed: {what}");
    }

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
