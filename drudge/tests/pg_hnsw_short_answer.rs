#![allow(clippy::expect_used, clippy::unwrap_used, clippy::print_stdout)]

use std::time::SystemTime;

use drudge::frontmatter::FrontMatter;
use drudge::store::{Doc, Store};
use drudge::vector::VectorIndex;
use tokio_postgres::{Client, NoTls};

const DIM: usize = 1024;

async fn put(pg: &Store, group: &str, count: usize, cos: f32) {
    for i in 0..count {
        let path = format!("/{group}/{i}.md");
        let front = FrontMatter {
            source_path: path.clone(),
            ..Default::default()
        };
        let mut embedding = vec![0.0; DIM];
        embedding[0] = cos;
        embedding[1 + i % 1000] = (1.0 - cos * cos).sqrt();
        embedding[1001 + i / 1000] = 0.001;
        pg.upsert_document(&front, "sha", SystemTime::now())
            .await
            .unwrap();
        pg.upsert_chunk(&Doc {
            id: format!("{path}#0"),
            content: group.to_string(),
            embedding,
            front,
            chunk_idx: 0,
        })
        .await
        .unwrap();
    }
}

async fn report(dsn: &str, db: &Client, what: &str) {
    let pg = Store::open(dsn, DIM).await.expect("open store");
    let mut q = vec![0.0_f32; DIM];
    q[0] = 1.0;
    let at_40 = pg.vector_search(&q, 40).await.unwrap().len();
    let at_50 = pg.vector_search(&q, 50).await.unwrap().len();
    let at_100 = pg.vector_search(&q, 100).await.unwrap().len();
    let zero = format!("[1{}]", ",0".repeat(DIM - 1));
    let (fresh, conn) = tokio_postgres::connect(dsn, NoTls).await.expect("connect");
    tokio::spawn(conn);
    let plan: Vec<String> = fresh
        .query(
            &format!("EXPLAIN SELECT id FROM chunk ORDER BY embedding <=> '{zero}' LIMIT 50;"),
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| {
            let line: String = row.get(0);
            line.trim().chars().take(30).collect()
        })
        .filter(|line: &String| line.contains("Scan"))
        .collect();
    let live: i64 = db
        .query_one("SELECT count(*) FROM chunk;", &[])
        .await
        .unwrap()
        .get(0);
    println!("DIAG {what}: live={live} k40={at_40} k50={at_50} k100={at_100} plan={plan:?}");
}

#[tokio::test]
#[ignore = "needs throwaway pg"]
async fn leave_dead_rows() {
    let dsn = std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
    tokio::spawn(conn);
    put(&pg, "dead", 2000, 0.95).await;
    for i in 0..2000_usize {
        let mut embedding = vec![0.0; DIM];
        embedding[0] = 0.95;
        embedding[1 + i % 1000] = (1.0_f32 - 0.95 * 0.95).sqrt();
        embedding[1001 + i / 1000] = 0.001;
        pg.upsert_claim(
            &format!("dead-{i}"),
            "observed",
            "a long enough value for a dead claim",
            &format!("/dead/{i}.md"),
            SystemTime::now(),
            &embedding,
            "risk",
            "certain",
        )
        .await
        .unwrap();
    }
    db.batch_execute("DELETE FROM claim; DELETE FROM document WHERE source_path LIKE '/dead/%';")
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "needs throwaway pg"]
async fn pg_hnsw_answers_fewer_rows_than_the_table_holds() {
    let dsn = std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
    tokio::spawn(conn);
    db.batch_execute("ALTER TABLE chunk SET (autovacuum_enabled = false);")
        .await
        .unwrap();
    for forced in [false, true] {
        let setting = if forced {
            "ALTER DATABASE boring SET enable_seqscan = off;"
        } else {
            "ALTER DATABASE boring RESET enable_seqscan;"
        };
        db.batch_execute(setting).await.unwrap();
        for dead in [30_usize, 100, 2000] {
            db.batch_execute("TRUNCATE claim, document CASCADE;")
                .await
                .unwrap();
            put(&pg, "live", 4, 0.8).await;
            put(&pg, "dead", dead, 0.99).await;
            db.batch_execute("DELETE FROM document WHERE source_path LIKE '/dead/%';")
                .await
                .unwrap();
            report(&dsn, &db, &format!("forced={forced} deleted={dead}")).await;
            db.batch_execute("VACUUM chunk;").await.unwrap();
            report(
                &dsn,
                &db,
                &format!("forced={forced} deleted={dead} vacuumed"),
            )
            .await;
        }
    }
    db.batch_execute("ALTER DATABASE boring RESET enable_seqscan;")
        .await
        .unwrap();
    db.batch_execute("TRUNCATE claim, document CASCADE;")
        .await
        .unwrap();
    put(&pg, "many", 3000, 0.9).await;
    db.batch_execute("VACUUM ANALYZE chunk;").await.unwrap();
    report(&dsn, &db, "3000 live, none deleted, analyzed").await;
    db.batch_execute("ALTER DATABASE boring SET enable_seqscan = off;")
        .await
        .unwrap();
    report(&dsn, &db, "3000 live, none deleted, forced index").await;
    db.batch_execute("ALTER DATABASE boring RESET enable_seqscan;")
        .await
        .unwrap();
    db.batch_execute(
        "ALTER TABLE chunk RESET (autovacuum_enabled); TRUNCATE claim, document CASCADE;",
    )
    .await
    .unwrap();
}
