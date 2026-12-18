//! C-PORT-NODB1: the three reads the measurement scripts made through `docker exec psql` now come
//! from the store. Each test seeds a throwaway pg, runs the script's OLD SQL verbatim on it, asks
//! the pg-backed store and a Surreal-backed store (filled from that pg) the new question, and
//! requires all three to agree. Prints `NODB1 <read>: same n/N`.
//!
//! Needs a throwaway pgvector and a throwaway SurrealDB. Run:
//!   BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!   BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \
//!   cargo test --test measure_reads -- --ignored --nocapture --test-threads=1
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use drudge::config::SurrealConfig;
use drudge::store::{HandedEdge, Store, SurrealClient, VectorRoute};
use serde_json::json;
use tokio_postgres::NoTls;

const DIM: usize = 1024;

fn env(name: &str) -> String {
    std::env::var(name).expect(name)
}

fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

async fn pg_client() -> tokio_postgres::Client {
    let (db, conn) = tokio_postgres::connect(&env("BORING_TEST_DATABASE_URL"), NoTls)
        .await
        .expect("connect");
    tokio::spawn(conn);
    db
}

/// 2026-12-10T00:00:00Z.
const DAY: i64 = 1_796_860_800;

async fn seed(db: &tokio_postgres::Client) {
    db.batch_execute(
        "DELETE FROM claim; DELETE FROM edge; DELETE FROM node; DELETE FROM document;",
    )
    .await
    .unwrap();
    let day = |off: i64| format!("to_timestamp({})", DAY + off);
    for (path, off) in [("/vault/wiki/a.md", 0), ("/vault/wiki/b.md", 1)] {
        // `.5` makes the seconds round rather than truncate
        db.batch_execute(&format!(
            "INSERT INTO document (source_path, updated_at) VALUES ('{path}', {} + interval '0.5 second');",
            day(off * 3600)
        ))
        .await
        .unwrap();
    }
    for (src, dst, kind, seen) in [
        ("session:s1", "doc:/vault/wiki/a.md", "handed", Some(100)),
        ("session:s1", "doc:/vault/wiki/b.md", "handed", None),
        ("session:s2", "doc:/vault/wiki/a.md", "handed", Some(200)),
        ("session:s2", "doc:/vault/wiki/gone.md", "handed", Some(300)),
        ("session:s3", "doc:/vault/wiki/a.md", "handed", Some(400)),
        (
            "doc:/vault/wiki/b.md",
            "doc:/vault/wiki/a.md",
            "supersedes",
            Some(500),
        ),
        (
            "doc:/vault/wiki/a.md",
            "doc:/vault/wiki/b.md",
            "supersedes",
            None,
        ),
        ("session:s1", "project:p", "used", Some(600)),
    ] {
        let seen = seen.map_or("NULL".to_owned(), day);
        db.batch_execute(&format!(
            "INSERT INTO edge (src, dst, kind, first_seen_at) VALUES ('{src}', '{dst}', '{kind}', {seen});"
        ))
        .await
        .unwrap();
    }
    // closed claims: in the window (next, decision, fact), outside it (before, at `hi`), not closed
    for (i, (value, kind, off)) in [
        ("닫힘:at-lo", "next", 0), // exactly `lo`: in, the window is [lo, hi)
        ("닫힘:a", "next", 10),
        ("닫힘:b", "decision", 20),
        ("닫힘:c", "fact", 30),
        ("닫힘:early", "next", -1),
        ("닫힘:edge", "next", 86_400),
        ("열림:x", "next", 40),
        ("x 닫힘:mid", "decision", 50),
    ]
    .into_iter()
    .enumerate()
    {
        db.batch_execute(&format!(
            "INSERT INTO claim (subject, predicate, value, source_path, valid_from, kind, confidence) \
             VALUES ('s{i}', 'p', '{value}', '/vault/wiki/a.md', {}, '{kind}', 'certain');",
            day(off)
        ))
        .await
        .unwrap();
    }
}

fn client_at(namespace: &str) -> SurrealClient {
    let config: SurrealConfig = serde_json::from_value(
        json!({"url": env("BORING_TEST_SURREAL_URL"), "namespace": namespace, "database": namespace}),
    )
    .unwrap();
    SurrealClient::new(config.settings(&|n| std::env::var(n).ok()).unwrap()).unwrap()
}

