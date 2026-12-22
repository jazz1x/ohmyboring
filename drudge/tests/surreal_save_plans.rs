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

/// A note of any number of slots is saved, re-stated over and sealed: the server stops an
/// expression nested past its limit and a condition naming every slot was one `OR` chain (118
/// slots failed, a note with 130 claims answered HTTP 500). 1 and 116 are what worked, 118 what
/// did not, 211 the largest note of the owner's corpus, 1,000 a break on purpose. Both notes of a
/// pair hold the same slots, so every row of the older one is sealed and the count says so, as it
/// does in Postgres (`seal_superseded_claims`, `seal_restated_slots` return the rows they close).
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_note_of_any_number_of_slots_is_saved_restated_and_sealed() {
    use drudge::store::{ClaimWrite, NoteChunk, NoteWrite, TxPlace};
    let c = client("save_many").await;
    let e = embedding(0.5);
    let chunks = [NoteChunk {
        id: "x",
        content: "c",
        embedding: &e,
    }];
    for n in [1_usize, 116, 118, 211, 1000] {
        for (kind, restated) in [("seal_note", false), ("seal_restated", true)] {
            let (old, new) = (
                format!("/many/{kind}-{n}-old.md"),
                format!("/many/{kind}-{n}-new.md"),
            );
            for (path, vf) in [(&old, 1000), (&new, 2000)] {
                let id = format!("{path}#0");
                let own = [NoteChunk {
                    id: &id,
                    ..chunks[0]
                }];
                c.write_note(&NoteWrite {
                    path,
                    origin: "personal",
                    project: "many",
                    kind: "note",
                    title: None,
                    tags: &[],
                    sha: "s",
                    author: "agent",
                    updated_us: 1,
                    chunks: &own,
                    dim: DIM,
                })
                .await
                .unwrap();
                for i in 0..n {
                    let subject = format!("many/{kind}-{n}/s{i}");
                    let saved = c
                        .claim_slot_upsert(&ClaimWrite {
                            subject: &subject,
                            predicate: "state",
                            value: "a long enough value to count as a statement",
                            source_path: path,
                            valid_from_us: vf,
                            embedding: &e,
                            // A decision stays open beside a newer one, so the seals have rows to close.
                            kind: "decision",
                            confidence: "certain",
                            anchor: None,
                            anchor_hash: None,
                            anchor_symbol: None,
                        })
                        .await;
                    if let Err(err) = &saved {
                        println!("{kind} {n}: save of slot {i}: {err:#}");
                    }
                    saved.unwrap();
                }
            }
            let key = format!("doc:{new}\u{1f}doc:{old}\u{1f}supersedes");
            c.write_retrying(
                TxPlace::Doc,
                &format!(
                    "UPSERT type::record('edge', {k}) CONTENT {{cid: {k}, src: {s}, dst: {d}, kind: 'supersedes'}};",
                    k = json!(key),
                    s = json!(format!("doc:{new}")),
                    d = json!(format!("doc:{old}"))
                ),
            )
            .await
            .unwrap();
            let sealed = if restated {
                c.seal_restated(&new, &old).await
            } else {
                c.seal_note(&new, &old).await
            };
            if let Err(err) = &sealed {
                println!("{kind} {n}: {err:#}");
            }
            let sealed = sealed.unwrap();
            assert_eq!(sealed, n, "{kind} {n}: rows sealed");
            let open = c
                .run(&format!(
                    "SELECT VALUE count() FROM claim_row WHERE source_path = '{old}' AND superseded_us = NONE GROUP ALL; \
                     SELECT VALUE count() FROM claim_row WHERE source_path = '{new}' AND superseded_us = NONE GROUP ALL;"
                ))
                .await
                .unwrap();
            assert_eq!(
                open[0],
                json!([0]),
                "{kind} {n}: the older note has open rows"
            );
            assert_eq!(open[1], json!([n]), "{kind} {n}: the newer note's rows");
            println!("{kind} {n}: {sealed} rows sealed");
        }
    }
}

async fn put_note(c: &SurrealClient, path: &str, e: &[f32]) {
    use drudge::store::{NoteChunk, NoteWrite};
    let id = format!("{path}#0");
    let chunk = [NoteChunk {
        id: &id,
        content: "c",
        embedding: e,
    }];
    c.write_note(&NoteWrite {
        path,
        origin: "personal",
        project: "revive",
        kind: "note",
        title: None,
        tags: &[],
        sha: "s",
        author: "agent",
        updated_us: 1,
        chunks: &chunk,
        dim: DIM,
    })
    .await
    .unwrap();
}

async fn put_claim(c: &SurrealClient, path: &str, i: usize, vf: i64, e: &[f32]) {
    use drudge::store::ClaimWrite;
    c.claim_slot_upsert(&ClaimWrite {
        subject: &format!("revive/s{i}"),
        predicate: "state",
        value: "a long enough value to count as a statement",
        source_path: path,
        valid_from_us: vf,
        embedding: e,
        kind: "fact",
        confidence: "certain",
        anchor: None,
        anchor_hash: None,
        anchor_symbol: None,
    })
    .await
    .unwrap();
}

