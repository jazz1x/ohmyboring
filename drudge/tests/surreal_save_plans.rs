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

fn embedding(seed: f32) -> Vec<f32> {
    (0..DIM)
        .map(|i| if i % 7 == 0 { seed } else { 0.01 })
        .collect()
}

/// The writes of a save now delete and update rows by `type::record(table, cid)`, not by a
/// condition, so a row is reached only if its record key is its `cid`. Every table those writes
/// touch, after the paths that make and change rows (write, edit, move, delete, supersede, seal),
/// holds no row whose key differs from its `cid`, and the rows the key-based deletes are meant to
/// remove are gone.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn every_row_a_save_writes_is_keyed_by_its_cid() {
    use drudge::store::{ClaimWrite, NoteChunk, NoteWrite};
    let c = client("save_keys").await;
    let (e1, e2) = (embedding(0.5), embedding(0.9));
    let note = |path, project, chunks| NoteWrite {
        path,
        origin: "personal",
        project,
        kind: "note",
        title: None,
        tags: &[],
        sha: "sha",
        author: "unknown",
        updated_us: 1,
        chunks,
        dim: DIM,
    };
    let chunk = |id, embedding| NoteChunk {
        id,
        content: "c",
        embedding,
    };
    let two = [chunk("/k/a.md#0", &e1), chunk("/k/a.md#1", &e2)];
    let one = [chunk("/k/a.md#0", &e1)];
    let other = [chunk("/k/b.md#0", &e2)];
    c.write_note(&note("/k/a.md", "alpha", &two)).await.unwrap();
    c.write_note(&note("/k/b.md", "alpha", &other))
        .await
        .unwrap();
    c.write_note(&note("/k/a.md", "alpha", &one)).await.unwrap();
    let gone = c
        .run("SELECT VALUE cid FROM chunk WHERE cid = '/k/a.md#1'; SELECT VALUE cid FROM chunk_p_alpha WHERE cid = '/k/a.md#1';")
        .await
        .unwrap();
    assert_eq!(gone[0], json!([]), "an edit left the stale chunk in chunk");
    assert_eq!(gone[1], json!([]), "an edit left it in chunk_p_alpha");
    c.write_note(&note("/k/a.md", "beta", &one)).await.unwrap();
    let moved = c
        .run("SELECT VALUE cid FROM chunk_p_alpha WHERE source_path = '/k/a.md'; SELECT VALUE cid FROM chunk_p_beta WHERE source_path = '/k/a.md';")
        .await
        .unwrap();
    assert_eq!(
        moved[0],
        json!([]),
        "a move left the chunk in the old table"
    );
    assert_eq!(moved[1], json!(["/k/a.md#0"]));
    let claim = |path, vf| ClaimWrite {
        subject: "keys/s",
        predicate: "state",
        value: "a long enough value to count as a statement",
        source_path: path,
        valid_from_us: vf,
        embedding: &e1,
        kind: "fact",
        confidence: "certain",
        anchor: None,
        anchor_hash: None,
        anchor_symbol: None,
    };
    for (path, vf) in [("/k/a.md", 10), ("/k/b.md", 20), ("/k/a.md", 30)] {
        c.claim_slot_upsert(&claim(path, vf)).await.unwrap();
    }
    c.seal_note("/k/b.md", "/k/a.md").await.unwrap();
    every_row_is_keyed_by_its_cid(&c, true).await;
    c.delete_note("/k/b.md").await.unwrap();
    every_row_is_keyed_by_its_cid(&c, false).await;
}

/// No row of the tables a save writes has a record key other than its `cid`; with `filled`, each
/// of them holds rows, so that the check cannot pass by looking at nothing.
async fn every_row_is_keyed_by_its_cid(c: &SurrealClient, filled: bool) {
    for table in [
        "chunk",
        "chunk_p_alpha",
        "chunk_p_beta",
        "claim",
        "claim_row",
    ] {
        let answer = c
            .run(&format!(
                "SELECT count() AS n FROM {table} GROUP ALL; \
                 SELECT count() AS n FROM {table} WHERE <string> record::id(id) != cid GROUP ALL;"
            ))
            .await
            .unwrap();
        let rows = answer[0][0]["n"].as_u64().unwrap_or(0);
        let off = answer[1][0]["n"].as_u64().unwrap_or(0);
        println!("{table}: {rows} rows, {off} not keyed by cid");
        assert!(!filled || rows > 0, "{table} holds nothing");
        assert_eq!(off, 0, "{table}: a row's key is not its cid");
    }
}
