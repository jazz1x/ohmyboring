#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
    async fn empty(case: &str) -> Self {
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
        Self {
            name,
            dsn,
            config,
            surreal: SurrealClient::new(settings).unwrap(),
            pg,
        }
    }

    async fn filled(case: &str) -> Self {
        let rig = Self::empty(case).await;
        let emb = format!("[{}]", vec!["0.25"; DIM].join(","));
        for (note, subject) in [("a", "split_one"), ("b", "split-one")] {
            rig.pg
                .batch_execute(&format!(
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

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_drudge"));
        command
            .args(args)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", std::env::temp_dir())
            .env("BORING_CONFIG", &self.config)
            .env("BORING_VECTOR", "on")
            .env("PG_DSN", &self.dsn)
            .env("BORING_SURREAL_URL", env("BORING_TEST_SURREAL_URL"))
            .env("BORING_SURREAL_PASSWORD", env("BORING_SURREAL_PASSWORD"));
        command
    }

    fn drudge(&self, args: &[&str]) -> Said {
        let out = self.command(args).output().expect("run drudge");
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

async fn surreal_column(rig: &Rig, sql: &str) -> Vec<String> {
    let rows = rig.surreal.run(sql).await.expect(sql);
    let mut rows: Vec<String> = serde_json::from_value(rows[0].clone()).unwrap();
    rows.sort();
    rows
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
    rig.pg
        .batch_execute("UPDATE claim SET value = 'only pg says' WHERE subject = 'held-b';")
        .await
        .unwrap();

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

    let applied = rig.passes(&["carry-back", "--apply"]);
    assert!(
        applied.contains("안 가져옴 1 (엔진이 쓰지 않은 행이 pg 와 다름"),
        "{applied}"
    );
    assert_eq!(
        rig.column("SELECT value FROM claim WHERE subject = 'held-b'")
            .await,
        ["only pg says"],
        "a row the engine never wrote is left"
    );
    let nodes = surreal_column(&rig, "SELECT VALUE cid FROM node;").await;
    let mut there = rig.column("SELECT id FROM node").await;
    there.sort();
    assert_eq!(there, nodes, "every node an edge needs came");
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
    let held = surreal_column(
        &rig,
        "SELECT VALUE string::concat(subject, '|', predicate, '|', <string> (superseded_us != NONE)) FROM claim_row;",
    )
    .await;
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
        .batch_execute(
            "UPDATE document SET ingested_at = now() WHERE source_path = '/w/b.md';
             INSERT INTO edge (src, dst, kind) VALUES ('doc:/w/b.md', 'topic:later', 'tagged');",
        )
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

fn fake_llm() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}/v1", listener.local_addr().expect("addr"));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || answer(stream));
        }
    });
    base
}

fn answer(mut stream: std::net::TcpStream) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let (mut head, mut length) = (String::new(), 0);
    reader.read_line(&mut head).expect("request line");
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).expect("header");
        if line.trim().is_empty() {
            break;
        }
        if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = n.trim().parse().expect("length");
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).expect("body");
    let asked: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    let inputs = asked["input"].as_array().map_or(1, Vec::len);
    let data: Vec<_> = (0..inputs)
        .map(|index| json!({"embedding": EMB, "index": index}))
        .collect();
    let said = if head.contains("embeddings") {
        json!({ "data": data })
    } else {
        json!({"choices": [{"message": {"content": "{}"}}]})
    }
    .to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{said}",
        said.len()
    )
    .expect("reply");
}

struct Vault {
    dir: std::path::PathBuf,
    on_surreal: std::path::PathBuf,
}

impl Vault {
    fn new(rig: &Rig) -> Self {
        let dir = std::env::temp_dir().join(format!("{}_vault", rig.name));
        std::fs::create_dir_all(dir.join("wiki")).expect("vault");
        let base = fake_llm();
        let surreal = json!({"url": env("BORING_TEST_SURREAL_URL"), "namespace": rig.name, "database": rig.name});
        let on_surreal = dir.join("surreal.json");
        for (backend, path) in [("pgvector", &rig.config), ("surreal", &on_surreal)] {
            let config = json!({"schema_version": 2,
                "llm": {"provider": "openai-compatible", "base_url": base, "embed_dim": DIM},
                "vector": {"backend": backend, "surreal": surreal}});
            std::fs::write(path, config.to_string()).expect("config");
        }
        Self { dir, on_surreal }
    }

