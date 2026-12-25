#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use drudge::frontmatter::FrontMatter;
use drudge::hook::{Env, recall, repo_table};
use drudge::store::{Doc, Store, SurrealClient, VectorRoute};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_postgres::NoTls;

const DIM: usize = 1024;
const QUERY: &str = "violet harbor lantern";
const NOW: [&str; 3] = ["/v/a.md", "/v/b.md", "/v/d.md"];
const CANDIDATE: [&str; 3] = ["/v/r.md", "/v/w.md", "/v/a.md"];

fn vector(rank: u8) -> Vec<f32> {
    let angle = 0.02 * f32::from(rank);
    let mut v = vec![0.0; DIM];
    v[0] = angle.cos();
    v[1] = angle.sin();
    v
}

async fn seed(store: &Store) {
    for (path, project, rank, content) in [
        ("/v/a.md", "elsewhere", 1, "plain words"),
        ("/v/b.md", "elsewhere", 2, "plain words"),
        ("/v/d.md", "elsewhere", 3, "plain words"),
        ("/v/e.md", "elsewhere", 4, "plain words"),
        ("/v/r.md", "mine", 5, "plain words"),
        ("/v/w.md", "elsewhere", 6, "a violet thing"),
    ] {
        let front = FrontMatter {
            origin: "personal".to_owned(),
            project: project.to_owned(),
            kind: "note".to_owned(),
            source_path: path.to_owned(),
            ..Default::default()
        };
        store
            .upsert_document(&front, "sha", SystemTime::now())
            .await
            .expect("document");
        store
            .upsert_chunk(&Doc {
                id: format!("{path}#0"),
                content: content.to_owned(),
                embedding: vector(rank),
                front,
                chunk_idx: 0,
            })
            .await
            .expect("chunk");
    }
}

struct Database {
    dsn: String,
    db: tokio_postgres::Client,
}

async fn connect(dsn: &str) -> tokio_postgres::Client {
    let (client, conn) = tokio_postgres::connect(dsn, NoTls).await.expect("connect");
    tokio::spawn(conn);
    client
}

async fn fresh_database(admin_dsn: &str, label: &str) -> Database {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("rank_{label}_{nanos}");
    connect(admin_dsn)
        .await
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .expect("create database");
    let (base, _) = admin_dsn.rsplit_once('/').expect("dsn has a database");
    let dsn = format!("{base}/{name}");
    seed(&Store::open(&dsn, DIM).await.expect("open store")).await;
    let db = connect(&dsn).await;
    Database { dsn, db }
}

