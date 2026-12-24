//! C-SUR-FAST1: the filtered vector searches on `backend=surreal` let the same rows through as
//! pg's SQL, hold as many rows as the filter admits even when the graph walk comes back short, and
//! have the indexes that keep the server from reading a record per candidate.
//!
//! The seed goes into pg and `fill_from` copies it, so both backends answer over the same rows; the
//! corpus is under pg's 40-candidate window where the two are compared. Run (throwaway pg, emptied
//! by each test, and a throwaway `SurrealDB`):
//!   `BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \`
//!   `BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \`
//!   `cargo test --test surreal_filtered_search -- --ignored --test-threads=1`
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use drudge::config::SurrealConfig;
use drudge::frontmatter::FrontMatter;
use drudge::store::{Doc, Store, SurrealClient, VectorRoute};
use drudge::vector::VectorIndex;
use serde_json::json;
use tokio_postgres::NoTls;

const DIM: usize = 1024;

/// Distance to `query()` grows with `rank`; no two ranks tie.
fn ranked(rank: u16) -> Vec<f32> {
    let angle = 0.02 * f32::from(rank + 1);
    let mut v = vec![0.0; DIM];
    v[0] = angle.cos();
    v[1] = angle.sin();
    v
}

fn query() -> Vec<f32> {
    let mut v = vec![0.0; DIM];
    v[0] = 1.0;
    v
}

struct Note {
    path: String,
    project: &'static str,
    origin: &'static str,
    age_hours: u64,
    kind: &'static str,
    anchor: Option<&'static str>,
    stale: bool,
}

impl Default for Note {
    fn default() -> Self {
        Self {
            path: String::new(),
            project: "alpha",
            origin: "personal",
            age_hours: 1,
            kind: "decision",
            anchor: None,
            stale: false,
        }
    }
}

/// Both backends over the same rows: note `i` has one chunk and one claim at distance rank `i`.
struct Pair {
    pg: Store,
    surreal: Store,
    client: SurrealClient,
}

async fn pair(namespace: &str, ef: usize, notes: &[Note]) -> Pair {
    let dsn = std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL");
    let url = std::env::var("BORING_TEST_SURREAL_URL").expect("BORING_TEST_SURREAL_URL");
    let config: SurrealConfig = serde_json::from_value(
        json!({"url": url, "namespace": namespace, "database": namespace, "ef": ef}),
    )
    .unwrap();
    let client = SurrealClient::new(config.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap();
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
    tokio::spawn(conn);
    db.batch_execute("DELETE FROM claim; DELETE FROM document;")
        .await
        .unwrap();
    let now = SystemTime::now();
    for (i, n) in notes.iter().enumerate() {
        let front = FrontMatter {
            origin: n.origin.to_string(),
            project: n.project.to_string(),
            kind: "note".to_string(),
            source_path: n.path.clone(),
            ..Default::default()
        };
        let embedding = ranked(u16::try_from(i).unwrap());
        pg.upsert_document(&front, "sha", now - Duration::from_hours(n.age_hours))
            .await
            .expect("document");
        pg.upsert_chunk(&Doc {
            id: format!("{}#0", n.path),
            content: format!("chunk {i}"),
            embedding: embedding.clone(),
            front,
            chunk_idx: 0,
        })
        .await
        .expect("chunk");
        pg.upsert_claim(
            &format!("s{i}"),
            "observed",
            "a value long enough to be read",
            &n.path,
            now - Duration::from_hours(1),
            &embedding,
            n.kind,
            "certain",
        )
        .await
        .expect("claim");
        db.execute(
            "UPDATE claim SET anchor = $2, stale_at = CASE WHEN $3 THEN now() END WHERE subject = $1;",
            &[&format!("s{i}"), &n.anchor, &n.stale],
        )
        .await
        .expect("anchor and stale mark");
    }
    for t in client.fill_from(&pg).await.expect("fill") {
        assert!(t.same(), "fill must copy every row: {}", t.line());
    }
    let surreal = Store::open(&dsn, DIM)
        .await
        .expect("open store")
        .with_vector_route(VectorRoute::Surreal(client.clone()));
    Pair {
        pg,
        surreal,
        client,
    }
}

async fn chunk_ids(s: &Store, k: usize, project: Option<&str>, since: Option<i32>) -> Vec<String> {
    s.vector_search_filtered(&query(), k, project, since)
        .await
        .expect("chunk search")
        .into_iter()
        .map(|h| h.id)
        .collect()
}

#[derive(Default, Debug)]
struct Ask<'a> {
    exclude: Vec<String>,
    project: Option<&'a str>,
    kinds: Option<Vec<String>>,
    anchor: Option<&'a str>,
    stale: bool,
}

