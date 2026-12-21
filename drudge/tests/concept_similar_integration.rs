//! C-CONCEPT-SIMILAR1: `similar` edges between concepts, on a scratch pg and a scratch Surreal.
//! The set is recomputed whole and replaces the old one, a rerun changes nothing, `gc_orphans`
//! lets no `similar` edge keep a concept alive (and takes the ones at a node it deletes), and the
//! graph's edge total does not count them.
//!
//! Needs a throwaway pgvector and a throwaway SurrealDB (never the live ones). Run:
//!   BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!   BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \
//!   cargo test --test concept_similar_integration -- --ignored --nocapture --test-threads=1
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

use std::time::{SystemTime, UNIX_EPOCH};

use drudge::config::SurrealConfig;
use drudge::frontmatter::FrontMatter;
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

/// `(note, concept labels it is about)`.
const NOTES: [&[&str]; 4] = [
    &["token-leak", "token-leak-audit", "token"],
    &["token-leak", "stale-pr-triage", "token"],
    &["pr-triage", "token", "rare-thing"],
    &["pr-triage", "rare-thing-x"],
];

fn slug(label: &str) -> String {
    label
        .to_lowercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

async fn seed(db: &tokio_postgres::Client, pg: &Store) {
    db.batch_execute(
        "DELETE FROM claim; DELETE FROM edge; DELETE FROM node; DELETE FROM document;",
    )
    .await
    .unwrap();
    for (i, labels) in NOTES.iter().enumerate() {
        let path = format!("/cs/note-{i}.md");
        let front = FrontMatter {
            origin: "personal".to_owned(),
            project: "cs".to_owned(),
            kind: "note".to_owned(),
            source_path: path.clone(),
            title: Some(format!("cs {i}")),
            ..Default::default()
        };
        pg.upsert_document(&front, &format!("sha-{i}"), SystemTime::now())
            .await
            .unwrap();
        for label in *labels {
            db.execute(
                "INSERT INTO node (id, kind, label) VALUES ($1, 'concept', $2) ON CONFLICT DO NOTHING",
                &[&format!("concept:{}", slug(label)), label],
            )
            .await
            .unwrap();
            db.execute(
                "INSERT INTO edge (src, dst, kind) VALUES ($1, $2, 'about') ON CONFLICT DO NOTHING",
                &[&format!("doc:{path}"), &format!("concept:{}", slug(label))],
            )
            .await
            .unwrap();
        }
    }
    // a concept no note is about: it may link as a child, and the gc must still take it
    db.execute(
        "INSERT INTO node (id, kind, label) VALUES ('concept:tokenleakorphan', 'concept', 'token-leak-orphan')",
        &[],
    )
    .await
    .unwrap();
}

fn client_at(namespace: &str) -> SurrealClient {
    let config: SurrealConfig = serde_json::from_value(
        json!({"url": env("BORING_TEST_SURREAL_URL"), "namespace": namespace, "database": namespace}),
    )
    .unwrap();
    SurrealClient::new(config.settings(&|n| std::env::var(n).ok()).unwrap()).unwrap()
}

async fn pg_similar(db: &tokio_postgres::Client) -> Vec<String> {
    db.query(
        "SELECT src || '>' || dst FROM edge WHERE kind = 'similar' ORDER BY 1",
        &[],
    )
    .await
    .unwrap()
    .iter()
    .map(|r| r.get(0))
    .collect()
}

/// Physical identity of each `similar` row: a rewritten row gets a new ctid and xmin.
async fn pg_similar_rows(db: &tokio_postgres::Client) -> Vec<String> {
    db.query(
        "SELECT src || '>' || dst || '@' || ctid::text || '/' || xmin::text
         FROM edge WHERE kind = 'similar' ORDER BY 1",
        &[],
    )
    .await
    .unwrap()
    .iter()
    .map(|r| r.get(0))
    .collect()
}

async fn surreal_similar(client: &SurrealClient) -> Vec<String> {
    let answers = client
        .run("SELECT VALUE string::concat(src, '>', dst) FROM edge WHERE kind = 'similar' ORDER BY cid;")
        .await
        .unwrap();
    let mut got: Vec<String> = answers
        .last()
        .and_then(|v| v.as_array())
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    got.sort();
    got
}

fn expected(with_orphan: bool) -> Vec<String> {
    let mut want = vec![
        "concept:staleprtriage>concept:prtriage".to_owned(),
        "concept:tokenleakaudit>concept:tokenleak".to_owned(),
    ];
    if with_orphan {
        want.push("concept:tokenleakorphan>concept:tokenleak".to_owned());
    }
    want.sort();
    want
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn similar_edges_replace_whole_and_never_keep_a_concept_alive() {
    let dsn = env("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.unwrap();
    tokio::spawn(conn);
    seed(&db, &pg).await;
    let edges_before = pg.graph_stats().await.unwrap().edges;

    // pg: first run writes, a rerun is the same set
    let n = pg.rebuild_concept_similar().await.unwrap();
    let got = pg_similar(&db).await;
    println!("C-CONCEPT-SIMILAR1 pg: links={n} {got:?}");
    assert_eq!(got, expected(true));
    assert_eq!(n, 3);
    let rows_before = pg_similar_rows(&db).await;
    assert_eq!(pg.rebuild_concept_similar().await.unwrap(), 3);
    assert_eq!(
        pg_similar(&db).await,
        expected(true),
        "pg rerun is idempotent"
    );
    assert_eq!(
        pg_similar_rows(&db).await,
        rows_before,
        "pg rerun rewrites no row (same ctid and xmin)"
    );
    // a stale row goes, the rows that stay are not touched
    db.execute(
        "INSERT INTO edge (src, dst, kind) VALUES ('concept:stale', 'concept:gone', 'similar')",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(pg.rebuild_concept_similar().await.unwrap(), 3);
    assert_eq!(
        pg_similar(&db).await,
        expected(true),
        "pg stale row removed"
    );
    assert_eq!(
        pg_similar_rows(&db).await,
        rows_before,
        "pg rows that stay are not rewritten"
    );
    // (the one-note parent `rare-thing` and the one-token parent `token` linked nothing: the
    // equality above is the whole set)
    let edges_after = pg.graph_stats().await.unwrap().edges;
    println!("C-CONCEPT-SIMILAR1 pg: graph_stats.edges before={edges_before} after={edges_after}");
    assert_eq!(
        edges_before, edges_after,
        "similar edges are not in the edge total"
    );

    // surreal: a copy of the pre-rebuild graph, the same rule, the same set
    db.execute("DELETE FROM edge WHERE kind = 'similar'", &[])
        .await
        .unwrap();
    let client = client_at(&format!("cs_{}", nanos()));
    let tables = client.fill_from(&pg).await.expect("fill");
    assert!(tables.iter().all(drudge::store::FillTable::same), "fill");
    let sur = Store::open(&dsn, DIM)
        .await
        .unwrap()
        .with_vector_route(VectorRoute::Surreal(client.clone()));
    let n = sur.rebuild_concept_similar().await.unwrap();
    let got = surreal_similar(&client).await;
    println!("C-CONCEPT-SIMILAR1 surreal: links={n} {got:?}");
    assert_eq!(got, expected(true));
    assert_eq!(sur.rebuild_concept_similar().await.unwrap(), 3);
    assert_eq!(
        surreal_similar(&client).await,
        expected(true),
        "surreal rerun"
    );
    assert_eq!(
        sur.graph_stats().await.unwrap().edges,
        edges_before,
        "surreal edge total ignores similar"
    );
    assert!(
        pg_similar(&db).await.is_empty(),
        "the surreal route wrote nothing to pg"
    );

    // a stale link goes on the next run: drop the orphan from the concepts, rebuild
    client
        .run("DELETE node WHERE cid = 'concept:tokenleakorphan';")
        .await
        .unwrap();
    assert_eq!(sur.rebuild_concept_similar().await.unwrap(), 2);
    assert_eq!(
        surreal_similar(&client).await,
        expected(false),
        "stale link removed"
    );

    // gc: the orphan child (only a similar edge) goes with its edge; a parent whose notes are
    // gone goes although a similar edge still points at it, and that edge goes with it
    for (route, store) in [("pg", &pg), ("surreal", &sur)] {
        if route == "pg" {
            pg.rebuild_concept_similar().await.unwrap();
            assert_eq!(pg_similar(&db).await, expected(true));
        } else {
            client
                .run(
                    "UPSERT type::record('node', 'concept:tokenleakorphan') SET cid = 'concept:tokenleakorphan', kind = 'concept', label = 'token-leak-orphan';",
                )
                .await
                .unwrap();
            sur.rebuild_concept_similar().await.unwrap();
            assert_eq!(surreal_similar(&client).await, expected(true));
        }
        let gc = store.gc_orphans().await.unwrap();
        println!("C-CONCEPT-SIMILAR1 {route}: gc concept={}", gc.concept);
        assert_eq!(gc.concept, 1, "{route}: only the orphan child goes");
        let left = if route == "pg" {
            pg_similar(&db).await
        } else {
            surreal_similar(&client).await
        };
        assert_eq!(
            left,
            expected(false),
            "{route}: its similar edge went with it"
        );
    }

    // parent loses every note: no about edge left, only the similar edge points at it
    db.execute(
        "DELETE FROM edge WHERE kind = 'about' AND dst = 'concept:prtriage'",
        &[],
    )
    .await
    .unwrap();
    client
        .run("DELETE edge WHERE kind = 'about' AND dst = 'concept:prtriage';")
        .await
        .unwrap();
    let want = ["concept:tokenleakaudit>concept:tokenleak"];
    for (route, store) in [("pg", &pg), ("surreal", &sur)] {
        let gc = store.gc_orphans().await.unwrap();
        println!(
            "C-CONCEPT-SIMILAR1 {route}: gc concept={} (parent held only by a similar edge)",
            gc.concept
        );
        assert_eq!(gc.concept, 1, "{route}");
        let left = if route == "pg" {
            pg_similar(&db).await
        } else {
            surreal_similar(&client).await
        };
        assert_eq!(
            left, want,
            "{route}: the edge at the deleted parent went too"
        );
    }
}
