//! C-ENTITY-RS: how long `entity` takes on a store of realistic shape, on both routes. A throwaway
//! pg is filled with `NOTES` notes (3 chunks of 1024 floats each), `CONCEPTS` concepts (a few of
//! them hubs used by a third of the notes) and their `about` edges, copied into a throwaway
//! Surreal, and `propose` / `find` are timed on each route. The two answers must be the same.
//!
//! Needs a throwaway pgvector and a throwaway SurrealDB (the seed DELETEs every graph table). Run:
//!   BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!   BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \
//!   cargo test --release --test entity_scale -- --ignored --nocapture --test-threads=1
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use drudge::config::SurrealConfig;
use drudge::entity::{Ask, answer};
use drudge::frontmatter::{Author, FrontMatter};
use drudge::store::{Doc, Store, SurrealClient, VectorRoute};
use serde_json::json;
use tokio_postgres::NoTls;

const DIM: usize = 1024;
const NOTES: usize = 5_000;
const CONCEPTS: usize = 2_500;
const TOPICS: usize = 100;
const CHUNKS: usize = 3;
/// One propose or find call, on either route, at this shape.
const BUDGET_MS: u128 = 1_000;

fn env(name: &str) -> String {
    std::env::var(name).expect(name)
}

fn nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

fn path(i: usize) -> String {
    format!("/vault/wiki/scale-{i}.md")
}

/// A cheap deterministic stream in [-0.5, 0.5).
fn noise(state: &mut u64) -> f32 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    #[allow(clippy::cast_precision_loss)]
    let unit = (*state >> 40) as f32 / (1_u64 << 24) as f32;
    unit - 0.5
}

/// A note of topic `t`: its own axis plus noise on every dimension.
fn embedding(t: usize, state: &mut u64) -> Vec<f32> {
    let mut v: Vec<f32> = (0..DIM).map(|_| noise(state) * 0.4).collect();
    v[t] += 1.0;
    v
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn entity_on_five_thousand_notes_both_routes() {
    let dsn = env("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
    tokio::spawn(conn);
    db.batch_execute(
        "DELETE FROM claim; DELETE FROM edge; DELETE FROM node; DELETE FROM document;",
    )
    .await
    .unwrap();

    let started = Instant::now();
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let now = SystemTime::now();
    for i in 0..NOTES {
        let front = FrontMatter {
            origin: if i % 20 == 0 { "company" } else { "personal" }.to_owned(),
            project: "scale".to_owned(),
            kind: "note".to_owned(),
            source_path: path(i),
            title: Some(format!("note {i}")),
            author: Author::Unknown,
            ..Default::default()
        };
        pg.upsert_document(
            &front,
            &format!("sha-{i}"),
            now - Duration::from_secs(u64::try_from(i).unwrap() * 60),
        )
        .await
        .unwrap();
        for idx in 0..CHUNKS {
            pg.upsert_chunk(&Doc {
                id: format!("{}#{idx}", path(i)),
                content: format!("note {i} chunk {idx}"),
                embedding: embedding(i % TOPICS, &mut state),
                front: front.clone(),
                chunk_idx: idx,
            })
            .await
            .unwrap();
        }
    }
    db.batch_execute(&format!(
        "INSERT INTO node (id, kind, label)
           SELECT 'concept:c' || g, 'concept', 'C' || g FROM generate_series(0, {last}) g
           ON CONFLICT DO NOTHING;
         -- every note: 3 concepts of its own topic (topic t owns concepts t, t+100, ...), plus a hub
         INSERT INTO edge (src, dst, kind)
           SELECT 'doc:/vault/wiki/scale-' || n || '.md',
                  'concept:c' || (((n % {topics}) + {topics} * ((n / {topics} + k) % {per_topic}))),
                  'about'
           FROM generate_series(0, {notes_last}) n, generate_series(0, 2) k
           ON CONFLICT DO NOTHING;
         INSERT INTO node (id, kind, label) VALUES ('concept:hub', 'concept', 'Hub') ON CONFLICT DO NOTHING;
         INSERT INTO edge (src, dst, kind)
           SELECT 'doc:/vault/wiki/scale-' || n || '.md', 'concept:hub', 'about'
           FROM generate_series(0, {notes_last}) n WHERE n % 3 = 0 ON CONFLICT DO NOTHING;",
        last = CONCEPTS - 1,
        topics = TOPICS,
        per_topic = CONCEPTS / TOPICS,
        notes_last = NOTES - 1,
    ))
    .await
    .unwrap();
    println!("seed pg: {:.1}s", started.elapsed().as_secs_f64());

    let started = Instant::now();
    let client = {
        let config: SurrealConfig = serde_json::from_value(json!({
            "url": env("BORING_TEST_SURREAL_URL"),
            "namespace": "entity_scale",
            "database": "entity_scale",
        }))
        .unwrap();
        SurrealClient::new(config.settings(&|n| std::env::var(n).ok()).unwrap()).unwrap()
    };
    let tables = client.fill_from(&pg).await.expect("fill");
    assert!(tables.iter().all(drudge::store::FillTable::same), "fill");
    println!(
        "fill surreal ({}): {:.1}s",
        nanos() % 1000,
        started.elapsed().as_secs_f64()
    );
    let sur = Store::open(&dsn, DIM)
        .await
        .unwrap()
        .with_vector_route(VectorRoute::Surreal(client));

    let company = vec!["company".to_owned()];
    for (label, ask) in [
        ("propose", Ask::Propose(path(7))),
        ("propose", Ask::Propose(path(1_234))),
        ("find hub", Ask::Find("hub".to_owned())),
        ("find c7", Ask::Find("c7".to_owned())),
    ] {
        let t = Instant::now();
        let a = answer(&pg, &ask, 10, &company).await.unwrap();
        let pg_ms = t.elapsed().as_millis();
        let t = Instant::now();
        let b = answer(&sur, &ask, 10, &company).await.unwrap();
        let sur_ms = t.elapsed().as_millis();
        println!(
            "C-ENTITY-RS scale {label} {ask:?}: pg {pg_ms} ms, surreal {sur_ms} ms, same={}",
            a == b
        );
        assert_eq!(a, b, "{label}: pg vs Surreal");
        assert!(
            pg_ms < BUDGET_MS && sur_ms < BUDGET_MS,
            "{label} {ask:?} over {BUDGET_MS} ms: pg {pg_ms}, surreal {sur_ms}"
        );
    }
}