    fn note(&self, name: &str, concepts: &str, claims: &[(&str, &str)], body: &str) {
        let claims = claims.iter().fold(String::new(), |all, (s, v)| {
            all + "\n  - subject: "
                + s
                + "\n    predicate: status\n    value: "
                + v
                + "\n    kind: decision"
        });
        let text = format!(
            "---\norigin: personal\nproject: carry\ndate: 2026-10-01\nkind: note\ntitle: {name}\n\
             tags: [t{name}]\nconcepts: [{concepts}]\nclaims:{claims}\n---\n{body}\n"
        );
        std::fs::write(self.dir.join("wiki").join(format!("{name}.md")), text).expect("note");
    }

    fn path(&self, name: &str) -> String {
        self.dir
            .join("wiki")
            .join(format!("{name}.md"))
            .to_string_lossy()
            .into_owned()
    }

    fn run(&self, rig: &Rig, config: &std::path::Path, what: &str) {
        let out = rig
            .command(&[what])
            .env("BORING_CONFIG", config)
            .env("BORING_VAULT_DIR", &self.dir)
            .output()
            .expect("run drudge");
        assert!(
            out.status.success(),
            "{what}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

const GRAPH: &str =
    "SELECT kind || ' ' || regexp_replace(src, '.*/', '') || ' ' || regexp_replace(dst, '.*/', '')
                       FROM edge ORDER BY 1";
const CLAIMS: &str =
    "SELECT subject || '=' || value || ' ' || (superseded_at IS NULL)::text FROM claim ORDER BY 1";
const CONCEPTS: &str = "SELECT id FROM node WHERE kind = 'concept' ORDER BY 1";

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: BORING_TEST_DATABASE_URL, BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn what_pg_dropped_by_reading_a_note_again_stays_dropped() {
    let rig = Rig::empty("reread").await;
    let vault = Vault::new(&rig);
    vault.note("a", "alpha", &[("held-a", "g")], "body a");
    vault.note("c", "delta", &[("gone-c", "g")], "body c");
    vault.run(&rig, &rig.config, "sync");
    let store = Store::open(&rig.dsn, DIM).await.expect("open");
    rig.surreal.fill_from(&store).await.expect("fill");

    vault.note(
        "b",
        "betaold, gamma",
        &[("gone-b", "old"), ("kept-b", "same")],
        "body b on surreal",
    );
    vault.run(&rig, &vault.on_surreal, "sync");
    let store = store.with_vector_route(VectorRoute::Surreal(rig.surreal.clone()));
    let b = vault.path("b");
    store
        .handover_in_tx("s1", "2026-01-01T00:00:00Z", std::slice::from_ref(&b))
        .await
        .expect("handed");
    rig.surreal
        .graph_write(&[
            GraphOp::edge("session:s1", &format!("doc:{b}"), "used", Some("owner")),
            GraphOp::edge("session:s1", &format!("doc:{b}"), "later-kind", None),
        ])
        .await
        .expect("verdict");
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    vault.note(
        "b",
        "betanew",
        &[("kept-b", "same")],
        "body b read again on pg",
    );
    std::fs::remove_file(vault.path("c")).expect("rm c");
    vault.run(&rig, &rig.config, "sync");
    rig.pg
        .batch_execute(
            "UPDATE document SET updated_at = updated_at + interval '1 second' WHERE source_path LIKE '%/a.md';
             UPDATE edge SET first_seen_at = NULL WHERE kind = 'tagged' AND src LIKE '%/a.md';",
        )
        .await
        .unwrap();
    let claims = rig.column(CLAIMS).await;
    let concepts = rig.column(CONCEPTS).await;
    let graph = rig.column(GRAPH).await;

    let said = rig.passes(&["carry-back", "--apply", "--over-pg-writes"]);
    assert_eq!(rig.column(CLAIMS).await, claims, "{said}");
    assert_eq!(rig.column(CONCEPTS).await, concepts, "{said}");
    let mut with_records = graph.clone();
    with_records.extend(
        [
            "handed session:s1 b.md",
            "later-kind session:s1 b.md",
            "used session:s1 b.md",
        ]
        .map(str::to_owned),
    );
    with_records.sort();
    let mut now = rig.column(GRAPH).await;
    now.sort();
    assert_eq!(now, with_records, "{said}");
    assert!(said.contains("모르는 간선 종류 later-kind"), "{said}");
    assert!(said.contains("updated_at 만 다름"), "{said}");
    assert!(said.contains("처음 본 시각이 Surreal 에만 있음"), "{said}");
    assert!(said.contains("boring-drudge"), "{said}");

    vault.run(&rig, &rig.config, "sync");
    vault.run(&rig, &rig.config, "gc");
    assert_eq!(rig.column(CLAIMS).await, claims);
    let _ = std::fs::remove_dir_all(&vault.dir);
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: BORING_TEST_DATABASE_URL, BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn a_write_that_fails_halfway_leaves_pg_as_it_was() {
    let rig = Rig::filled("halfway").await;
    rig.engine_works().await;
    rig.pg
        .batch_execute(
            "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN RAISE EXCEPTION 'no claim today'; END $$;
             CREATE TRIGGER refuse BEFORE INSERT ON claim FOR EACH ROW EXECUTE FUNCTION refuse();",
        )
        .await
        .unwrap();
    let before = rig.everything().await;
    let said = rig.drudge(&["carry-back", "--apply"]);
    assert!(
        !said.ok && said.text.contains("no claim today"),
        "{}",
        said.text
    );
    assert_eq!(rig.everything().await, before);
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: BORING_TEST_DATABASE_URL, BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn a_surreal_write_during_the_apply_calls_it_off() {
    let rig = Rig::filled("raced").await;
    rig.engine_works().await;
    let before = rig.everything().await;
    rig.pg
        .batch_execute("BEGIN; LOCK TABLE document IN ROW EXCLUSIVE MODE;")
        .await
        .unwrap();
    let applying = rig
        .command(&["carry-back", "--apply"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn");
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    rig.surreal
        .graph_write(&[GraphOp::edge(
            "session:s1",
            "doc:/w/b.md",
            "used",
            Some("owner"),
        )])
        .await
        .expect("late verdict");
    rig.pg.batch_execute("COMMIT;").await.unwrap();
    let out = applying.wait_with_output().expect("wait");
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        !out.status.success() && text.contains("Surreal 이 바뀜"),
        "{text}"
    );
    assert_eq!(rig.everything().await, before);
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: BORING_TEST_DATABASE_URL, BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn a_note_pg_only_healed_is_not_one_it_read_again() {
    let rig = Rig::empty("healed").await;
    let vault = Vault::new(&rig);
    vault.note("a", "alpha", &[("held-a", "g")], "body a");
    vault.run(&rig, &rig.config, "sync");
    let store = Store::open(&rig.dsn, DIM).await.expect("open");
    rig.surreal.fill_from(&store).await.expect("fill");
    let a = vault.path("a");
    rig.surreal
        .claim_slot_upsert(&ClaimWrite {
            subject: "held-a",
            predicate: "status",
            value: "newer",
            source_path: &a,
            valid_from_us: 1_900_000_000_123_457,
            embedding: &EMB,
            kind: "decision",
            confidence: "certain",
            anchor: None,
            anchor_hash: None,
            anchor_symbol: None,
        })
        .await
        .expect("claim");
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    let graph = rig.column(GRAPH).await;
    rig.pg
        .batch_execute("DELETE FROM edge WHERE kind IN ('about', 'claims')")
        .await
        .unwrap();
    let ingested = "SELECT ingested_at::text FROM document";
    let before = rig.column(ingested).await;
    vault.run(&rig, &rig.config, "sync");
    assert_ne!(
        rig.column(ingested).await,
        before,
        "the heal moves ingested_at"
    );
    assert!(
        !rig.column(GRAPH)
            .await
            .contains(&"about a.md concept:alpha".to_owned())
    );

    let said = rig.passes(&["carry-back", "--apply", "--over-pg-writes"]);
    assert_eq!(rig.column(GRAPH).await, graph, "{said}");
    assert_eq!(
        rig.column(CLAIMS).await,
        ["held-a=g false", "held-a=newer true"],
        "{said}"
    );
    assert!(said.contains("다시 읽지 않고 손본 노트 1건"), "{said}");
    let _ = std::fs::remove_dir_all(&vault.dir);
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: BORING_TEST_DATABASE_URL, BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn what_pg_removed_and_the_engine_never_wrote_stays_removed() {
    let rig = Rig::filled("removed").await;
    let store = Store::open(&rig.dsn, DIM)
        .await
        .expect("open")
        .with_vector_route(VectorRoute::Surreal(rig.surreal.clone()));
    store
        .handover_in_tx("s1", "2026-01-01T00:00:00Z", &["/w/a.md".to_owned()])
        .await
        .expect("handed");
    rig.surreal
        .run("UPDATE claim_row SET via = 'surreal' WHERE subject = 'split_one';")
        .await
        .expect("mark");
    rig.pg
        .batch_execute(
            "DELETE FROM claim WHERE source_path = '/w/b.md' OR subject = 'held-a';
             DELETE FROM chunk WHERE source_path = '/w/b.md';
             DELETE FROM document WHERE source_path = '/w/b.md';",
        )
        .await
        .unwrap();
    let held = [
        "SELECT source_path FROM document ORDER BY 1",
        "SELECT subject FROM claim ORDER BY 1",
    ];
    let mut before = Vec::new();
    for sql in held {
        before.push(rig.column(sql).await);
    }
    let said = rig.passes(&["carry-back", "--apply"]);
    for (sql, was) in held.into_iter().zip(before) {
        assert_eq!(rig.column(sql).await, was, "{said}");
    }
    rig.done().await;
}

fn surreal_client(name: &str) -> SurrealClient {
    let config =
        json!({"url": env("BORING_TEST_SURREAL_URL"), "namespace": name, "database": name});
    let settings = serde_json::from_value::<SurrealConfig>(config)
        .unwrap()
        .settings(&|k| std::env::var(k).ok())
        .unwrap();
    SurrealClient::new(settings).unwrap()
}

fn write_as_the_second_claim_read_starts(name: String) -> (String, Arc<AtomicBool>) {
    let upstream = env("BORING_TEST_SURREAL_URL")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_owned();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let wrote = Arc::new(AtomicBool::new(false));
    let fired = wrote.clone();
    let first_pass_over = Arc::new(AtomicBool::new(false));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (upstream, name) = (upstream.clone(), name.clone());
            let (fired, first_pass_over) = (fired.clone(), first_pass_over.clone());
            std::thread::spawn(move || {
                let (head, body) = request(&stream);
                let asked = String::from_utf8_lossy(&body);
                if asked.contains("FROM claim_gone LIMIT") {
                    first_pass_over.store(true, Ordering::SeqCst);
                }
                if asked.contains("embedding FROM claim_row")
                    && first_pass_over.load(Ordering::SeqCst)
                    && !fired.swap(true, Ordering::SeqCst)
                {
                    let late = GraphOp::edge("session:s1", "doc:/w/b.md", "used", Some("owner"));
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("runtime")
                        .block_on(surreal_client(&name).graph_write(&[late]))
                        .expect("late verdict");
                }
                forward(stream, &upstream, &head, &body);
            });
        }
    });
    (url, wrote)
}

fn request(stream: &std::net::TcpStream) -> (String, Vec<u8>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let (mut head, mut length) = (String::new(), 0);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).expect("header");
        if line.trim().is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(n) = lower.strip_prefix("content-length:") {
            length = n.trim().parse().expect("length");
        }
        if !lower.starts_with("connection:") {
            head.push_str(&line);
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).expect("body");
    (head, body)
}

fn forward(mut stream: std::net::TcpStream, upstream: &str, head: &str, body: &[u8]) {
    let mut there = std::net::TcpStream::connect(upstream).expect("surreal");
    write!(there, "{head}connection: close\r\n\r\n").expect("head");
    there.write_all(body).expect("body");
    let mut answer = Vec::new();
    there.read_to_end(&mut answer).expect("answer");
    stream.write_all(&answer).expect("reply");
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: BORING_TEST_DATABASE_URL, BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn a_verdict_written_while_the_second_read_runs_is_seen() {
    let rig = Rig::filled("midread").await;
    rig.engine_works().await;
    let before = rig.everything().await;
    let (url, wrote) = write_as_the_second_claim_read_starts(rig.name.clone());
    let out = rig
        .command(&["carry-back", "--apply"])
        .env("BORING_SURREAL_URL", url)
        .output()
        .expect("run drudge");
    let text = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(wrote.load(Ordering::SeqCst), "the write was made: {text}");
    assert!(
        !out.status.success() && text.contains("Surreal 이 바뀜"),
        "{text}"
    );
    assert_eq!(rig.everything().await, before);
    rig.done().await;
}

const OPEN: &str = "SELECT regexp_replace(source_path, '.*/', '') || ' ' || subject || '=' || value
       FROM claim WHERE superseded_at IS NULL ORDER BY 1";

impl Vault {
    fn bare(&self, name: &str, subject: &str, value: &str, body: &str) {
        let text = format!(
            "---\norigin: personal\nproject: carry\ndate: 2026-10-01\nkind: note\ntitle: {name}\n\
             claims:\n  - subject: {subject}\n    predicate: status\n    value: {value}\n    kind: decision\n---\n{body}\n"
        );
        std::fs::write(self.dir.join("wiki").join(format!("{name}.md")), text).expect("note");
    }
}

async fn filled_vault(rig: &Rig, names: &[&str]) -> Vault {
    let vault = Vault::new(rig);
    for name in names {
        vault.bare(name, &format!("held-{name}"), "one", "body");
    }
    vault.run(rig, &rig.config, "sync");
    let store = Store::open(&rig.dsn, DIM).await.expect("open");
    rig.surreal.fill_from(&store).await.expect("fill");
    pause().await;
    vault
}

async fn pause() {
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
}

async fn blank_on_surreal(rig: &Rig) {
    rig.surreal
        .run("UPDATE document SET sha = '', via = 'surreal';")
        .await
        .expect("blank");
}

async fn carried_keeps_open(rig: &Rig, vault: &Vault, open: &[String]) -> String {
    let said = rig.passes(&["carry-back", "--apply", "--over-pg-writes"]);
    assert_eq!(rig.column(OPEN).await, open, "{said}");
    vault.run(rig, &rig.config, "sync");
    vault.run(rig, &rig.config, "gc");
    assert_eq!(rig.column(OPEN).await, open, "after sync and gc: {said}");
    said
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: BORING_TEST_DATABASE_URL, BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn a_claims_only_note_read_again_keeps_one_open_row_per_value() {
    let rig = Rig::empty("same_value").await;
    let vault = filled_vault(&rig, &["p", "q"]).await;
    for name in ["p", "q"] {
        vault.bare(name, &format!("held-{name}"), "two", "body");
    }
    vault.run(&rig, &vault.on_surreal, "sync");
    pause().await;
    vault.bare("p", "held-p", "two", "body, one more line");
    vault.run(&rig, &vault.on_surreal, "sync");
    pause().await;
    vault.bare("q", "other-q", "z", "body after going back");
    vault.run(&rig, &rig.config, "sync");
    vault.run(&rig, &rig.config, "sync");
    let open = rig.column(OPEN).await;
    assert_eq!(
        open,
        ["p.md held-p=two", "q.md held-q=one", "q.md other-q=z"]
    );
    carried_keeps_open(&rig, &vault, &open).await;
    let _ = std::fs::remove_dir_all(&vault.dir);
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: BORING_TEST_DATABASE_URL, BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn a_blanked_note_pg_read_again_keeps_what_pg_read() {
    let rig = Rig::empty("blanked").await;
    let vault = filled_vault(&rig, &["p"]).await;
    vault.bare("p", "held-p", "two", "body");
    vault.run(&rig, &vault.on_surreal, "sync");
    blank_on_surreal(&rig).await;
    pause().await;
    vault.bare("p", "other-p", "z", "body after going back");
    vault.run(&rig, &rig.config, "sync");
    let open = rig.column(OPEN).await;
    assert_eq!(open, ["p.md held-p=one", "p.md other-p=z"]);
    carried_keeps_open(&rig, &vault, &open).await;
    let _ = std::fs::remove_dir_all(&vault.dir);
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: BORING_TEST_DATABASE_URL, BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn a_note_that_cannot_be_told_apart_keeps_pg_and_is_named() {
    let rig = Rig::empty("unsure").await;
    let vault = filled_vault(&rig, &["p"]).await;
    vault.bare("p", "held-p", "two", "body");
    vault.run(&rig, &vault.on_surreal, "sync");
    blank_on_surreal(&rig).await;
    pause().await;
    rig.pg
        .batch_execute(
            "UPDATE document SET updated_at = updated_at - interval '1 day', ingested_at = now();",
        )
        .await
        .unwrap();
    let open = rig.column(OPEN).await;
    let said = rig.passes(&["carry-back", "--apply", "--over-pg-writes"]);
    assert_eq!(rig.column(OPEN).await, open, "{said}");
    assert!(said.contains("가를 수 없는 노트 1건"), "{said}");
    assert!(said.contains("p.md"), "{said}");
    assert_eq!(rig.column("SELECT sha FROM document").await, [""], "{said}");
    let _ = std::fs::remove_dir_all(&vault.dir);
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: BORING_TEST_DATABASE_URL, BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn a_claims_only_note_pg_only_healed_takes_what_the_engine_wrote() {
    let rig = Rig::empty("bare_healed").await;
    let vault = filled_vault(&rig, &["p"]).await;
    let p = vault.path("p");
    rig.surreal
        .claim_slot_upsert(&ClaimWrite {
            subject: "held-p",
            predicate: "status",
            value: "newer",
            source_path: &p,
            valid_from_us: 1_900_000_000_123_457,
            embedding: &EMB,
            kind: "decision",
            confidence: "certain",
            anchor: None,
            anchor_hash: None,
            anchor_symbol: None,
        })
        .await
        .expect("claim");
    pause().await;
    rig.pg
        .batch_execute("DELETE FROM edge WHERE kind = 'claims'")
        .await
        .unwrap();
    vault.run(&rig, &rig.config, "sync");
    let said = rig.passes(&["carry-back", "--apply", "--over-pg-writes"]);
    assert_eq!(rig.column(OPEN).await, ["p.md held-p=newer"], "{said}");
    let _ = std::fs::remove_dir_all(&vault.dir);
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: BORING_TEST_DATABASE_URL, BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn a_value_the_engine_wrote_again_stays_open() {
    let rig = Rig::empty("asserted_again").await;
    let vault = filled_vault(&rig, &["p"]).await;
    let p = vault.path("p");
    rig.surreal
        .claim_slot_upsert(&ClaimWrite {
            subject: "held-p",
            predicate: "status",
            value: "one",
            source_path: &p,
            valid_from_us: 1_900_000_000_123_457,
            embedding: &EMB,
            kind: "decision",
            confidence: "certain",
            anchor: None,
            anchor_hash: None,
            anchor_symbol: None,
        })
        .await
        .expect("claim");
    let said = rig.passes(&["carry-back", "--apply"]);
    assert_eq!(rig.column(OPEN).await, ["p.md held-p=one"], "{said}");
    let _ = std::fs::remove_dir_all(&vault.dir);
    rig.done().await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: BORING_TEST_DATABASE_URL, BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn a_row_a_merge_deleted_and_the_engine_wrote_again_stays_open() {
    let rig = Rig::empty("merged_again").await;
    let vault = filled_vault(&rig, &["p"]).await;
    rig.surreal
        .run(
            "FOR $row IN SELECT VALUE cid FROM claim_row {
                 UPSERT type::record('claim_gone', $row) SET cid = $row, via = 'surreal';
             };
             DELETE claim_row; DELETE claim;",
        )
        .await
        .expect("gone");
    let p = vault.path("p");
    rig.surreal
        .claim_slot_upsert(&ClaimWrite {
            subject: "held-p",
            predicate: "status",
            value: "one",
            source_path: &p,
            valid_from_us: 1_900_000_000_123_457,
            embedding: &EMB,
            kind: "decision",
            confidence: "certain",
            anchor: None,
            anchor_hash: None,
            anchor_symbol: None,
        })
        .await
        .expect("claim");
    let said = rig.passes(&["carry-back", "--apply"]);
    assert_eq!(rig.column(OPEN).await, ["p.md held-p=one"], "{said}");
    let _ = std::fs::remove_dir_all(&vault.dir);
    rig.done().await;
}
