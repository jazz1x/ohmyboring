//! C-PORT-NODB1: the `/events?before_id=` walk `scripts/engine_read.py` makes reads every row once,
//! on rows whose time and id disagree, on both backends and through the router. The engine orders
//! an uncursored read by `observed_at`; a cursor on `id` over that order skipped or doubled rows.
//! With a cursor the order is `id` alone, and the walk starts above every id.
//!
//! Needs a throwaway pg and Surreal (`BORING_TEST_DATABASE_URL` as an admin dsn,
//! `BORING_TEST_SURREAL_URL`, `BORING_SURREAL_PASSWORD`); skipped without the pg one, `#[ignore]`d.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::cast_precision_loss)]

use std::collections::HashSet;

use super::pg_failure_tests::{admin, fresh_store, unique};
use super::split_tests::{call, state_with};
use crate::serve::build_router;
use crate::store::{Store, SurrealClient, VectorRoute};

const ROWS: usize = 2500;
const PAGE: usize = 1000;
const TOP: i64 = 1 << 62;
const EVENT: &str = "nodb1_walk";

/// How the 2,500 rows' times disagree with their ids (index 0 = oldest id).
#[derive(Clone, Copy, Debug)]
enum Skew {
    /// The newest five ids carry the oldest times.
    NewestIdsOld,
    /// One low id carries the time that puts it at the end of the first page.
    LowIdAtPageEnd,
    /// Two rows on a page boundary swap times.
    BoundarySwap,
}

fn secs(skew: Skew, i: usize) -> f64 {
    const BASE: f64 = 1_790_000_000.0;
    let t = |i: usize| BASE + i as f64;
    match skew {
        Skew::NewestIdsOld if i >= ROWS - 5 => BASE - 864_000.0 + i as f64,
        Skew::LowIdAtPageEnd if i == 3 => t(ROWS - PAGE) + 0.5,
        Skew::BoundarySwap if i == ROWS - PAGE => t(ROWS - PAGE - 1),
        Skew::BoundarySwap if i == ROWS - PAGE - 1 => t(ROWS - PAGE),
        _ => t(i),
    }
}

async fn seed(dsn: &str, skew: Skew) {
    let db = admin(dsn).await;
    db.batch_execute(&format!(
        "INSERT INTO event_log (severity_text, severity_number, service_name, component, event_name,
                                status, body, attributes, resource)
         SELECT 'INFO', 9, 't', 't', '{EVENT}', 'ok', '{{}}', '{{}}', '{{}}' FROM generate_series(1, {ROWS});"
    ))
    .await
    .unwrap();
    let ids: Vec<i64> = db
        .query("SELECT id FROM event_log ORDER BY id", &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(ids.len(), ROWS);
    for (i, id) in ids.iter().enumerate() {
        db.execute(
            "UPDATE event_log SET observed_at = to_timestamp($2) WHERE id = $1",
            &[id, &secs(skew, i)],
        )
        .await
        .unwrap();
    }
}

fn surreal_at(namespace: &str) -> SurrealClient {
    let config: crate::config::SurrealConfig = serde_json::from_value(serde_json::json!({
        "url": std::env::var("BORING_TEST_SURREAL_URL").expect("BORING_TEST_SURREAL_URL"),
        "namespace": namespace, "database": namespace
    }))
    .unwrap();
    SurrealClient::new(config.settings(&|n| std::env::var(n).ok()).unwrap()).unwrap()
}

/// `engine_read.events_all`, through the router: cursor from above every id, each page's last id
/// is the next cursor, only `maybe_truncated: false` ends it. Returns every id read.
async fn walk(router: &axum::Router) -> Vec<i64> {
    let (mut ids, mut before) = (Vec::new(), TOP);
    loop {
        let uri = format!("/events?limit={PAGE}&event={EVENT}&before_id={before}");
        let (status, body) = call(router, "GET", &uri, &[], "").await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let page: Vec<i64> = v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_i64().unwrap())
            .collect();
        ids.extend(&page);
        if !v["maybe_truncated"].as_bool().unwrap() || page.is_empty() {
            return ids;
        }
        before = *page.last().unwrap();
    }
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the header"]
async fn the_walk_reads_every_row_once_on_both_backends_when_time_and_id_disagree() {
    let admin_dsn = std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL");
    let mut failures = Vec::new();
    for skew in [Skew::NewestIdsOld, Skew::LowIdAtPageEnd, Skew::BoundarySwap] {
        let name = unique("twalk");
        let (pg_store, dsn) = fresh_store(&admin_dsn, &name).await;
        seed(&dsn, skew).await;
        let client = surreal_at(&unique("nodb1walk"));
        client.copy_logs(&pg_store).await.expect("copy pass");
        let on_surreal = Store::open(&dsn, 1024)
            .await
            .unwrap()
            .with_vector_route(VectorRoute::Surreal(client));
        for (backend, store) in [("pg", pg_store), ("surreal", on_surreal)] {
            let router = build_router(state_with(Some(store), None));
            // the uncursored read keeps its order: newest time first
            let (_, body) = call(
                &router,
                "GET",
                &format!("/events?limit=3&event={EVENT}"),
                &[],
                "",
            )
            .await;
            let first: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let times: Vec<String> = first["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["observed_at"].as_str().unwrap().to_owned())
                .collect();
            assert!(
                times.windows(2).all(|w| w[0] >= w[1]),
                "{backend} {skew:?}: uncursored /events is no longer newest-time first: {times:?}"
            );
            let ids = walk(&router).await;
            let distinct = ids.iter().collect::<HashSet<_>>().len();
            println!(
                "NODB1 walk {skew:?} {backend}: rows {} distinct {distinct} of {ROWS}",
                ids.len()
            );
            if ids.len() != ROWS || distinct != ROWS {
                failures.push(format!(
                    "{skew:?} {backend}: read {} rows, {distinct} distinct, want {ROWS}",
                    ids.len()
                ));
            }
        }
        admin(&admin_dsn)
            .await
            .batch_execute(&format!("DROP DATABASE {name} WITH (FORCE)"))
            .await
            .ok();
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
