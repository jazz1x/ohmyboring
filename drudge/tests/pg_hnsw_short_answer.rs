#![allow(clippy::expect_used, clippy::unwrap_used, clippy::print_stdout)]

use std::time::SystemTime;

use drudge::frontmatter::FrontMatter;
use drudge::store::{Doc, Store};
use drudge::vector::VectorIndex;
use tokio_postgres::NoTls;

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
        embedding[1 + i % 500] = (1.0 - cos * cos).sqrt();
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

async fn found(pg: &Store, k: usize) -> usize {
    let mut q = vec![0.0_f32; DIM];
    q[0] = 1.0;
    pg.vector_search(&q, k).await.unwrap().len()
}

#[tokio::test]
#[ignore = "needs throwaway pg"]
async fn pg_hnsw_answers_fewer_rows_than_the_table_holds() {
    let dsn = std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
    tokio::spawn(conn);
    db.batch_execute(
        "ALTER TABLE chunk SET (autovacuum_enabled = false); TRUNCATE claim, document CASCADE;",
    )
    .await
    .unwrap();
    put(&pg, "live", 4, 0.8).await;
    println!("DIAG 4 live, none deleted: {}", found(&pg, 50).await);
    put(&pg, "dead", 100, 0.99).await;
    db.batch_execute("DELETE FROM document WHERE source_path LIKE '/dead/%';")
        .await
        .unwrap();
    println!("DIAG 4 live, 100 nearer deleted: {}", found(&pg, 50).await);
    let zero = format!("[1{}]", ",0".repeat(DIM - 1));
    for row in db
        .query(
            &format!("EXPLAIN SELECT id FROM chunk ORDER BY embedding <=> '{zero}' LIMIT 50;"),
            &[],
        )
        .await
        .unwrap()
    {
        let line: String = row.get(0);
        println!("DIAG plan: {}", line.chars().take(120).collect::<String>());
    }
    db.batch_execute("VACUUM chunk;").await.unwrap();
    println!("DIAG 4 live, after vacuum: {}", found(&pg, 50).await);
    put(&pg, "more", 100, 0.9).await;
    println!("DIAG 104 live, k=50: {}", found(&pg, 50).await);
    println!("DIAG 104 live, k=100: {}", found(&pg, 100).await);
    db.batch_execute(
        "ALTER TABLE chunk RESET (autovacuum_enabled); TRUNCATE claim, document CASCADE;",
    )
    .await
    .unwrap();
}
