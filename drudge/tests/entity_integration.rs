//! C-ENTITY-RS: the `entity` tool answers the same on both routes. A throwaway pg is filled with a
//! small graph, copied into a throwaway Surreal, and `entity::answer` is asked of the pg-backed and
//! the Surreal-backed store; each answer is checked against the values the fixture makes certain,
//! then the two are compared for equality.
//!
//! Needs a throwaway pgvector and a throwaway SurrealDB (the seed DELETEs every graph table). Run:
//!   BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!   BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \
//!   cargo test --test entity_integration -- --ignored --nocapture --test-threads=1
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use drudge::config::SurrealConfig;
use drudge::entity::{Ask, answer};
use drudge::frontmatter::{Author, FrontMatter};
use drudge::store::{Doc, Store, SurrealClient, VectorRoute};
use serde_json::{Value, json};
use tokio_postgres::NoTls;

const DIM: usize = 1024;

fn env(name: &str) -> String {
    std::env::var(name).expect(name)
}

fn nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

fn client_at(namespace: &str) -> SurrealClient {
    let config: SurrealConfig = serde_json::from_value(
        json!({"url": env("BORING_TEST_SURREAL_URL"), "namespace": namespace, "database": namespace}),
    )
    .unwrap();
    SurrealClient::new(config.settings(&|n| std::env::var(n).ok()).unwrap()).unwrap()
}

fn path(name: &str) -> String {
    format!("/vault/wiki/ent-{name}.md")
}

/// Mostly along axis `a`, a little along axis `b`.
fn emb(a: usize, b: usize, tilt: f32) -> Vec<f32> {
    let mut v = vec![0.0_f32; DIM];
    v[a] = 1.0;
    v[b] = tilt;
    v
}

/// (name, origin, age in hours, chunk embeddings)
type Note = (&'static str, &'static str, u64, Vec<Vec<f32>>);

fn notes() -> Vec<Note> {
    vec![
        // alpha + beta: along axis 0
        ("a0", "personal", 100, vec![emb(0, 9, 0.1), emb(0, 9, 0.3)]),
        ("a1", "personal", 50, vec![emb(0, 9, 0.2)]),
        ("a2", "personal", 10, vec![emb(0, 8, 0.2)]),
        ("a3", "company", 1, vec![emb(0, 9, 0.1)]),
        // gamma: along axis 1
        ("g0", "personal", 30, vec![emb(1, 9, 0.1)]),
        ("g1", "personal", 20, vec![emb(1, 8, 0.2)]),
        // the note to propose for: axis 1, a little axis 0, no concepts
        ("t", "personal", 5, vec![emb(1, 0, 0.2)]),
        // no embedding at all
        ("bare", "personal", 2, vec![]),
    ]
}

async fn seed(pg: &Store, db: &tokio_postgres::Client) {
    db.batch_execute(
        "DELETE FROM claim; DELETE FROM edge; DELETE FROM node; DELETE FROM document;",
    )
    .await
    .unwrap();
    let now = SystemTime::now();
    for (name, origin, age, chunks) in notes() {
        let front = FrontMatter {
            origin: origin.to_owned(),
            project: "ent".to_owned(),
            kind: "note".to_owned(),
            source_path: path(name),
            title: Some(format!("note {name}")),
            author: Author::Unknown,
            ..Default::default()
        };
        pg.upsert_document(
            &front,
            &format!("sha-{name}"),
            now - Duration::from_hours(age),
        )
        .await
        .unwrap();
        for (idx, embedding) in chunks.into_iter().enumerate() {
            pg.upsert_chunk(&Doc {
                id: format!("{}#{idx}", path(name)),
                content: format!("{name} chunk {idx}"),
                embedding,
                front: front.clone(),
                chunk_idx: idx,
            })
            .await
            .unwrap();
        }
    }
    for (id, label) in [
        ("concept:alpha", "Alpha"),
        ("concept:beta", "beta"),
        ("concept:gamma", "Gamma"),
        ("concept:delta", "delta"),
        ("concept:alphabet", "alphabet"),
        ("concept:cpp", "C++"),
    ] {
        db.execute(
            "INSERT INTO node (id, kind, label) VALUES ($1, 'concept', $2) ON CONFLICT DO NOTHING",
            &[&id, &label],
        )
        .await
        .unwrap();
    }
    let about = [
        ("a0", "alpha"),
        ("a1", "alpha"),
        ("a2", "alpha"),
        ("a3", "alpha"),
        ("a0", "beta"),
        ("a1", "beta"),
        ("g0", "gamma"),
        ("g1", "gamma"),
        ("a2", "delta"),
        ("g0", "cpp"),
    ];
    // an edge whose note is not in `document`: it must count toward nothing, on either route
    db.execute(
        "INSERT INTO edge (src, dst, kind) VALUES ($1, 'concept:delta', 'about') ON CONFLICT DO NOTHING",
        &[&format!("doc:{}", path("ghost"))],
    )
    .await
    .unwrap();
    for (n, c) in about {
        db.execute(
            "INSERT INTO edge (src, dst, kind) VALUES ($1, $2, 'about') ON CONFLICT DO NOTHING",
            &[&format!("doc:{}", path(n)), &format!("concept:{c}")],
        )
        .await
        .unwrap();
    }
}

async fn pair() -> (Store, Store) {
    let dsn = env("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let db = {
        let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
        tokio::spawn(conn);
        db
    };
    seed(&pg, &db).await;
    let client = client_at(&format!("entity_{}", nanos()));
    let tables = client.fill_from(&pg).await.expect("fill");
    assert!(tables.iter().all(drudge::store::FillTable::same), "fill");
    let routed = Store::open(&dsn, DIM)
        .await
        .unwrap()
        .with_vector_route(VectorRoute::Surreal(client));
    (pg, routed)
}