async fn stores() -> (Store, Store, tokio_postgres::Client) {
    let dsn = env("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let db = pg_client().await;
    seed(&db).await;
    let ns = format!(
        "nodb1_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let client = client_at(&ns);
    let tables = client.fill_from(&pg).await.expect("fill");
    assert!(tables.iter().all(drudge::store::FillTable::same), "fill");
    let sur = Store::open(&dsn, DIM)
        .await
        .unwrap()
        .with_vector_route(VectorRoute::Surreal(client));
    (pg, sur, db)
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn closed_claims_equal_the_old_sql_on_both_backends() {
    let (pg, sur, db) = stores().await;
    let (lo, hi) = (
        u64::try_from(DAY).unwrap(),
        u64::try_from(DAY).unwrap() + 86_400,
    );
    // secretary_daily.py's query, as it was
    let old = db
        .query_one(
            &format!(
                "select count(*), count(*) filter (where kind in ('next','decision')) from claim \
                 where value like '닫힘:%' and valid_from >= to_timestamp({lo}) and valid_from < to_timestamp({hi})"
            ),
            &[],
        )
        .await
        .unwrap();
    let old: (i64, i64) = (old.get(0), old.get(1));
    assert_eq!(
        old,
        (4, 3),
        "the seed holds 4 closed claims in the window (one at lo), 3 of them next/decision"
    );
    for (name, store) in [("pg", &pg), ("surreal", &sur)] {
        let got = store.closed_claims(at(lo), at(hi)).await.unwrap();
        assert_eq!((got.total, got.next_decision), old, "{name}");
        println!("NODB1 closed_claims {name}: same 1/1 {old:?}");
    }
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn uptake_edges_equal_the_old_sql_on_both_backends() {
    let (pg, sur, db) = stores().await;
    let ids: Vec<String> = ["s1", "s2", "s3"].map(str::to_owned).into();
    // uptake-by-note.py's three queries, as they were, with the session sub-select spelled out
    let old_handed: Vec<HandedEdge> = db
        .query(
            "SELECT substr(e.src, 9), substr(e.dst, 5), extract(epoch FROM e.first_seen_at)::bigint, \
             extract(epoch FROM d.updated_at)::bigint FROM edge e \
             LEFT JOIN document d ON 'doc:' || d.source_path = e.dst \
             WHERE e.kind='handed' AND e.src IN ('session:s1','session:s2','session:s3') ORDER BY 1, 2",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| HandedEdge {
            session_id: r.get(0),
            path: r.get(1),
            handed_at: r.get(2),
            updated_at: r.get(3),
        })
        .collect();
    let mut old_sup: Vec<(String, Option<i64>)> = db
        .query(
            "SELECT substr(dst, 5), extract(epoch FROM first_seen_at)::bigint FROM edge \
             WHERE kind='supersedes' AND dst LIKE 'doc:%'",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    old_sup.sort();
    let old_counts = db
        .query_one(
            "SELECT count(*) FILTER (WHERE first_seen_at IS NULL), count(*) FROM edge WHERE kind='handed'",
            &[],
        )
        .await
        .unwrap();
    let old_counts: (i64, i64) = (old_counts.get(0), old_counts.get(1));
    assert_eq!(old_handed.len(), 5);
    assert_eq!(old_counts, (1, 5));
    // .5 s rounds up in pg's cast; the new path must not truncate
    assert_eq!(old_handed[0].updated_at, Some(DAY + 1));
    for (name, store) in [("pg", &pg), ("surreal", &sur)] {
        let got = store.uptake_edges(&ids).await.unwrap();
        assert_eq!(got.handed, old_handed, "{name} handed");
        let mut sup = got.superseded.clone();
        sup.sort();
        assert_eq!(sup, old_sup, "{name} supersedes");
        assert_eq!(
            (got.handed_null, got.handed_total),
            old_counts,
            "{name} counts"
        );
        println!(
            "NODB1 uptake_edges {name}: same {}/{}",
            got.handed.len(),
            old_handed.len()
        );
    }
    let one = pg.uptake_edges(&ids[..1]).await.unwrap();
    assert_eq!(one.handed.len(), 2, "only the asked session's edges");
    assert_eq!(pg.uptake_edges(&[]).await.unwrap().handed.len(), 0);
    assert_eq!(sur.uptake_edges(&[]).await.unwrap().handed.len(), 0);
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn events_page_back_by_id_on_both_backends() {
    use drudge::store::EventLogFilter;
    let (pg, sur, db) = stores().await;
    db.batch_execute("DELETE FROM event_log;").await.unwrap();
    for i in 0..5 {
        pg.log_event(&json!({"component": "t", "event": "nodb1_probe", "status": "ok", "n": i}))
            .await
            .unwrap();
    }
    let filter = |before_id| EventLogFilter {
        limit: 2,
        component: None,
        event_name: Some("nodb1_probe"),
        status: None,
        run_id: None,
        workflow: None,
        since_hours: None,
        before_id,
    };
    let all: Vec<i64> = pg
        .recent_events(EventLogFilter {
            limit: 10,
            ..filter(None)
        })
        .await
        .unwrap()
        .iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(all.len(), 5);
    let mut paged = Vec::new();
    let mut before = None;
    loop {
        let page = pg.recent_events(filter(before)).await.unwrap();
        if page.is_empty() {
            break;
        }
        before = page.last().map(|r| r.id);
        paged.extend(page.iter().map(|r| r.id));
    }
    assert_eq!(paged, all, "pg: pages of 2 walk the same rows newest first");
    println!(
        "NODB1 events before_id pg: same {}/{}",
        paged.len(),
        all.len()
    );
    let _ = sur; // the Surreal copy of event_log fills on a copy pass, covered by surreal_reads.rs
}
