//! C-PORT-S2 parity: MCP `recall` answers the bytes the Python door answered when the prompt names
//! `wiki-NNNN`. `tests/fixtures/named_recall_python.json` (the answers and the
//! vault's files, written to a temp dir here) is the output of the real Python modules
//! (the generator `named_recall_python_golden.py` was deleted with the Python door, C-PORT-DEL1): the
//! door's `mcp_recall.augment` over a constant engine answer, "(no experience recalled)".
//!
//! The Python golden is `<prefix>\n\n<engine answer>`, or the engine answer alone when the door
//! adds nothing. The engine answer here is the real `mcp_recall` of the same state (the vault's
//! wiki notes are in its index, an embedding stub answers its vector leg), so what is pinned is the
//! whole `content[0].text` of `/mcp` == golden prefix + `\n\n` + that engine answer, byte for byte.
//! Three routes: no store (no database needed), a throwaway pg (`BORING_TEST_DATABASE_URL`), and
//! pg filled into a throwaway Surreal that serves the vectors (`BORING_TEST_SURREAL_URL`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use serde_json::{Value, json};

use super::mcp::mcp_recall;
use super::split_tests::{call, dsn, seeded_store, state_with};
use crate::serve::{AppState, build_router};
use crate::store::{Store, SurrealClient, VectorRoute};

const PYTHON: &str = include_str!("../../tests/fixtures/named_recall_python.json");

/// The golden's vault written to a temp dir: its files by exact content, and the directories
/// that stand where a note should be (the read of one fails the way a broken mount does).
fn vault(golden: &Value) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let wiki = dir.path().join("wiki");
    std::fs::create_dir(&wiki).unwrap();
    for (name, text) in golden["vault_files"].as_object().unwrap() {
        std::fs::write(wiki.join(name), text.as_str().unwrap()).unwrap();
    }
    for name in golden["vault_dirs"].as_array().unwrap() {
        std::fs::create_dir(wiki.join(name.as_str().unwrap())).unwrap();
    }
    dir
}

/// `/embeddings` answering one fixed unit vector — enough for the vector leg to run.
async fn embed_stub() -> String {
    let app = axum::Router::new().route(
        "/embeddings",
        axum::routing::post(|| async {
            let mut v = vec![0.0_f32; 1024];
            v[0] = 1.0;
            axum::Json(json!({"data": [{"embedding": v}]}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    url
}

async fn state(store: Option<Store>) -> AppState {
    let mut state = state_with(store, None);
    let mut cfg = (*state.cfg).clone();
    cfg.llm.base_url = embed_stub().await;
    state.llm = Arc::new(crate::llm::Llm::from_config(&cfg));
    state.cfg = Arc::new(cfg);
    state
}

fn recall_body(query: &str) -> String {
    json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
           "params": {"name": "recall", "arguments": {"query": query}}})
    .to_string()
}

async fn recall_text(router: &axum::Router, query: &str) -> String {
    let (status, body) = call(router, "POST", "/mcp", &[], &recall_body(query)).await;
    assert_eq!(status, 200, "{query}");
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["result"]["isError"], false, "{query}: {v}");
    let text = v["result"]["content"][0]["text"].as_str();
    assert!(text.is_some(), "{query}: {v}");
    text.unwrap_or_default().to_owned()
}

/// Every golden prompt through `/mcp`; returns how many were checked.
async fn matches_python(label: &str, mut state: AppState) -> usize {
    let golden: Value = serde_json::from_str(PYTHON).unwrap();
    let engine_const = golden["engine_text"].as_str().unwrap();
    let vault = vault(&golden);
    state.vault_dir = Arc::new(Some(vault.path().to_owned()));
    let router = build_router(state.clone());
    let mut checked = 0;
    for case in golden["cases"].as_array().unwrap() {
        let query = case["query"].as_str().unwrap();
        let prefix = case["expect"]
            .as_str()
            .unwrap()
            .strip_suffix(engine_const)
            .unwrap();
        let engine = mcp_recall(&state, Some(&json!({"query": query})))
            .await
            .unwrap();
        let want = format!("{prefix}{engine}");
        assert_eq!(recall_text(&router, query).await, want, "{label} {query:?}");
        checked += 1;
    }
    checked
}

#[tokio::test]
async fn recall_equals_the_python_door_without_a_store() {
    let n = matches_python("no store", state(None).await).await;
    assert!(n >= 30);
    println!("C-PORT-S2 no store: {n}/{n} recall answers == Python door");
}

#[tokio::test]
async fn recall_equals_the_python_door_on_pg_and_surreal() {
    let Some(dsn) = dsn() else {
        eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
        return;
    };
    let pg = seeded_store(&dsn).await;
    let n_pg = matches_python("pg", state(Some(pg)).await).await;
    println!("C-PORT-S2 pg: {n_pg}/{n_pg} recall answers == Python door");

    let Ok(surreal_url) = std::env::var("BORING_TEST_SURREAL_URL") else {
        eprintln!("SKIP surreal: BORING_TEST_SURREAL_URL not set");
        return;
    };
    let pg = seeded_store(&dsn).await;
    let namespace = format!(
        "named_recall_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let config: crate::config::SurrealConfig = serde_json::from_value(
        json!({"url": surreal_url, "namespace": namespace, "database": namespace}),
    )
    .unwrap();
    let client = SurrealClient::new(config.settings(&|n| std::env::var(n).ok()).unwrap()).unwrap();
    client.fill_from(&pg).await.expect("fill surreal");
    let n_sur = matches_python(
        "surreal",
        state(Some(pg.with_vector_route(VectorRoute::Surreal(client)))).await,
    )
    .await;
    println!("C-PORT-S2 surreal: {n_sur}/{n_sur} recall answers == Python door");
}
