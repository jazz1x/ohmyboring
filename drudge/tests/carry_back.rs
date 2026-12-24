#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use drudge::config::SurrealConfig;
use drudge::gap::{GapArgs, Kind};
use drudge::store::{
    ClaimWrite, GraphOp, NoteChunk, NoteWrite, SplitStanding, Store, SurrealClient, VectorRoute,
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
    async fn filled(case: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("carry_back_{case}_{nanos}");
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
        for (note, subject) in [("a", "split_one"), ("b", "split-one")] {
            pg.batch_execute(&format!(
                "INSERT INTO document (source_path, origin, project, kind, tags, sha)
                   VALUES ('/w/{note}.md', 'personal', 'carry', 'note', '{{}}', 'sha');
                 INSERT INTO chunk (id, source_path, chunk_idx, origin, project, content, embedding)
                   VALUES ('/w/{note}.md#0', '/w/{note}.md', 0, 'personal', 'carry', 'text {note}', '{emb}');
                 INSERT INTO claim (subject, predicate, value, source_path, valid_from, embedding, kind, confidence, era)
                   VALUES ('{subject}', 'status', 'of {note}', '/w/{note}.md', now(), '{emb}', 'decision', 'certain', 'unanchored'),
                          ('held-{note}', 'goal', 'a value', '/w/{note}.md', now(), '{emb}', 'decision', 'certain', 'unanchored');"
            ))
            .await
            .expect("seed pg");
        }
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
                   "vector": {"backend": "pgvector", "surreal": surreal}})
            .to_string(),
        )
        .unwrap();
        let rig = Self {
            name,
            dsn,
            config,
            surreal: SurrealClient::new(settings).unwrap(),
            pg,
        };
        let store = Store::open(&rig.dsn, DIM).await.expect("open");
        rig.surreal.fill_from(&store).await.expect("fill");
        rig
    }

    async fn engine_works(&self) {
        let store = Store::open(&self.dsn, DIM)
            .await
            .expect("open")
            .with_vector_route(VectorRoute::Surreal(self.surreal.clone()));
        self.surreal
            .write_note(&NoteWrite {
                path: "/w/new.md",
                origin: "personal",
                project: "carry",
                kind: "note",
                title: Some("new"),
                tags: &[],
                sha: "sha-new",
                author: "owner",
                updated_us: 1_790_000_000_000_000,
                chunks: &[NoteChunk {
                    id: "/w/new.md#0",
                    content: "written after the cutover",
                    embedding: &EMB,
                }],
                dim: DIM,
            })
            .await
            .expect("note");
        self.surreal
            .claim_slot_upsert(&ClaimWrite {
                subject: "fresh",
                predicate: "status",
                value: "v1",
                source_path: "/w/new.md",
                valid_from_us: 1_790_000_000_123_457,
                embedding: &EMB,
                kind: "decision",
                confidence: "certain",
                anchor: None,
                anchor_hash: None,
                anchor_symbol: None,
            })
            .await
            .expect("claim");
        store
            .handover_in_tx("s1", "2026-01-01T00:00:00Z", &["/w/a.md".to_owned()])
            .await
            .expect("handed");
        let verdicts = [
            GraphOp::edge("session:s1", "doc:/w/a.md", "used", Some("owner")),
            GraphOp::edge("session:s1", "doc:/w/b.md", "contested", Some("agent:x")),
            GraphOp::edge("session:s1", "doc:/w/nowhere.md", "used", None),
        ];
        self.surreal.graph_write(&verdicts).await.expect("verdicts");
        store
            .record_gap_in_tx(
                &GapArgs {
                    session_id: "s1".to_owned(),
                    query: "what is missing".to_owned(),
                    kind: Kind::Missing,
                    handed: vec!["/w/a.md".to_owned()],
                },
                "2026-01-01T00:00:00Z",
            )
            .await
            .expect("gap");
        let merged = self
            .surreal
            .merge_split_subject("split-one", SplitStanding::NotOwner)
            .await
            .expect("merge")
            .expect("a group");
        assert_eq!(merged.deleted_rows, 2);
        store
            .supersedes_in_tx(
                &[["/w/new.md".to_owned(), "/w/a.md".to_owned()]],
                Some("owner"),
            )
            .await
            .expect("supersedes");
    }

    fn drudge(&self, args: &[&str]) -> Said {
        let out = Command::new(env!("CARGO_BIN_EXE_drudge"))
            .args(args)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", std::env::temp_dir())
            .env("BORING_CONFIG", &self.config)
            .env("BORING_VECTOR", "on")
            .env("PG_DSN", &self.dsn)
            .env("BORING_SURREAL_URL", env("BORING_TEST_SURREAL_URL"))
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

    #[track_caller]
    fn passes(&self, args: &[&str]) -> String {
        let said = self.drudge(args);
        assert!(said.ok, "{args:?} failed:\n{}", said.text);
        said.text
    }

    async fn column(&self, sql: &str) -> Vec<String> {
        self.pg
            .query(sql, &[])
            .await
            .expect(sql)
            .iter()
            .map(|r| r.get(0))
            .collect()
    }

    async fn everything(&self) -> Vec<String> {
        let mut all = Vec::new();
        for table in [
            "document",
            "chunk",
            "node",
            "edge",
            "claim",
            "claim_subject_alias",
            "sync_state",
        ] {
            let sql = format!("SELECT to_jsonb(t)::text FROM {table} t ORDER BY 1");
            all.extend(self.column(&sql).await);
        }
        all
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

const SEALED: &str =
    "SELECT subject || '|' || predicate || '|' || (superseded_at IS NOT NULL)::text
                        FROM claim ORDER BY 1";

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: BORING_TEST_DATABASE_URL, BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn what_only_surreal_holds_comes_back_once() {
    let rig = Rig::filled("once").await;
    let said = rig.passes(&["carry-back", "--apply"]);
    assert!(said.contains("가져올 것 없음"), "no engine write: {said}");
    rig.engine_works().await;

    let before = rig.everything().await;
    let preview = rig.passes(&["carry-back"]);
    assert_eq!(rig.everything().await, before, "a preview writes nothing");
    for line in [
        "edge used: 가져옴 1 · 고침 0 · 지움 0 · 이미 같음 0 · 안 가져옴 1 (한쪽 끝 노드·문서가 없음)",
        "claim_gone: 가져옴 0 · 고침 0 · 지움 2",
        "subject_alias: 가져옴 1",
        "node session: 가져옴 1",
        "node gap: 가져옴 1",
        "미리 보기",
    ] {
        assert!(preview.contains(line), "{line}:\n{preview}");
    }

    rig.passes(&["carry-back", "--apply"]);
    let kinds = rig
        .column("SELECT kind || ' ' || COALESCE(judge, '-') FROM edge WHERE kind <> 'in_project' ORDER BY 1")
        .await;
    assert_eq!(
        kinds,
        [
            "contested agent:x",
            "gap -",
            "gap_handed -",
            "handed -",
            "supersedes owner",
            "used owner",
        ]
    );
    let held = rig
        .surreal
        .run("SELECT VALUE string::concat(subject, '|', predicate, '|', <string> (superseded_us != NONE)) FROM claim_row;")
        .await
        .expect("claim rows");
    let mut held: Vec<String> = serde_json::from_value(held[0].clone()).unwrap();
    held.sort();
    let mut there = rig.column(SEALED).await;
    there.sort();
    assert_eq!(there, held, "the same claims, sealed the same");
    assert!(held.iter().any(|c| c == "held-a|goal|true"), "{held:?}");
    assert_eq!(
        rig.column(
            "SELECT (extract(epoch from valid_from) * 1000000)::bigint::text
               FROM claim WHERE subject = 'fresh'"
        )
        .await,
        ["1790000000123457"]
    );
    assert_eq!(
        rig.column("SELECT sha FROM document ORDER BY source_path")
            .await,
        ["", "", "sha-new"],
        "the merge's notes are read again"
    );
    assert_eq!(
        rig.column("SELECT id FROM chunk ORDER BY id").await,
        ["/w/a.md#0", "/w/b.md#0", "/w/new.md#0"]
    );

    let after = rig.everything().await;
    let again = rig.passes(&["carry-back", "--apply"]);
    assert!(again.contains("carry-back: 쓸 것 0"), "{again}");
    assert_eq!(
        rig.everything().await,
        after,
        "a second run changes nothing"
    );

    rig.pg
        .batch_execute("DELETE FROM document WHERE source_path = '/w/new.md';")
        .await
        .unwrap();
    let later = rig.passes(&["carry-back", "--apply"]);
    assert!(
        later.contains("쓸 것 0"),
        "what pg dropped after the carry stays dropped: {later}"
    );
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: BORING_TEST_DATABASE_URL, BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn after_pg_was_written_again_it_refuses_unless_told() {
    let rig = Rig::filled("late").await;
    rig.engine_works().await;
    rig.pg
        .batch_execute("UPDATE document SET ingested_at = now() WHERE source_path = '/w/b.md';")
        .await
        .unwrap();
    let before = rig.everything().await;
    let preview = rig.passes(&["carry-back"]);
    assert!(preview.contains("--apply 는 거절됨"), "{preview}");
    let refused = rig.drudge(&["carry-back", "--apply"]);
    assert!(
        !refused.ok && refused.text.contains("carry-back 거절"),
        "{}",
        refused.text
    );
    assert!(!refused.text.contains("--apply 로 씀"), "{}", refused.text);
    assert_eq!(rig.everything().await, before);

    let said = rig.passes(&["carry-back", "--apply", "--over-pg-writes"]);
    assert!(
        said.contains("claim_gone: 가져옴 0 · 고침 0 · 지움 1 · 이미 같음 0 · 안 가져옴 1 (pg 가 되돌린 뒤 다시 씀)"),
        "{said}"
    );
    assert_eq!(
        rig.column("SELECT subject FROM claim WHERE source_path = '/w/b.md' AND subject LIKE 'split%' ORDER BY 1")
            .await
            .first()
            .map(String::as_str),
        Some("split-one"),
        "the row pg wrote again is left"
    );
    assert_eq!(
        rig.column("SELECT kind FROM edge WHERE kind = 'used'")
            .await,
        ["used"]
    );
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: BORING_TEST_DATABASE_URL, BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn an_unknown_table_an_unknown_field_or_a_failed_read_writes_nothing() {
    let rig = Rig::filled("unknown").await;
    rig.engine_works().await;
    let before = rig.everything().await;
    for (made, undo, word) in [
        (
            "DEFINE TABLE later_kind SCHEMALESS;",
            "REMOVE TABLE later_kind;",
            "later_kind",
        ),
        (
            "DEFINE FIELD later_field ON node TYPE option<string>;
             UPDATE node SET later_field = 'x';",
            "REMOVE FIELD later_field ON node; UPDATE node UNSET later_field;",
            "later_field",
        ),
        (
            "REMOVE TABLE edge;",
            "DEFINE TABLE edge SCHEMALESS;",
            "edge 표가 없음",
        ),
    ] {
        rig.surreal.run(made).await.expect(made);
        let said = rig.drudge(&["carry-back", "--apply"]);
        assert!(
            !said.ok && said.text.contains(word),
            "{word}: {}",
            said.text
        );
        assert_eq!(rig.everything().await, before, "{word}");
        rig.surreal.run(undo).await.expect(undo);
    }
    rig.done().await;
}
