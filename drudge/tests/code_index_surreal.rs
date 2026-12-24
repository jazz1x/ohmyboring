//! C0b2: on `backend=surreal` the code-index sync reads and writes Surreal, and pg is not touched.
//! The store is given a pg DSN that nothing listens on: a sync that reached for pg would fail.
//!
//! Needs a throwaway SurrealDB (and, for the engine catch_up test, a throwaway pgvector). Run:
//!   BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!   BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \
//!   cargo test --test code_index_surreal -- --ignored --nocapture --test-threads=1
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fmt::Write as _;
use std::fs;

use drudge::code_index::{CodeIndexStore, code_check, sync_repository};
use drudge::config::{CodeIndexSource, CodeLanguage, SurrealConfig};
use drudge::store::SurrealClient;
use serde_json::json;
use tempfile::tempdir;

const DEAD_PG: &str = "postgresql://nobody:nobody@127.0.0.1:1/none";

/// A namespace of its own per run: rows a past run left (a mutant's real sha) made the next run
/// see the big file as unchanged and pass or fail for the wrong reason.
fn store(name: &str) -> CodeIndexStore {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let namespace = format!("{name}_{nanos}");
    let config: SurrealConfig = serde_json::from_value(json!({
        "url": std::env::var("BORING_TEST_SURREAL_URL").expect("BORING_TEST_SURREAL_URL"),
        "namespace": namespace,
        "database": namespace,
    }))
    .unwrap();
    let client = SurrealClient::new(config.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap();
    CodeIndexStore::connect(DEAD_PG)
        .unwrap()
        .with_surreal(Some(client))
}

fn source(id: &str, root: &std::path::Path) -> CodeIndexSource {
    CodeIndexSource::new(
        id,
        format!("Test {id}"),
        root.to_path_buf(),
        CodeLanguage::Rust,
        true,
    )
    .unwrap()
}

/// After a sync that changed a file, code-check agrees; a file edited after the sync makes it
/// disagree. Before C0b2 gap 2 it compared pg, which a surreal sync no longer writes.
#[tokio::test]
#[ignore = "needs a throwaway surreal: see the run command in this file's header"]
async fn code_check_agrees_after_a_changing_sync_and_disagrees_on_an_unsynced_edit() {
    let namespace = format!(
        "c0b2_check_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let config: SurrealConfig = serde_json::from_value(json!({
        "url": std::env::var("BORING_TEST_SURREAL_URL").expect("BORING_TEST_SURREAL_URL"),
        "namespace": namespace,
        "database": namespace,
    }))
    .unwrap();
    let client = SurrealClient::new(config.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap();
    let mut store = CodeIndexStore::connect(DEAD_PG)
        .unwrap()
        .with_surreal(Some(client.clone()));
    let root = tempdir().unwrap();
    fs::write(root.path().join("a.rs"), "pub fn alpha() {}\n").unwrap();
    let src = source("c0b2-check", root.path());
    sync_repository(&mut store, &src).await.expect("first sync");
    fs::write(root.path().join("a.rs"), "pub fn gamma() {}\n").unwrap();
    sync_repository(&mut store, &src)
        .await
        .expect("changing sync");

    let after_sync = code_check(client.clone(), DEAD_PG, &[&src])
        .await
        .expect("code-check after sync");
    fs::write(root.path().join("a.rs"), "pub fn delta() {}\n").unwrap();
    let after_edit = code_check(client, DEAD_PG, &[&src])
        .await
        .expect("code-check after edit");

    assert!(after_sync.same, "{:?}", after_sync.lines);
    assert!(!after_edit.same, "{:?}", after_edit.lines);
}

#[tokio::test]
#[ignore = "needs a throwaway surreal: see the run command in this file's header"]
async fn sync_writes_skips_and_prunes_in_surreal_without_pg() {
    let mut store = store("c0b2_sync");
    let root = tempdir().unwrap();
    fs::write(root.path().join("a.rs"), "pub fn alpha() {}\n").unwrap();
    fs::write(root.path().join("b.rs"), "pub fn beta() {}\n").unwrap();
    let src = source("c0b2-sync", root.path());

    let first = sync_repository(&mut store, &src).await.expect("first sync");
    assert_eq!((first.scanned, first.changed, first.deleted), (2, 2, 0));
    let status = store.status(Some("c0b2-sync")).await.unwrap();
    assert_eq!((status[0].files, status[0].symbols), (2, 2));

    let again = sync_repository(&mut store, &src).await.expect("resync");
    assert_eq!(
        (again.changed, again.unchanged),
        (0, 2),
        "sha read from Surreal"
    );

    fs::write(root.path().join("a.rs"), "pub fn gamma() {}\n").unwrap();
    fs::remove_file(root.path().join("b.rs")).unwrap();
    let third = sync_repository(&mut store, &src).await.expect("third sync");
    assert_eq!((third.changed, third.deleted), (1, 1));
    let after = store.status(Some("c0b2-sync")).await.unwrap();
    assert_eq!(
        (after[0].files, after[0].symbols),
        (1, 1),
        "the rows of the vanished and the rewritten file are gone"
    );
    assert!(
        store
            .search("alpha", Some("c0b2-sync"))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .search("beta", Some("c0b2-sync"))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .search("gamma", Some("c0b2-sync"))
            .await
            .unwrap()
            .len(),
        1
    );
}

