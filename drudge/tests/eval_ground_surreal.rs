//! The graph eval reads its ground truth (`data/eval/run_eval.py`) from the store the engine
//! writes: on `backend=surreal` the fixture notes are in SurrealDB only.
//!
//! Needs a throwaway pgvector and SurrealDB, and `python3`. Run:
//!   BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!   BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \
//!   cargo test --test eval_ground_surreal -- --ignored --nocapture --test-threads=1
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::process::Command;

use drudge::config::SurrealConfig;
use drudge::store::{NoteChunk, NoteWrite, Store, SurrealClient};
use serde_json::{Value, json};

const DIM: usize = 1024;

const ASK_THE_DEFAULT_GROUND: &str = r#"
import inspect, json, sys
sys.path.insert(0, sys.argv[1])
import run_eval
ground = inspect.signature(run_eval.run_graph).parameters["ground"].default
g = ground(sys.argv[2], sys.argv[3])
print(json.dumps(g if isinstance(g, str) else [g.shared, g.head_at, g.target_at], default=str))
"#;

fn env(name: &str) -> String {
    std::env::var(name).expect(name)
}

async fn write(client: &SurrealClient, path: &str, updated_us: i64) {
    let embedding = vec![0.5_f32; DIM];
    let id = format!("{path}#0");
    client
        .write_note(&NoteWrite {
            path,
            origin: "personal",
            project: "evalground",
            kind: "note",
            title: None,
            tags: &[],
            sha: "sha",
            author: "unknown",
            updated_us,
            chunks: &[NoteChunk {
                id: &id,
                content: "c",
                embedding: &embedding,
            }],
            dim: DIM,
        })
        .await
        .expect("write note");
}

fn ground(backend: &str, namespace: &str, head: &str, target: &str) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("boring.json");
    std::fs::write(
        &config,
        json!({"vector": {"backend": backend, "surreal": {"namespace": namespace, "database": "eval"}}})
            .to_string(),
    )
    .unwrap();
    let out = Command::new("python3")
        .args(["-c", ASK_THE_DEFAULT_GROUND])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../data/eval"))
        .args([head, target])
        .env("BORING_CONFIG", &config)
        .env("BORING_SURREAL_URL", env("BORING_TEST_SURREAL_URL"))
        .env("BORING_EVAL_PG_DSN", env("BORING_TEST_DATABASE_URL"))
        .output()
        .expect("python3");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("json from the script")
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal and python3: see the run command in this file's header"]
async fn the_graph_eval_reads_its_ground_from_the_store_the_engine_writes() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let namespace = format!("evalground_{nanos}");
    let config: SurrealConfig = serde_json::from_value(json!({
        "url": env("BORING_TEST_SURREAL_URL"), "namespace": namespace, "database": "eval",
    }))
    .unwrap();
    let client = SurrealClient::new(config.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap();
    let store = Store::open(&env("BORING_TEST_DATABASE_URL"), DIM)
        .await
        .expect("open pg");
    client.fill_from(&store).await.expect("schema");

    let (head, target) = (format!("eval-{nanos}-head"), format!("eval-{nanos}-target"));
    let (h, t) = (
        format!("/w/vault/wiki/{head}.md"),
        format!("/w/vault/wiki/{target}.md"),
    );
    write(&client, &h, 2_000_000).await;
    write(&client, &t, 1_000_000).await;
    write(&client, &format!("/w/vault/wiki/x{head}.md"), 3_000_000).await;
    for (n, (src, dst, kind)) in [
        (&h, "concept:shared", "about"),
        (&t, "concept:shared", "about"),
        (&h, "claim:s:p", "claims"),
        (&t, "claim:s:p", "claims"),
        (&h, "project:evalground", "about"),
        (&t, "project:evalground", "about"),
        (&h, "concept:only-head", "about"),
    ]
    .into_iter()
    .enumerate()
    {
        client
            .run(&format!(
                "UPSERT type::record('edge', 'e{n}') SET cid = 'e{n}', src = 'doc:{src}', dst = '{dst}', kind = '{kind}';"
            ))
            .await
            .expect("edge");
    }

    assert_eq!(
        ground("surreal", &namespace, &head, &target),
        json!([3, 2_000_000, 1_000_000])
    );
    let missing = ground("surreal", &namespace, &head, "eval-not-written");
    assert!(
        missing
            .as_str()
            .is_some_and(|m| m.contains("0 document rows for eval-not-written.md")),
        "{missing}"
    );
    let on_pg = ground("pgvector", &namespace, &head, &target);
    assert!(
        on_pg
            .as_str()
            .is_some_and(|m| m.starts_with("cannot measure")),
        "on pgvector the ground is pg's, which holds neither note: {on_pg}"
    );
}