impl Database {
    async fn events(&self, want: usize) -> Vec<(String, Value)> {
        let started = Instant::now();
        loop {
            let rows = self
                .db
                .query(
                    "SELECT event_name, attributes FROM event_log
                     WHERE component = 'recall-ranking' ORDER BY id",
                    &[],
                )
                .await
                .expect("events");
            if rows.len() >= want || started.elapsed() > Duration::from_secs(20) {
                return rows.iter().map(|r| (r.get(0), r.get(1))).collect();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn query_log_rows(&self) -> i64 {
        self.db
            .query_one("SELECT count(*) FROM query_log", &[])
            .await
            .expect("query_log")
            .get(0)
    }
}

async fn embed_stub() -> String {
    let seen: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
    let app = axum::Router::new().route(
        "/embeddings",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let seen = Arc::clone(&seen);
            async move {
                let input = body["input"].as_str().unwrap_or_default().to_owned();
                let calls = {
                    let mut seen = seen.lock().unwrap();
                    let calls = seen.entry(input.clone()).or_insert(0);
                    *calls += 1;
                    *calls
                };
                if input.contains("slowword") && calls == 2 {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
                if input.contains("breakword") && calls > 1 {
                    return Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
                }
                Ok(axum::Json(json!({"data": [{"embedding": vector(0)}]})))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

struct Engine {
    child: Child,
    url: String,
    _home: tempfile::TempDir,
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn serve_command(home: &std::path::Path, mode: &str) -> Command {
    let config = home.join("boring.json");
    std::fs::write(&config, r#"{"schema_version": 2}"#).expect("config");
    let mut command = Command::new(env!("CARGO_BIN_EXE_drudge"));
    command
        .arg("serve")
        .env_clear()
        .env("HOME", home)
        .env("BORING_CONFIG", &config)
        .env("BORING_RECALL_RANKING", mode)
        .env("BORING_SYNC_DISABLED", "1")
        .env("BORING_COMPACT_DISABLED", "1")
        .env("BORING_BRIEF_HOUR", "off")
        .current_dir(home)
        .stdin(Stdio::null());
    command
}

async fn engine(dsn: &str, mode: &str) -> Engine {
    let home = tempfile::tempdir().expect("home");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = format!("http://127.0.0.1:{port}");
    let child = serve_command(home.path(), mode)
        .env("BORING_VECTOR", "on")
        .env("PG_DSN", dsn)
        .env("BORING_LLM_BASE_URL", embed_stub().await)
        .env("BORING_HTTP_ADDR", format!("127.0.0.1:{port}"))
        .spawn()
        .expect("spawn drudge serve");
    let engine = Engine {
        child,
        url,
        _home: home,
    };
    let client = reqwest::Client::new();
    let started = Instant::now();
    while client
        .get(format!("{}/health", engine.url))
        .send()
        .await
        .is_err()
    {
        assert!(started.elapsed() < Duration::from_secs(30), "never came up");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    engine
}

async fn search(engine: &Engine, query: &str, repo: Option<&str>) -> (u16, String) {
    let mut body = json!({"query": query, "max_results": 3});
    if let Some(repo) = repo {
        body["repo"] = json!(repo);
    }
    let reply = reqwest::Client::new()
        .post(format!("{}/search", engine.url))
        .body(body.to_string())
        .send()
        .await
        .expect("search");
    let status = reply.status().as_u16();
    (status, reply.text().await.expect("body"))
}

fn paths(body: &str) -> Vec<String> {
    serde_json::from_str::<Value>(body).expect("json")["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .map(|h| h["source_path"].as_str().unwrap().to_owned())
        .collect()
}

fn admin_dsn() -> Option<String> {
    let dsn = std::env::var("BORING_TEST_DATABASE_URL").ok();
    if dsn.is_none() {
        eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
    }
    dsn
}

fn reader(url: &str) -> (bool, String) {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/recall-ranking.py");
    let out = Command::new("python3")
        .args([script, "--url", url])
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("python3");
    let text = [out.stdout, out.stderr].concat();
    (
        out.status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

#[test]
fn an_unknown_ranking_value_stops_the_engine_at_startup() {
    let home = tempfile::tempdir().expect("home");
    let mut child = serve_command(home.path(), "sometimes")
        .env("BORING_HTTP_ADDR", "127.0.0.1:0")
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn drudge serve");
    let started = Instant::now();
    while child.try_wait().expect("wait").is_none() {
        if started.elapsed() > Duration::from_secs(30) {
            child.kill().expect("kill");
            let started_anyway = "the engine started with an unknown BORING_RECALL_RANKING";
            assert_eq!(started_anyway, "");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().expect("output");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("BORING_RECALL_RANKING=\"sometimes\""),
        "{stderr}"
    );
}

#[tokio::test]
async fn record_mode_answers_the_same_bytes_and_writes_both_lists() {
    let Some(admin) = admin_dsn() else { return };
    let database = fresh_database(&admin, "record").await;
    let engine = engine(&database.dsn, "").await;

    let (ok, text) = reader(&engine.url);
    assert!(ok && text.trim() == "아직 기록 없음", "{text}");

    let without = search(&engine, QUERY, None).await;
    let with = search(&engine, QUERY, Some("mine")).await;
    assert_eq!(without.0, 200, "{}", without.1);
    assert_eq!(with, without, "record mode changes nothing in the answer");
    assert_eq!(paths(&with.1), NOW);

    let events = database.events(1).await;
    assert_eq!(events.len(), 1, "only the request naming a repo is written");
    let (name, a) = &events[0];
    assert_eq!(name, "compared");
    assert_eq!(a["mode"], "record");
    assert_eq!(a["served"], "now");
    assert_eq!(a["backend"], "pgvector");
    assert_eq!(a["repo"], "mine");
    assert_eq!(a["max_results"], 3);
    assert_eq!(a["query"], QUERY);
    assert_eq!(a["now"], json!(NOW));
    assert_eq!(
        a["candidate"],
        json!(CANDIDATE),
        "repo ranking lifts r, any-word lifts w, other repos' notes stay"
    );
    assert!(a["candidate_ms"].is_u64(), "{a}");
    assert_eq!(database.query_log_rows().await, 2);

    let (ok, text) = reader(&engine.url);
    assert!(ok, "{text}");
    assert!(text.starts_with("1개 중 목록이 다른 것 1개"), "{text}");
    assert!(text.contains("a.md") && text.contains("r.md"), "{text}");

    let home = tempfile::tempdir().expect("hook home");
    let cwd = home.path().join("work");
    let cwd = cwd.to_str().unwrap();
    let env = Env::from_pairs(&[
        ("HOME", home.path().to_str().unwrap()),
        ("BORING_DOOR_URL", &engine.url),
    ]);
    repo_table::write(&env, cwd, "personal", "mine").expect("repo table");
    let stdin = json!({"prompt": QUERY, "cwd": cwd, "session_id": "hook-1"}).to_string();
    recall::run(&stdin, &env).await;
    let events = database.events(2).await;
    assert_eq!(events.len(), 2, "the hook names the repo of its cwd");
    assert_eq!(events[1].1["repo"], "mine");

    let url = engine.url.clone();
    drop(engine);
    let (ok, text) = reader(&url);
    assert!(!ok && text.contains("engine unreachable"), "{text}");
}

#[tokio::test]
async fn a_failing_candidate_leaves_the_answer_and_one_failed_row() {
    let Some(admin) = admin_dsn() else { return };
    let database = fresh_database(&admin, "failed").await;
    let engine = engine(&database.dsn, "record").await;

    let (status, body) = search(&engine, "violet breakword", Some("mine")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(paths(&body), NOW);

    let events = database.events(1).await;
    assert_eq!(events.len(), 1);
    let (name, a) = &events[0];
    assert_eq!(name, "failed");
    assert_eq!(a["status"], "error");
    assert!(a["error"].as_str().unwrap().contains("500"), "{a}");
    assert_eq!(database.query_log_rows().await, 1);
    let (ok, text) = reader(&engine.url);
    assert!(ok && text.contains("실패 1건"), "{text}");
}

#[tokio::test]
async fn a_busy_candidate_is_skipped_and_the_logged_query_is_cut() {
    let Some(admin) = admin_dsn() else { return };
    let database = fresh_database(&admin, "busy").await;
    let engine = engine(&database.dsn, "record").await;

    let long = format!("violet slowword {}", "가".repeat(300));
    let (status, body) = search(&engine, &long, Some("mine")).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = search(&engine, QUERY, Some("mine")).await;
    assert_eq!(status, 200, "{body}");

    let events = database.events(2).await;
    let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["skipped", "compared"]);
    assert_eq!(events[0].1["query"], QUERY);
    assert_eq!(
        events[1].1["query"].as_str().unwrap(),
        long.chars().take(200).collect::<String>()
    );
    let (ok, text) = reader(&engine.url);
    assert!(ok && text.contains("건너뜀 1건"), "{text}");
}

#[tokio::test]
async fn on_serves_the_candidate_and_split_follows_the_first_hash_byte() {
    let Some(admin) = admin_dsn() else { return };
    let database = fresh_database(&admin, "switch").await;
    let query_of = |even: bool| {
        (0..1000)
            .map(|i| format!("{QUERY} {i}"))
            .find(|q| Sha256::digest(q.as_bytes())[0].is_multiple_of(2) == even)
            .unwrap()
    };
    let cases = [
        ("on", QUERY.to_owned(), "candidate", CANDIDATE),
        ("split", query_of(true), "candidate", CANDIDATE),
        ("split", query_of(false), "now", NOW),
    ];
    for (rows, (mode, query, served, list)) in (1..).zip(cases) {
        let engine = engine(&database.dsn, mode).await;
        let (status, body) = search(&engine, &query, Some("mine")).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(paths(&body), list, "{mode} {query}");
        let events = database.events(rows).await;
        assert_eq!(events.len(), rows, "one row per request naming a repo");
        let (name, a) = events.last().unwrap();
        assert_eq!(name, "compared");
        assert_eq!(a["mode"], mode);
        assert_eq!(a["served"], served);
        assert_eq!(a["now"], json!(NOW));
        assert_eq!(a["candidate"], json!(CANDIDATE));

        let (_, unnamed) = search(&engine, &query, None).await;
        assert_eq!(paths(&unnamed), NOW, "no repo, no switch");
    }
    assert_eq!(database.events(3).await.len(), 3);
    assert_eq!(database.query_log_rows().await, 6);
}

fn text_hits(hits: Vec<drudge::store::Hit>) -> Vec<String> {
    let mut found: Vec<String> = hits.into_iter().map(|h| h.source_path).collect();
    found.sort();
    found
}

async fn assert_word_matching(store: &Store) {
    let any = store
        .text_search_any_word(QUERY, 10, None, None)
        .await
        .expect("any word");
    assert_eq!(text_hits(any), ["/v/w.md"], "one word of three is enough");
    let all = store
        .text_search_filtered(QUERY, 10, None, None)
        .await
        .expect("all words");
    assert_eq!(text_hits(all), Vec::<String>::new(), "all words, as before");
    let both = store
        .text_search_filtered("violet thing", 10, None, None)
        .await
        .expect("all words");
    assert_eq!(text_hits(both), ["/v/w.md"]);
    let filtered = store
        .text_search_any_word(QUERY, 10, Some("mine"), None)
        .await
        .expect("any word in a project");
    assert_eq!(text_hits(filtered), Vec::<String>::new());
}

#[tokio::test]
async fn any_word_search_finds_a_one_word_match_on_pg() {
    let Some(admin) = admin_dsn() else { return };
    let database = fresh_database(&admin, "words").await;
    let store = Store::open(&database.dsn, DIM).await.expect("open store");
    assert_word_matching(&store).await;
}

#[tokio::test]
#[ignore = "needs a throwaway surreal: BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
async fn any_word_search_finds_a_one_word_match_on_surreal() {
    let dsn = std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL");
    let url = std::env::var("BORING_TEST_SURREAL_URL").expect("BORING_TEST_SURREAL_URL");
    let database = fresh_database(&dsn, "surreal").await;
    let config: drudge::config::SurrealConfig = serde_json::from_value(
        json!({"url": url, "namespace": "recall_rank", "database": "recall_rank"}),
    )
    .unwrap();
    let client = SurrealClient::new(config.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap();
    let pg = Store::open(&database.dsn, DIM).await.expect("open store");
    for table in client.fill_from(&pg).await.expect("fill") {
        assert!(table.same(), "{}", table.line());
    }
    let surreal = pg.with_vector_route(VectorRoute::Surreal(client));
    assert_word_matching(&surreal).await;

    let repo = drudge::retrieve::Ranking::AnyWordAndRepo("mine");
    let llm = drudge::llm::Llm::from_config(&{
        let mut cfg = drudge::config::BoringConfig::default();
        cfg.llm.base_url = embed_stub().await;
        cfg
    });
    let ranked = drudge::retrieve::retrieve_budget_staged(
        &surreal,
        &llm,
        QUERY,
        3,
        4000,
        &[],
        None,
        None,
        drudge::retrieve::FeedbackRead::Strict,
        repo,
    )
    .await
    .expect("candidate");
    let ranked: Vec<String> = ranked.into_iter().map(|h| h.source_path).collect();
    assert_eq!(ranked, CANDIDATE);
}