async fn subjects(s: &Store, k: i64, a: &Ask<'_>) -> Vec<String> {
    s.current_claims(
        &query(),
        k,
        &a.exclude,
        a.project,
        a.kinds.as_deref(),
        a.anchor,
        a.stale,
    )
    .await
    .expect("claim search")
    .into_iter()
    .map(|c| c.claim.subject)
    .collect()
}

/// One row per way a filter can say no, each nearer to the query than a row it lets through.
fn mixed() -> Vec<Note> {
    let n = |path: &str| Note {
        path: path.to_owned(),
        ..Default::default()
    };
    vec![
        Note {
            age_hours: 200,
            ..n("/v/old-nearest.md")
        },
        Note {
            project: "",
            ..n("/v/empty-near.md")
        },
        Note {
            project: "Bad Slug",
            ..n("/v/slug-near.md")
        },
        Note {
            stale: true,
            ..n("/v/stale.md")
        },
        n("/v/daily-brief-2026-01-01.md"),
        Note {
            origin: "company",
            ..n("/v/company.md")
        },
        Note {
            age_hours: 200,
            ..n("/v/old.md")
        },
        Note {
            kind: "risk",
            anchor: Some("repo:src/a_b.rs:1"),
            ..n("/v/anchored.md")
        },
        Note {
            anchor: Some("repo:src/axb.rs:1"),
            ..n("/v/anchored-other.md")
        },
        Note {
            anchor: Some("repo:src/a_b.rs:9"),
            stale: true,
            ..n("/v/anchored-stale.md")
        },
        n("/v/plain.md"),
        Note {
            project: "",
            age_hours: 200,
            ..n("/v/empty-old.md")
        },
        Note {
            project: "",
            origin: "company",
            ..n("/v/empty-company.md")
        },
        Note {
            project: "beta",
            ..n("/v/beta.md")
        },
        Note {
            anchor: Some("repo:axb.rs/mod.rs:1"),
            ..n("/v/anchored-far.md")
        },
    ]
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn every_filter_lets_the_same_rows_through_as_pg() {
    let p = pair("ff_same", 2000, &mixed()).await;

    let mut sizes = Vec::new();
    for project in [
        None,
        Some(""),
        Some("alpha"),
        Some("Bad Slug"),
        Some("gone"),
    ] {
        for since in [None, Some(48)] {
            for k in [2, 10] {
                let want = chunk_ids(&p.pg, k, project, since).await;
                let got = chunk_ids(&p.surreal, k, project, since).await;
                assert_eq!(got, want, "chunk project={project:?} since={since:?} k={k}");
                sizes.push(want.len());
            }
        }
    }
    assert!(
        sizes.contains(&0) && sizes.contains(&2) && sizes.contains(&10),
        "the chunk cases must cover empty, cut and whole answers: {sizes:?}"
    );

    let company = || vec!["company".to_owned()];
    let risk = || Some(vec!["risk".to_owned()]);
    let mut asks = vec![
        Ask::default(),
        Ask {
            stale: true,
            ..Default::default()
        },
        Ask {
            exclude: company(),
            ..Default::default()
        },
        Ask {
            exclude: company(),
            project: Some(""),
            ..Default::default()
        },
        Ask {
            kinds: risk(),
            ..Default::default()
        },
        Ask {
            kinds: risk(),
            project: Some("beta"),
            ..Default::default()
        },
    ];
    for project in ["", "alpha", "Bad Slug", "gone"] {
        asks.push(Ask {
            project: Some(project),
            ..Default::default()
        });
    }
    // `_` in an anchor path is a plain character: `src/a_b.rs` must not match `src/axb.rs`.
    // `axb.rs` is a path of its own and also the end of a nearer one.
    for anchor in ["src/a_b.rs", "src/", "a_b.rs", "axb.rs", "src/none"] {
        for stale in [false, true] {
            asks.push(Ask {
                anchor: Some(anchor),
                stale,
                ..Default::default()
            });
        }
    }
    for a in &asks {
        for k in [1, 2, 20] {
            assert_eq!(
                subjects(&p.surreal, k, a).await,
                subjects(&p.pg, k, a).await,
                "{a:?} k={k}"
            );
        }
    }
    assert_eq!(
        subjects(
            &p.surreal,
            20,
            &Ask {
                anchor: Some("src/a_b.rs"),
                ..Default::default()
            }
        )
        .await,
        ["s7"],
        "one live claim under that path"
    );
}

/// 80 nearer claims are dropped by a filter the graph walk does not see, and the widest walk
/// allowed (`ef` 60) returns only those: without the exact read the answer would be empty.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn claims_behind_the_widest_walk_are_still_found() {
    let mut notes: Vec<Note> = (0..80)
        .map(|i| Note {
            path: format!("/v/company-{i}.md"),
            origin: "company",
            ..Default::default()
        })
        .collect();
    notes.extend((0..3).map(|i| Note {
        path: format!("/v/personal-{i}.md"),
        ..Default::default()
    }));
    let p = pair("ff_claim_short", 60, &notes).await;
    for project in [None, Some("alpha")] {
        let ask = Ask {
            exclude: vec!["company".to_owned()],
            project,
            ..Default::default()
        };
        assert_eq!(
            subjects(&p.surreal, 5, &ask).await,
            ["s80", "s81", "s82"],
            "project={project:?}"
        );
        assert_eq!(subjects(&p.surreal, 2, &ask).await, ["s80", "s81"]);
    }
}

