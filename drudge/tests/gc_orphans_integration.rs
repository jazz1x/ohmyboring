#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use drudge::store::Store;
use tokio_postgres::NoTls;

#[tokio::test]
async fn gc_deletes_exactly_the_nodes_nothing_holds() {
    let Ok(dsn) = std::env::var("BORING_TEST_DATABASE_URL") else {
        eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
        return;
    };
    let store = Store::open(&dsn, 1024).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls)
        .await
        .expect("connect to Postgres");
    tokio::spawn(conn);
    let k = format!(
        "gc-exact-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let unclaimed_kind = format!("{k}-kind");

    for (slot, kind, sealed) in [
        ("live", "decision", false),
        ("changed", "risk", false),
        ("plain", "fact", false),
        ("sealed", "decision", true),
    ] {
        db.execute(
            "INSERT INTO claim (subject, predicate, value, source_path, valid_from, kind, superseded_at)
             VALUES ($1, 'p', 'v', $2, now(), $3, CASE WHEN $4 THEN now() END);",
            &[&format!("{k}-{slot}"), &format!("/{k}.md"), &kind, &sealed],
        )
        .await
        .expect("insert claim");
    }

    let kept = [
        ("claim", format!("claim:{k}-live:p")),
        ("decision", format!("decision:{k}-live:p")),
        ("claim", format!("claim:{k}-changed:p")),
        ("risk", format!("risk:{k}-changed:p")),
        ("claim", format!("claim:{k}-plain:p")),
        ("claim", format!("claim:{k}-sealed:p")),
        ("decision", format!("decision:{k}-sealed:p")),
        ("fact", format!("fact:{k}-gone:p")),
        (unclaimed_kind.as_str(), format!("{unclaimed_kind}:{k}:p")),
        ("tool", format!("tool:{k}-src")),
        ("concept", format!("concept:{k}-dst")),
    ];
    let doomed = [
        ("claim", format!("claim:{k}-gone:p")),
        ("decision", format!("decision:{k}-gone:p")),
        ("decision", format!("decision:{k}-changed:p")),
        ("decision", format!("decision:{k}-plain:p")),
        ("tool", format!("tool:{k}-orphan")),
        ("concept", format!("concept:{k}-orphan")),
        ("concept", format!("concept:{k}-similar-only")),
        ("concept", format!("concept:{k}-similar-dst")),
    ];
    for (src, dst, kind) in [
        (
            format!("claim:{k}-gone:p"),
            format!("decision:{k}-gone:p"),
            "is_a",
        ),
        (
            format!("claim:{k}-live:p"),
            format!("decision:{k}-live:p"),
            "is_a",
        ),
        (format!("tool:{k}-src"), format!("doc:/{k}.md"), "uses"),
        (format!("doc:/{k}.md"), format!("concept:{k}-dst"), "about"),
        (
            format!("concept:{k}-similar-only"),
            format!("concept:{k}-dst"),
            "similar",
        ),
        (
            format!("concept:{k}-dst"),
            format!("concept:{k}-similar-dst"),
            "similar",
        ),
    ] {
        db.execute(
            "INSERT INTO edge (src, dst, kind) VALUES ($1, $2, $3);",
            &[&src, &dst, &kind],
        )
        .await
        .expect("insert edge");
    }
    for (kind, id) in kept.iter().chain(&doomed) {
        db.execute("INSERT INTO node (id, kind) VALUES ($1, $2);", &[id, kind])
            .await
            .expect("insert node");
    }

    store.gc_orphans().await.expect("gc orphans");

    let ours: Vec<String> = kept
        .iter()
        .chain(&doomed)
        .map(|(_, id)| id.clone())
        .collect();
    let left: HashSet<String> = db
        .query("SELECT id FROM node WHERE id = ANY($1);", &[&ours])
        .await
        .expect("read nodes")
        .iter()
        .map(|row| row.get(0))
        .collect();
    let expected: HashSet<String> = kept.iter().map(|(_, id)| id.clone()).collect();
    assert_eq!(left, expected);
    let edges: i64 = db
        .query_one(
            "SELECT count(*) FROM edge WHERE src = ANY($1) OR dst = ANY($1);",
            &[&ours],
        )
        .await
        .expect("count edges")
        .get(0);
    assert_eq!(edges, 3, "only the edges of kept nodes stay");

    db.execute(
        "DELETE FROM edge WHERE src = ANY($1) OR dst = ANY($1);",
        &[&ours],
    )
    .await
    .expect("cleanup edges");
    db.execute("DELETE FROM node WHERE id = ANY($1);", &[&ours])
        .await
        .expect("cleanup nodes");
    db.execute(
        "DELETE FROM claim WHERE source_path = $1;",
        &[&format!("/{k}.md")],
    )
    .await
    .expect("cleanup claims");
}