/// A file whose rows cannot fit one request lands in pieces, whole: its last symbol is there and
/// its sha is recorded, so the next sync skips it.
#[tokio::test]
#[ignore = "needs a throwaway surreal: see the run command in this file's header"]
async fn a_file_over_one_request_lands_whole_in_pieces() {
    let mut store = store("c0b2_pieces");
    let root = tempdir().unwrap();
    let mut big = String::new();
    for i in 0..12_000 {
        writeln!(big, "pub fn big_fn_{i}() {{}}").unwrap();
    }
    fs::write(root.path().join("big.rs"), &big).unwrap();
    let src = source("c0b2-pieces", root.path());

    let first = sync_repository(&mut store, &src).await.expect("first sync");
    assert_eq!(first.changed, 1);
    assert_eq!(
        store
            .search("big_fn_11999", Some("c0b2-pieces"))
            .await
            .unwrap()
            .len(),
        1,
        "the last symbol of the big file landed"
    );
    let again = sync_repository(&mut store, &src)
        .await
        .expect("second sync");
    assert_eq!(
        (again.changed, again.unchanged),
        (0, 1),
        "its sha was recorded"
    );
}

/// A file cut off mid-way (one of its rows alone is over the request cap) fails the sync loudly,
/// and no real sha vouches for its rows: the next sync redoes it. The repository row stays as it was.
#[tokio::test]
#[ignore = "needs a throwaway surreal: see the run command in this file's header"]
async fn a_file_cut_off_mid_way_has_no_sha_vouching_for_it() {
    let mut store = store("c0b2_atomic");
    let root = tempdir().unwrap();
    // Sorts before big.rs, so it is written before the sync fails.
    fs::write(root.path().join("a_small.rs"), "pub fn small_one() {}\n").unwrap();
    let mut big = String::new();
    for i in 0..12_000 {
        writeln!(big, "pub fn big_fn_{i}() {{}}").unwrap();
    }
    writeln!(big, "pub fn {}() {{}}", "x".repeat(600 * 1024)).unwrap();
    fs::write(root.path().join("big.rs"), &big).unwrap();
    let src = source("c0b2-atomic", root.path());

    let failed = sync_repository(&mut store, &src).await;
    assert!(
        failed.is_err(),
        "a row over the request cap must fail loudly"
    );
    let hashes = store.existing_hashes("c0b2-atomic").await.unwrap();
    assert!(
        hashes.get("big.rs").is_none_or(String::is_empty),
        "no sha vouches for rows that are not there: {:?}",
        hashes.get("big.rs")
    );
    let small_has_sha = hashes.get("a_small.rs").is_some_and(|sha| !sha.is_empty());
    let small_has_symbols = !store.search("small_one", None).await.unwrap().is_empty();
    assert!(
        small_has_sha && small_has_symbols,
        "a file written before the failure is whole: sha {small_has_sha}, symbols {small_has_symbols}"
    );
    assert!(
        store.status(Some("c0b2-atomic")).await.unwrap().is_empty(),
        "the repository row is written last, so a failed sync does not advance it"
    );
}

