//! C-SUR-SAVE1: a claim write reads `claim_row` through its `(subject, predicate)` index, never by
//! a scan of the table. On 166,802 rows one scan is 9 seconds, and a write made four of them
//! plus two in `claim`: 44 seconds a claim. The server's own plan says which it is, so this asks
//! for the plan (no clock, no rows needed: v3.3.5 picks the access path from the statement and the
//! indexes, not from the size).
//!
//! Needs a throwaway pgvector (only so `fill_from` can lay down the Surreal tables) and a
//! throwaway SurrealDB. Run:
//!   BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!   BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \
//!   cargo test --test surreal_save_plans -- --ignored --nocapture --test-threads=1
#![allow(clippy::expect_used, clippy::unwrap_used)]

use drudge::config::SurrealConfig;
use drudge::store::{Store, SurrealClient};
use serde_json::json;

const DIM: usize = 1024;

fn env(name: &str) -> String {
    std::env::var(name).expect(name)
}

async fn client(namespace: &str) -> SurrealClient {
    let config: SurrealConfig = serde_json::from_value(
        json!({"url": env("BORING_TEST_SURREAL_URL"), "namespace": namespace, "database": "plans"}),
    )
    .unwrap();
    let client = SurrealClient::new(config.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap();
    let store = Store::open(&env("BORING_TEST_DATABASE_URL"), DIM)
        .await
        .expect("open store");
    client.fill_from(&store).await.expect("fill of an empty pg");
    client
}

fn pair(s: &str, p: &str) -> (String, String) {
    (s.to_owned(), p.to_owned())
}

/// The reads of one claim write, for one slot and for a note's many slots (the `OR` form), come
/// off an index. The control: the tuple form they replaced is a table scan, so a plan that says
/// "TableScan" is something this test can see.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn the_reads_of_a_claim_write_use_an_index_and_the_old_tuple_form_does_not() {
    let c = client("save_plans").await;
    for (what, slots) in [
        ("one slot", vec![pair("save/s1", "status")]),
        (
            "a note's slots",
            vec![
                pair("save/s1", "status"),
                pair("save/s2", "owner"),
                pair("Save S3", "status"),
            ],
        ),
    ] {
        let plans = c.explain_slot_reads(&slots).await.expect(what);
        assert!(plans.len() >= 8, "{what}: {} reads", plans.len());
        let mut on_the_slot_index = 0;
        for (statement, plan) in &plans {
            assert!(
                !plan.contains("TableScan"),
                "{what}: a table scan\n{statement}\n{plan}"
            );
            if plan.contains("claim_row_slot") {
                on_the_slot_index += 1;
            }
        }
        assert!(
            on_the_slot_index >= 4,
            "{what}: only {on_the_slot_index} reads on claim_row_slot"
        );
        println!(
            "{what}: {} reads, {on_the_slot_index} on claim_row_slot, 0 table scans",
            plans.len()
        );
    }

    let control = c
        .run("SELECT VALUE source_path FROM claim_row WHERE [subject, predicate] INSIDE [['a','b']] EXPLAIN;")
        .await
        .expect("control");
    assert!(
        control[0].to_string().contains("TableScan"),
        "the old form is a scan: {}",
        control[0]
    );
}