/// A TCP relay in front of the test `SurrealDB` that keeps every byte the client sends, so a test
/// can read which statement a search put on the wire.
fn recording_relay() -> (String, Arc<Mutex<Vec<u8>>>) {
    let upstream = std::env::var("BORING_TEST_SURREAL_URL").expect("BORING_TEST_SURREAL_URL");
    let upstream = upstream
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_owned();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind relay");
    let url = format!("http://{}", listener.local_addr().expect("relay address"));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&sent);
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.expect("accept");
            let mut server = TcpStream::connect(&upstream).expect("connect upstream");
            let (mut answers, mut back) = (
                server.try_clone().expect("clone server"),
                client.try_clone().expect("clone client"),
            );
            std::thread::spawn(move || std::io::copy(&mut answers, &mut back));
            let record = Arc::clone(&record);
            std::thread::spawn(move || {
                let mut buf = vec![0_u8; 65_536];
                loop {
                    let n = match client.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    record
                        .lock()
                        .expect("record lock")
                        .extend_from_slice(&buf[..n]);
                    if server.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    (url, sent)
}

/// The hits of a "last 48 hours" search for two chunks, and everything it sent to the server.
async fn recent_two_on_the_wire(namespace: &str) -> (Vec<String>, String) {
    let (url, sent) = recording_relay();
    let config: SurrealConfig = serde_json::from_value(
        json!({"url": url, "namespace": namespace, "database": namespace, "ef": 2000}),
    )
    .unwrap();
    let client = SurrealClient::new(config.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap();
    let dsn = std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL");
    let store = Store::open(&dsn, DIM)
        .await
        .expect("open store")
        .with_vector_route(VectorRoute::Surreal(client));
    let ids = chunk_ids(&store, 2, None, Some(48)).await;
    let wire = String::from_utf8_lossy(&sent.lock().expect("record lock")).into_owned();
    (ids, wire)
}

/// `total` notes, those in `recent` updated an hour ago and the rest 200 hours ago. An old note
/// ranks nearer than every recent one, so an answer that ignores the window is visibly wrong.
fn aged(recent: std::ops::Range<usize>, total: usize) -> Vec<Note> {
    (0..total)
        .map(|i| Note {
            path: format!("/v/a{i:02}.md"),
            age_hours: if recent.contains(&i) { 1 } else { 200 },
            ..Default::default()
        })
        .collect()
}

/// A window that admits a small share of the table is compared row by row (`<|k,COSINE|>`): on
/// 71,533 real chunks a walk restricted to 2,192 of them took 1.0 s and the comparison 0.2 s.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_narrow_window_compares_every_admitted_chunk_instead_of_walking_the_graph() {
    let p = pair("ff_narrow", 2000, &aged(3..6, 33)).await;
    let (ids, wire) = recent_two_on_the_wire("ff_narrow").await;
    assert_eq!(ids, ["/v/a03.md#0", "/v/a04.md#0"]);
    assert_eq!(ids, chunk_ids(&p.pg, 2, None, Some(48)).await);
    assert!(wire.contains("<|2,COSINE|>"), "no exact read on the wire");
    assert!(!wire.contains("<|2,2000|>"), "the graph was walked");
}

/// A window that admits most of the table keeps the walk: on a 5,478-row table admitted whole the
/// walk took 19 ms and the row-by-row comparison 425 ms.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_wide_window_still_walks_the_graph() {
    pair("ff_wide", 2000, &aged(2..14, 14)).await;
    let (ids, wire) = recent_two_on_the_wire("ff_wide").await;
    assert_eq!(ids, ["/v/a02.md#0", "/v/a03.md#0"]);
    assert!(wire.contains("<|2,2000|>"), "no graph walk on the wire");
    assert!(
        !wire.contains("COSINE|>"),
        "the rows were compared one by one"
    );
}

/// The row-by-row comparison answers nothing, without an error, to a vector of the wrong length. The
/// search must refuse it as the walk does, whether the narrow window holds rows or none.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_question_of_the_wrong_length_is_refused_in_a_narrow_window() {
    for (namespace, recent) in [("ff_dim_rows", 3..6), ("ff_dim_empty", 0..0)] {
        let p = pair(namespace, 2000, &aged(recent, 33)).await;
        let answer = p
            .surreal
            .vector_search_filtered(&[1.0, 0.0, 0.0], 2, None, Some(48))
            .await;
        let error = format!("{:#}", answer.expect_err(namespace));
        assert!(error.contains("dimension"), "{namespace}: {error}");
    }
}