/// Sealing a note hands each of its slots back to the row it had closed, and in a note of many
/// slots those rows are in many other notes: each slot's own condition reads its own past row, and
/// a read that kept only the first condition's rows brought back 24 of 60 and no test noticed
/// (every slot's past note was the same one). Here every slot has a past note of its own.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn sealing_a_note_brings_back_the_past_row_of_every_slot_each_from_its_own_note() {
    use drudge::store::TxPlace;
    const SLOTS: usize = 60;
    let c = client("save_revive").await;
    let e = embedding(0.25);
    let (old, new) = ("/revive/old.md", "/revive/new.md");
    put_note(&c, old, &e).await;
    put_note(&c, new, &e).await;
    for i in 0..SLOTS {
        let past = format!("/revive/p{i}.md");
        put_note(&c, &past, &e).await;
        put_claim(&c, &past, i, 500, &e).await;
        put_claim(&c, old, i, 1000, &e).await;
    }
    let closed = "SELECT VALUE count() FROM claim_row WHERE string::starts_with(source_path, '/revive/p') AND superseded_us != NONE GROUP ALL;";
    assert_eq!(
        c.run(closed).await.unwrap()[0],
        json!([SLOTS]),
        "the old note's rows closed every past row"
    );
    let key = format!("doc:{new}\u{1f}doc:{old}\u{1f}supersedes");
    c.write_retrying(
        TxPlace::Doc,
        &format!(
            "UPSERT type::record('edge', {k}) CONTENT {{cid: {k}, src: {s}, dst: {d}, kind: 'supersedes'}};",
            k = json!(key),
            s = json!(format!("doc:{new}")),
            d = json!(format!("doc:{old}"))
        ),
    )
    .await
    .unwrap();
    assert_eq!(c.seal_note(new, old).await.unwrap(), SLOTS);
    let back = c
        .run(
            "SELECT VALUE count() FROM claim_row WHERE string::starts_with(source_path, '/revive/p') AND superseded_us = NONE GROUP ALL; \
             SELECT VALUE count() FROM claim WHERE string::starts_with(source_path, '/revive/p') GROUP ALL;",
        )
        .await
        .unwrap();
    assert_eq!(back[0], json!([SLOTS]), "past rows open again in claim_row");
    assert_eq!(back[1], json!([SLOTS]), "and in the vector claim table");
}

/// A seal's request names the spellings of the slots the note holds, not every pair of the table:
/// with 60,000 other pairs (6 MB as text) beside a three-slot note it went out over the server's
/// body limit (HTTP 413; 4.4 MB at production size) and nothing was sealed.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_seal_does_not_carry_the_pairs_of_slots_the_note_does_not_hold() {
    use drudge::store::{ClaimWrite, NoteChunk, NoteWrite, TxPlace};
    let c = client("save_wide").await;
    let e = embedding(0.75);
    for start in (0..60_000).step_by(2_000) {
        let rows: Vec<_> = (start..start + 2_000)
            .map(|k| {
                json!({"cid": format!("other{k}"), "subject": format!("unrelated subject {k} {}", "x".repeat(70)),
                       "predicate": "state", "value": "v", "source_path": "/other.md", "valid_from_us": 1,
                       "kind": "fact", "confidence": "certain", "era": "unanchored", "via": "surreal"})
            })
            .collect();
        c.run(&format!("INSERT INTO claim_row {};", json!(rows)))
            .await
            .unwrap();
    }
    let (old, new) = ("/wide/old.md", "/wide/new.md");
    for path in [old, new] {
        let id = format!("{path}#0");
        let chunk = [NoteChunk {
            id: &id,
            content: "c",
            embedding: &e,
        }];
        c.write_note(&NoteWrite {
            path,
            origin: "personal",
            project: "wide",
            kind: "note",
            title: None,
            tags: &[],
            sha: "s",
            author: "agent",
            updated_us: 1,
            chunks: &chunk,
            dim: DIM,
        })
        .await
        .unwrap();
    }
    for i in 0..3 {
        c.claim_slot_upsert(&ClaimWrite {
            subject: &format!("wide/s{i}"),
            predicate: "state",
            value: "a long enough value to count as a statement",
            source_path: old,
            valid_from_us: 1000,
            embedding: &e,
            kind: "fact",
            confidence: "certain",
            anchor: None,
            anchor_hash: None,
            anchor_symbol: None,
        })
        .await
        .unwrap();
    }
    let key = format!("doc:{new}\u{1f}doc:{old}\u{1f}supersedes");
    c.write_retrying(
        TxPlace::Doc,
        &format!(
            "UPSERT type::record('edge', {k}) CONTENT {{cid: {k}, src: {s}, dst: {d}, kind: 'supersedes'}};",
            k = json!(key),
            s = json!(format!("doc:{new}")),
            d = json!(format!("doc:{old}"))
        ),
    )
    .await
    .unwrap();
    assert_eq!(c.seal_note(new, old).await.unwrap(), 3);
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_refill_gives_an_older_store_the_source_path_indexes() {
    let c = client("path_plans").await;
    c.run(
        "REMOVE INDEX IF EXISTS claim_source_path ON claim;
         REMOVE INDEX IF EXISTS document_source_path ON document;",
    )
    .await
    .expect("as an older store");
    let store = Store::open(&env("BORING_TEST_DATABASE_URL"), DIM)
        .await
        .expect("open store");
    c.fill_from(&store).await.expect("refill");
    for (table, index) in [
        ("claim", "claim_source_path"),
        ("document", "document_source_path"),
    ] {
        let plan = c
            .run(&format!(
                "SELECT VALUE source_path FROM {table} WHERE source_path = '/k/a.md' EXPLAIN;"
            ))
            .await
            .expect(table)[0]
            .to_string();
        assert!(
            plan.contains(index) && !plan.contains("TableScan"),
            "{table}: {plan}"
        );
    }
}