fn surreal_client(name: &str) -> SurrealClient {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let namespace = format!("{name}_{nanos}");
    let config: SurrealConfig = serde_json::from_value(json!({
        "url": std::env::var("BORING_TEST_SURREAL_URL").expect("BORING_TEST_SURREAL_URL"),
        "namespace": namespace,
        "database": namespace,
    }))
    .unwrap();
    SurrealClient::new(config.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap()
}

const FILE_AND_SOURCE_INDEXES: [(&str, &str); 3] = [
    ("code_relation", "code_relation_file"),
    ("code_relation", "code_relation_source"),
    ("code_symbol", "code_symbol_file"),
];

fn explained(query: &str) -> String {
    format!("{} EXPLAIN;", query.trim_end_matches(';'))
}

async fn symbol_answer(client: &SurrealClient, id: &str) -> String {
    format!("{:?}", client.code_symbol(id).await.expect("code_symbol"))
}

#[tokio::test]
#[ignore = "needs a throwaway surreal: see the run command in this file's header"]
async fn a_symbol_answers_the_same_with_its_source_index_absent_building_or_ready() {
    let client = surreal_client("codeidx_hint");
    filled_without_the_indexes(&client).await;
    let ids = client
        .run(r#"SELECT VALUE cid FROM code_symbol WHERE repository_id = "plans" AND name = "a0";"#)
        .await
        .unwrap();
    let id = ids[0][0].as_str().expect("symbol id").to_owned();

    let absent = symbol_answer(&client, &id).await;
    assert!(absent.contains("b0"), "{absent}");
    let relations = SurrealClient::code_relations_query("plans", "s");
    let plan = client.run(&explained(&relations)).await.unwrap();
    println!("with no source index: {plan:?}");

    let filler = r#"INSERT INTO code_relation array::range(0, 5000).map(|$i| { repository_id: "plans", file_id: "filler", source_symbol_id: "filler", kind: "calls", start_byte: 0, end_byte: 1 });"#;
    for _ in 0..12 {
        client.run(filler).await.unwrap();
    }
    client
        .run("DEFINE INDEX code_relation_source ON code_relation FIELDS source_symbol_id CONCURRENTLY;")
        .await
        .unwrap();
    let status = || async {
        client
            .run("INFO FOR INDEX code_relation_source ON code_relation;")
            .await
            .unwrap()[0]["building"]["status"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    let before = status().await;
    let building = symbol_answer(&client, &id).await;
    let after = status().await;
    println!("index status around the read: {before} -> {after}");
    assert_ne!(before, "ready", "the read did not meet a building index");
    assert_eq!(building, absent);

    while status().await != "ready" {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(symbol_answer(&client, &id).await, absent);
}

const PLANNED_READS: [(&str, &str); 2] = [
    (
        r#"SELECT VALUE id FROM code_relation WHERE repository_id = "plans" AND file_id = "f""#,
        "code_relation_file",
    ),
    (
        r#"SELECT VALUE id FROM code_symbol WHERE repository_id = "plans" AND file_id = "f""#,
        "code_symbol_file",
    ),
];

async fn filled_without_the_indexes(client: &SurrealClient) {
    let mut store = CodeIndexStore::connect(DEAD_PG)
        .unwrap()
        .with_surreal(Some(client.clone()));
    let root = tempdir().unwrap();
    for file in 0..40 {
        fs::write(
            root.path().join(format!("f{file}.rs")),
            format!("pub fn a{file}() {{ b{file}() }}\npub fn b{file}() {{}}\n"),
        )
        .unwrap();
    }
    sync_repository(&mut store, &source("plans", root.path()))
        .await
        .expect("fill");
    for (table, index) in FILE_AND_SOURCE_INDEXES {
        client
            .run(&format!("REMOVE INDEX IF EXISTS {index} ON {table};"))
            .await
            .unwrap();
    }
}

async fn assert_planned_on_the_indexes(client: &SurrealClient) {
    let mut wrong = Vec::new();
    for delete in [
        r#"DELETE code_relation WHERE repository_id = "plans" AND file_id INSIDE ["f"]"#,
        r#"DELETE code_file WHERE repository_id = "plans" AND cid INSIDE ["f"]"#,
    ] {
        let plan = client.run(&format!("{delete} EXPLAIN;")).await;
        println!("{delete}\n  {plan:?}");
    }
    let relations = SurrealClient::code_relations_query("plans", "s");
    let plan = client.run(&explained(&relations)).await.unwrap()[0].to_string();
    println!("{relations}\n  {plan}");
    if plan.contains("code_relation_repo") || !plan.contains("code_relation_source") {
        wrong.push(format!("the symbol read: {plan}"));
    }
    for (read, index) in PLANNED_READS {
        let plan = client.run(&format!("{read} EXPLAIN;")).await.unwrap()[0].to_string();
        println!("{read}\n  {plan}");
        if plan.contains("TableScan") || !plan.contains(index) {
            wrong.push(format!("{index}: {plan}"));
        }
    }
    for (table, index) in FILE_AND_SOURCE_INDEXES {
        let info = client
            .run(&format!("INFO FOR INDEX {index} ON {table};"))
            .await;
        match info {
            Ok(v) if v[0]["building"]["status"] == "ready" => {}
            other => wrong.push(format!("{index} is not ready: {other:?}")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test]
#[ignore = "needs a throwaway surreal: see the run command in this file's header"]
async fn the_next_code_sync_indexes_a_filled_store() {
    let client = surreal_client("codeidx_sync");
    filled_without_the_indexes(&client).await;
    client
        .code_file_rows("plans")
        .await
        .expect("code_file read");
    assert_planned_on_the_indexes(&client).await;
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn the_engine_catch_up_indexes_a_filled_store() {
    let client = surreal_client("codeidx_engine");
    filled_without_the_indexes(&client).await;
    let pg = std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL");
    let store = drudge::store::Store::open(&pg, 1024)
        .await
        .expect("open pg");
    client.catch_up(&store).await.expect("catch_up");
    assert_planned_on_the_indexes(&client).await;
    let claim = client
        .run("INFO FOR INDEX claim_row_kind ON claim_row;")
        .await
        .expect("claim index info");
    assert_eq!(claim[0]["building"]["status"], "ready", "{claim:?}");
}
