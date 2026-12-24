//! C-SUR-SAFE2: a note whose ingest fails after its chunks are written is ingested again by the next
//! sync, on both backends.
//!
//! Needs a throwaway pgvector and a throwaway SurrealDB. Run:
//!   BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!   BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \
//!   cargo test --test surreal_ingest_retry -- --ignored --test-threads=1
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use drudge::config::{BoringConfig, SurrealConfig};
use drudge::ingest::{DefaultChunker, Embed, FrontmatterGraphExtractor, Stats, run_with};
use drudge::store::{Store, SurrealClient, VectorRoute};
use serde_json::json;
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

struct ClaimEmbedFails {
    starting_with: Option<String>,
}

impl Embed for ClaimEmbedFails {
    fn embed(
        &self,
        text: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<Vec<f32>>> + Send {
        let fails = self
            .starting_with
            .as_deref()
            .is_some_and(|p| text.starts_with(p));
        std::future::ready(if fails {
            Err(anyhow::anyhow!("claim embedding refused"))
        } else {
            Ok(vec![0.25_f32; DIM])
        })
    }
}

fn note(token: &str) -> String {
    format!(
        "---\norigin: personal\nproject: \"\"\nkind: note\ntools:\n  - {token}\nconcepts:\n  - {token}\nclaims:\n  - subject: {token}\n    predicate: axis\n    value: v1\n    kind: fact\n    confidence: certain\n---\n\nthe body of the note\n"
    )
}

enum Held {
    Pg(tokio_postgres::Client),
    Surreal(SurrealClient),
}

impl Held {
    /// (claim rows, claim vectors, edges out of the note)
    async fn of(&self, path: &str) -> [usize; 3] {
        match self {
            Self::Pg(db) => {
                let row = db
                    .query_one(
                        "SELECT (SELECT count(*) FROM claim WHERE source_path = $1),
                                (SELECT count(*) FROM claim
                                  WHERE source_path = $1 AND embedding IS NOT NULL),
                                (SELECT count(*) FROM edge WHERE src = 'doc:' || $1)",
                        &[&path],
                    )
                    .await
                    .expect("count");
                [0, 1, 2].map(|i| usize::try_from(row.get::<_, i64>(i)).unwrap())
            }
            Self::Surreal(client) => {
                let out = client
                    .run(&format!(
                        "SELECT VALUE cid FROM claim_row WHERE source_path = '{path}';
                         SELECT VALUE cid FROM claim WHERE source_path = '{path}';
                         SELECT VALUE cid FROM edge WHERE src = 'doc:{path}';"
                    ))
                    .await
                    .expect("count");
                [0, 1, 2].map(|i| out[i].as_array().unwrap().len())
            }
        }
    }
}

async fn sync(store: &Store, dirs: &[String], starting_with: Option<&str>) -> Stats {
    run_with::<DefaultChunker, FrontmatterGraphExtractor, _>(
        store,
        &ClaimEmbedFails {
            starting_with: starting_with.map(str::to_owned),
        },
        &BoringConfig::default(),
        dirs,
    )
    .await
    .expect("sync survives a failing file")
}

async fn scenario(store: &Store, held: &Held) {
    let dir = tempfile::tempdir().expect("vault dir");
    let bad_token = format!("safe2bad{}", nanos());
    let ok_token = format!("safe2ok{}", nanos());
    let bad = dir.path().join(format!("{bad_token}.md"));
    let ok = dir.path().join(format!("{ok_token}.md"));
    fs::write(&bad, note(&bad_token)).expect("write bad");
    fs::write(&ok, note(&ok_token)).expect("write ok");
    let dirs = [dir.path().to_string_lossy().into_owned()];
    let bad = bad.to_string_lossy().into_owned();
    let ok = ok.to_string_lossy().into_owned();

    let first = sync(store, &dirs, Some(&bad_token)).await;
    let clean = held.of(&ok).await;
    let second = sync(store, &dirs, None).await;
    let retried = held.of(&bad).await;
    let third = sync(store, &dirs, None).await;
    for path in [&bad, &ok] {
        store.delete_document(path).await.expect("cleanup");
    }

    assert_eq!(first.failed, 1, "only the bad note failed");
    assert!(
        clean.iter().all(|n| *n > 0),
        "control: a clean ingest wrote every kind of row: {clean:?}"
    );
    assert_eq!(
        retried, clean,
        "claim rows, claim vectors, edges: failed-then-resynced vs clean"
    );
    assert_eq!(second.unchanged, 1, "the clean note was left alone");
    assert_eq!(third.unchanged, 2, "a finished ingest is not redone");
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn pg_ingests_a_note_again_after_its_claim_step_failed() {
    let dsn = env("BORING_TEST_DATABASE_URL");
    let store = Store::open(&dsn, DIM).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.unwrap();
    tokio::spawn(conn);
    scenario(&store, &Held::Pg(db)).await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn surreal_ingests_a_note_again_after_its_claim_step_failed() {
    let dsn = env("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let ns = format!("safe2_{}", nanos());
    let config: SurrealConfig = serde_json::from_value(json!({
        "url": env("BORING_TEST_SURREAL_URL"), "namespace": ns, "database": ns,
    }))
    .unwrap();
    let client = SurrealClient::new(config.settings(&|n| std::env::var(n).ok()).unwrap()).unwrap();
    client.fill_from(&pg).await.expect("lay the tables down");
    let routed = Store::open(&dsn, DIM)
        .await
        .unwrap()
        .with_vector_route(VectorRoute::Surreal(client.clone()));
    scenario(&routed, &Held::Surreal(client)).await;
}

async fn changed_chunks(client: &SurrealClient) -> u64 {
    let out = client
        .run("SELECT VALUE dirty FROM vector_meta:chunk;")
        .await
        .expect("dirty");
    out[0][0].as_u64().expect("a count")
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn surreal_a_note_that_keeps_failing_does_not_rewrite_its_chunks() {
    let dsn = env("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let ns = format!("safe2dirty_{}", nanos());
    let config: SurrealConfig = serde_json::from_value(json!({
        "url": env("BORING_TEST_SURREAL_URL"), "namespace": ns, "database": ns,
    }))
    .unwrap();
    let client = SurrealClient::new(config.settings(&|n| std::env::var(n).ok()).unwrap()).unwrap();
    client.fill_from(&pg).await.expect("lay the tables down");
    let routed = Store::open(&dsn, DIM)
        .await
        .unwrap()
        .with_vector_route(VectorRoute::Surreal(client.clone()));
    let dir = tempfile::tempdir().expect("vault dir");
    let token = format!("safe2stuck{}", nanos());
    let path = dir.path().join(format!("{token}.md"));
    fs::write(&path, note(&token)).expect("write");
    let dirs = [dir.path().to_string_lossy().into_owned()];

    assert_eq!(sync(&routed, &dirs, Some(&token)).await.failed, 1);
    let first = changed_chunks(&client).await;
    assert_eq!(sync(&routed, &dirs, Some(&token)).await.failed, 1);
    let again = changed_chunks(&client).await;
    fs::write(&path, note(&token).replace("the body", "another body")).expect("edit");
    assert_eq!(sync(&routed, &dirs, Some(&token)).await.failed, 1);
    let edited = changed_chunks(&client).await;
    routed
        .delete_document(&path.to_string_lossy())
        .await
        .expect("cleanup");

    assert_eq!(again, first, "the same chunk was written again");
    assert!(
        edited > again,
        "control: an edited body is written: {edited}"
    );
}