/// `ef` 3 lets the walk hold three rows at most, so a question for ten comes back short.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn chunks_the_walk_did_not_reach_are_still_found() {
    let notes: Vec<Note> = (0..12)
        .map(|i| Note {
            path: format!("/v/n{i:02}.md"),
            project: if i % 2 == 0 { "" } else { "alpha" },
            ..Default::default()
        })
        .collect();
    let p = pair("ff_chunk_short", 3, &notes).await;
    let ids = |keep: &dyn Fn(usize) -> bool, k: usize| -> Vec<String> {
        (0..12)
            .filter(|i| keep(*i))
            .take(k)
            .map(|i| format!("/v/n{i:02}.md#0"))
            .collect()
    };
    assert_eq!(
        chunk_ids(&p.surreal, 5, Some(""), None).await,
        ids(&|i| i % 2 == 0, 5)
    );
    assert_eq!(
        chunk_ids(&p.surreal, 5, Some("alpha"), None).await,
        ids(&|i| i % 2 == 1, 5),
        "a project table's walk can fall short too"
    );
    assert_eq!(
        chunk_ids(&p.surreal, 10, None, Some(48)).await,
        ids(&|_| true, 10)
    );
}

/// A refill empties the store in two steps (the marked tables in the guard's transaction, the rest
/// after it) and must come back with every index once; `claim_row` and `claim` rows must be found
/// by their record key, which is how anchors and stale marks are written.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_refill_keeps_every_index_and_keys_every_claim_by_its_cid() {
    let p = pair("ff_refill", 2000, &mixed()).await;
    for round in ["first fill", "refill"] {
        for (table, want) in [
            (
                "chunk",
                vec![
                    "chunk_content_ft",
                    "chunk_embedding",
                    "chunk_project",
                    "chunk_source_path",
                    "chunk_updated",
                ],
            ),
            (
                "chunk_p_alpha",
                vec![
                    "chunk_p_alpha_embedding",
                    "chunk_p_alpha_source_path",
                    "chunk_p_alpha_updated",
                ],
            ),
            (
                "claim",
                vec![
                    "claim_anchor",
                    "claim_embedding",
                    "claim_project",
                    "claim_source_path",
                ],
            ),
            (
                "claim_row",
                vec!["claim_row_kind", "claim_row_path", "claim_row_slot"],
            ),
            ("document", vec!["document_source_path"]),
        ] {
            let info = p.client.run(&format!("INFO FOR TABLE {table};")).await;
            let info = info.expect("info").remove(0);
            let mut have: Vec<&String> = info["indexes"].as_object().unwrap().keys().collect();
            have.sort();
            assert_eq!(have, want, "{round}: {table}");
        }
        for table in ["claim", "claim_row"] {
            let sql = format!("SELECT VALUE record::id(id) = cid FROM {table};");
            let keyed = p.client.run(&sql).await.expect("keys").remove(0);
            let keyed = keyed.as_array().unwrap();
            assert!(!keyed.is_empty() && keyed.iter().all(|k| k == &json!(true)));
        }
        p.client.fill_from(&p.pg).await.expect("refill");
    }
}

