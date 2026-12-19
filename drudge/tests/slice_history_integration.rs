//! C-PORT-S1 parity: the Rust `slice_history` answers what the Python door answered.
//!
//! `fixtures/slice_history_python.json` holds the Python module's own output (frozen — its generator
//! `slice_history_python_golden.py` was deleted with the Python door) for one fixture of claims and eleven inputs, among
//! them an unknown key, a key whose notes the origin policy hides, a key with no run, and refused
//! arguments. A throwaway pg is filled with the fixture (including the rows the read must drop:
//! another predicate, another prefix, a claim whose note is gone, a hidden origin), copied into a
//! throwaway Surreal, and `slice_history::parse_args` + `answer` run on both routes; each output
//! must equal the golden. An empty store answers the empty-history shape.
//!
//! Needs a throwaway pgvector and a throwaway SurrealDB (the seed DELETEs every graph table). Run:
//!   BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!   BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \
//!   cargo test --test slice_history_integration -- --ignored --nocapture --test-threads=1
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::panic
)]

use std::time::{SystemTime, UNIX_EPOCH};

use drudge::config::SurrealConfig;
use drudge::frontmatter::{Author, FrontMatter};
use drudge::slice_history::{answer, parse_args};
use drudge::store::{Store, SurrealClient, VectorRoute};
use serde_json::{Value, json};
use tokio_postgres::NoTls;

const DIM: usize = 1024;
const GOLDEN: &str = include_str!("fixtures/slice_history_python.json");

fn env(name: &str) -> String {
    std::env::var(name).expect(name)
}

fn nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

fn client_at(namespace: &str) -> SurrealClient {
    let config: SurrealConfig = serde_json::from_value(
        json!({"url": env("BORING_TEST_SURREAL_URL"), "namespace": namespace, "database": namespace}),
    )
    .unwrap();
    SurrealClient::new(config.settings(&|n| std::env::var(n).ok()).unwrap()).unwrap()
}

async fn seed(pg: &Store, db: &tokio_postgres::Client, rows: &[Value]) {
    db.batch_execute(
        "DELETE FROM claim; DELETE FROM edge; DELETE FROM node; DELETE FROM document;",
    )
    .await
    .unwrap();
    let mut noted = std::collections::HashSet::new();
    for row in rows {
        let (Some(origin), path) = (row["origin"].as_str(), row["source_path"].as_str().unwrap())
        else {
            continue;
        };
        if !noted.insert(path.to_owned()) {
            continue;
        }
        let front = FrontMatter {
            origin: origin.to_owned(),
            project: "slice".to_owned(),
            kind: "note".to_owned(),
            source_path: path.to_owned(),
            title: Some(path.to_owned()),
            author: Author::Unknown,
            ..Default::default()
        };
        pg.upsert_document(&front, &format!("sha-{path}"), SystemTime::now())
            .await
            .unwrap();
    }
    for row in rows {
        let superseded = row["superseded"].as_bool().unwrap();
        db.execute(
            "INSERT INTO claim (subject, predicate, value, source_path, valid_from, superseded_at)
             VALUES ($1, $2, $3, $4, timestamptz 'epoch' + ($5::bigint * interval '1 microsecond'),
                     CASE WHEN $6 THEN now() END)",
            &[
                &row["subject"].as_str().unwrap(),
                &row["predicate"].as_str().unwrap(),
                &row["value"].as_str().unwrap(),
                &row["source_path"].as_str().unwrap(),
                &row["valid_from_us"].as_i64().unwrap(),
                &superseded,
            ],
        )
        .await
        .unwrap();
    }
}

/// What the tool gives for `args`: the payload, or the refusal text.
async fn ask(store: &Store, args: &Value, exclude: &[String]) -> Result<Value, String> {
    Ok(serde_json::to_value(ask_text(store, args, exclude).await?.0).unwrap())
}

/// The payload and the text the MCP answer carries (`content[0].text`).
async fn ask_text(
    store: &Store,
    args: &Value,
    exclude: &[String],
) -> Result<(drudge::slice_history::SlicePayload, String), String> {
    let parsed = parse_args(Some(args)).map_err(|e| e.to_string())?;
    let payload = answer(store, &parsed, exclude).await.unwrap();
    let text = serde_json::to_string(&payload).unwrap();
    Ok((payload, text))
}

async fn check(label: &str, store: &Store, cases: &Value, exclude: &[String]) -> usize {
    let mut checked = 0;
    for case in cases.as_array().unwrap() {
        let args = &case["args"];
        let got = ask_text(store, args, exclude).await;
        match (case.get("expect"), case.get("reject")) {
            (Some(expect), None) => {
                let (payload, text) = got.as_ref().unwrap();
                assert_eq!(
                    &serde_json::to_value(payload).unwrap(),
                    expect,
                    "{label} {args}"
                );
                // the door's text is `json.dumps(payload, ensure_ascii=False, separators=(",", ":"))`
                assert_eq!(text, case["text"].as_str().unwrap(), "{label} text {args}");
            }
            (None, Some(reject)) => {
                assert_eq!(got.unwrap_err(), reject.as_str().unwrap(), "{label} {args}");
            }
            _ => panic!("golden case has neither expect nor reject: {case}"),
        }
        checked += 1;
    }
    checked
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn slice_history_equals_the_python_golden_on_pg_and_surreal() {
    let golden: Value = serde_json::from_str(GOLDEN).unwrap();
    let rows = golden["rows"].as_array().unwrap();
    let exclude: Vec<String> = golden["exclude_origins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o.as_str().unwrap().to_owned())
        .collect();

    let dsn = env("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let db = {
        let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
        tokio::spawn(conn);
        db
    };

    // an empty store: an empty history, not an error
    seed(&pg, &db, &[]).await;
    let client = client_at(&format!("slicehist_empty_{}", nanos()));
    client.fill_from(&pg).await.expect("fill empty");
    let sur_empty = Store::open(&dsn, DIM)
        .await
        .unwrap()
        .with_vector_route(VectorRoute::Surreal(client));
    let n_pg = check("pg/empty", &pg, &golden["empty_store_cases"], &exclude).await;
    let n_sur = check(
        "surreal/empty",
        &sur_empty,
        &golden["empty_store_cases"],
        &exclude,
    )
    .await;
    println!("C-PORT-S1 empty store: pg {n_pg} == golden, surreal {n_sur} == golden");

    // the fixture
    seed(&pg, &db, rows).await;
    let client = client_at(&format!("slicehist_{}", nanos()));
    let tables = client.fill_from(&pg).await.expect("fill");
    assert!(tables.iter().all(drudge::store::FillTable::same), "fill");
    let sur = Store::open(&dsn, DIM)
        .await
        .unwrap()
        .with_vector_route(VectorRoute::Surreal(client));
    let n_pg = check("pg", &pg, &golden["cases"], &exclude).await;
    let n_sur = check("surreal", &sur, &golden["cases"], &exclude).await;
    println!("C-PORT-S1 fixture: pg {n_pg}/{n_pg} == golden, surreal {n_sur}/{n_sur} == golden");
    assert!(n_pg >= 3 && n_sur >= 3);

    // the policy is read per call: with nothing excluded the hidden key shows both of its runs
    let open = ask(&pg, &json!({"key": "slice/hidden"}), &[])
        .await
        .unwrap();
    assert_eq!(
        open["runs"].as_array().unwrap().len(),
        2,
        "pg without policy"
    );
    let open = ask(&sur, &json!({"key": "slice/hidden"}), &[])
        .await
        .unwrap();
    assert_eq!(
        open["runs"].as_array().unwrap().len(),
        2,
        "surreal without policy"
    );
}