/// The answer on both routes, equal; returns it.
async fn both(pg: &Store, sur: &Store, ask: &Ask, limit: usize, exclude: &[String]) -> Value {
    let a = answer(pg, ask, limit, exclude).await.unwrap();
    let b = answer(sur, ask, limit, exclude).await.unwrap();
    println!("C-ENTITY-RS {ask:?}: pg == surreal: {}", a == b);
    assert_eq!(a, b, "{ask:?}: pg answer vs Surreal answer");
    a
}

fn find(name: &str) -> Ask {
    Ask::Find(name.to_owned())
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn find_counts_notes_orders_them_and_names_the_neighbours_on_both_routes() {
    let (pg, sur) = pair().await;
    let none: Vec<String> = Vec::new();
    let company = vec!["company".to_owned()];

    let hit = both(&pg, &sur, &find("Alpha"), 10, &none).await;
    assert_eq!(hit["found"], json!(true));
    assert_eq!(hit["id"], json!("concept:alpha"));
    assert_eq!(hit["note_count"], json!(4));
    let recent: Vec<&str> = hit["recent_notes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["source_path"].as_str().unwrap())
        .collect();
    assert_eq!(
        recent,
        [path("a3"), path("a2"), path("a1"), path("a0")],
        "newest first"
    );
    assert_eq!(hit["recent_notes"][0]["title"], json!("note a3"));
    let co: Vec<(&str, i64)> = hit["co_occurring"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["id"].as_str().unwrap(),
                c["shared_notes"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(co, [("concept:beta", 2), ("concept:delta", 1)]);

    let capped = both(&pg, &sur, &find("alpha"), 2, &none).await;
    assert_eq!(capped["recent_notes"].as_array().unwrap().len(), 2);
    assert_eq!(
        capped["note_count"],
        json!(4),
        "the count is not cut by limit"
    );

    let policy = both(&pg, &sur, &find("alpha"), 10, &company).await;
    assert_eq!(
        policy["note_count"],
        json!(3),
        "a hidden origin is not counted"
    );
    assert!(
        !policy.to_string().contains(&path("a3")),
        "a hidden origin is not listed"
    );

    let cpp = both(&pg, &sur, &find("C++"), 10, &none).await;
    assert_eq!(cpp["id"], json!("concept:cpp"), "c++ -> cpp");
    let pound = both(&pg, &sur, &find("Hand-Off Alpha"), 10, &none).await;
    assert_eq!(pound["found"], json!(false), "slug handoffalpha is unknown");
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn an_unknown_name_is_a_miss_with_near_names_not_an_error() {
    let (pg, sur) = pair().await;
    let miss = both(&pg, &sur, &find("alph"), 10, &[]).await;
    assert_eq!(miss["found"], json!(false));
    assert_eq!(miss["slug"], json!("alph"));
    let near: Vec<&str> = miss["near"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        near,
        ["concept:alpha", "concept:alphabet"],
        "prefix, shorter first"
    );
    assert_eq!(miss["near"][0]["note_count"], json!(4));
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn propose_ranks_established_concepts_by_embedding_closeness_on_both_routes() {
    let (pg, sur) = pair().await;
    let hit = both(&pg, &sur, &Ask::Propose(path("t")), 10, &[]).await;
    let ids: Vec<&str> = hit["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        ["concept:gamma", "concept:alpha", "concept:beta"],
        "closest first; delta and cpp have one note and are not established"
    );
    assert_eq!(hit["considered_concepts"], json!(3));
    let scores: Vec<f64> = hit["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["score"].as_f64().unwrap())
        .collect();
    assert!(
        scores[0] > 0.9 && scores[0] > scores[1] && scores[1] >= scores[2],
        "{scores:?}"
    );
    assert_eq!(hit["candidates"][1]["note_count"], json!(4));

    // a note already on gamma is not offered gamma again
    let on_gamma = both(&pg, &sur, &Ask::Propose(path("g0")), 10, &[]).await;
    assert!(!on_gamma["candidates"].to_string().contains("concept:gamma"));

    // under the policy the company note no longer counts toward alpha's centroid or size
    let company = vec!["company".to_owned()];
    let hidden = both(&pg, &sur, &Ask::Propose(path("t")), 10, &company).await;
    assert_eq!(hidden["candidates"][1]["note_count"], json!(3));

    // delta has one real note (a2) and one orphan edge: not established, so never a candidate
    assert!(
        !hit["candidates"].to_string().contains("concept:delta"),
        "an orphan edge made delta established"
    );
    let delta = both(&pg, &sur, &find("delta"), 10, &[]).await;
    assert_eq!(
        delta["note_count"],
        json!(1),
        "an orphan edge is not a note"
    );

    // a note the policy hides cannot be proposed for: its own concepts would be offered back
    for store in [&pg, &sur] {
        let hidden = answer(store, &Ask::Propose(path("a3")), 10, &company)
            .await
            .unwrap_err();
        assert!(hidden.to_string().contains("no note"), "{hidden}");
    }
    let shown = both(&pg, &sur, &Ask::Propose(path("a3")), 10, &[]).await;
    assert!(!shown["candidates"].to_string().contains("concept:alpha"));

    let bare = both(&pg, &sur, &Ask::Propose(path("bare")), 10, &[]).await;
    assert_eq!(bare["candidates"], json!([]));
    assert!(
        bare["reason"]
            .as_str()
            .unwrap()
            .contains("no chunk embedding")
    );

    for store in [&pg, &sur] {
        let err = answer(
            store,
            &Ask::Propose("/vault/wiki/ent-nope.md".to_owned()),
            10,
            &[],
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no note"), "{err}");
    }
}