/// The speed itself needs the real corpus; what a small one can hold is the plan: the server must
/// answer the filter from an index (`prefilter_tier`) and leave nothing to check on the record
/// (`predicate` on the `KnnScan`), or it reads every candidate's record again.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn the_pushed_down_filters_are_answered_by_an_index() {
    fn scan(node: &serde_json::Value) -> Option<&serde_json::Value> {
        if node["operator"] == "KnnScan" {
            return Some(node);
        }
        node["children"].as_array()?.iter().find_map(scan)
    }
    let p = pair("ff_plan", 2000, &mixed()).await;
    let v = serde_json::to_string(&query()).unwrap();
    for (table, cond) in [
        ("chunk", "project = ''"),
        ("chunk", "doc_updated_us >= 5"),
        ("chunk", "project = '' AND doc_updated_us >= 5"),
        ("chunk_p_alpha", "doc_updated_us >= 5"),
        ("claim", "project = 'alpha'"),
    ] {
        let sql = format!(
            "SELECT cid, vector::distance::knn() AS d FROM {table} \
             WHERE embedding <|5,2000|> {v} AND {cond} ORDER BY d ASC EXPLAIN FULL;"
        );
        let plan = p.client.run(&sql).await.expect("explain").remove(0);
        let knn = scan(&plan).expect("a KNN question scans its HNSW index");
        let attrs = &knn["attributes"];
        assert!(
            attrs["prefilter_tier"].is_string() && attrs["predicate"].is_null(),
            "{table} {cond}: {attrs}"
        );
    }
    let sql = "SELECT cid FROM claim WHERE anchor >= '' EXPLAIN;";
    let plan = p.client.run(sql).await.expect("explain").remove(0);
    assert!(plan.to_string().contains("claim_anchor"), "{plan}");
}
