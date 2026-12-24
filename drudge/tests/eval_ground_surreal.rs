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

const VERDICT_WITH_ONE_PAIR_DOWN: &str = r#"
import json, sys
sys.path.insert(0, sys.argv[1])
import run_eval
with open(run_eval.PAIRS, encoding="utf-8") as f:
    heads = {p["query"]: f"eval-mh-{p['n']}" for p in json.load(f)["pairs"]}
golden = {q["query"]: q["expect"][0] for q in run_eval.load_golden()["queries"]}
def search(query, k, hops, *rest):
    stem = heads.get(query)
    if stem == "eval-mh-1" and sys.argv[2] == ("on search" if hops else "off search"):
        return None
    names = [golden[query]] if stem is None else [f"{stem}-head"] + ([f"{stem}-target"] if hops else [])
    return [{"source_path": f"{name}.md"} for name in names]
def ground(head, target):
    down = sys.argv[2] == "ground" and head == "eval-mh-1-head"
    return "cannot measure: down" if down else run_eval.Ground(2, 2, 1)
print(run_eval.run_graph(search=search, ground=ground))
"#;

fn verdict(down: &str) -> String {
    let out = Command::new("python3")
        .args(["-c", VERDICT_WITH_ONE_PAIR_DOWN])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../data/eval"))
        .arg(down)
        .output()
        .expect("python3");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .last()
        .expect("exit code line")
        .to_owned()
}

#[test]
#[ignore = "needs python3 and data/eval requirements"]
fn a_pair_that_cannot_be_read_fails_the_graph_eval() {
    assert_eq!(verdict("none"), "0");
    for down in ["ground", "off search", "on search"] {
        assert_eq!(verdict(down), "1", "{down}");
    }
}

#[test]
#[ignore = "needs python3 and BORING_SURREAL_PASSWORD"]
fn a_store_that_refuses_the_connection_cannot_be_measured() {
    let got = ground_at("http://127.0.0.1:9", "surreal", "unused", "a", "b");
    assert!(
        got.as_str()
            .is_some_and(|m| m.starts_with("cannot measure") && m.contains("URLError")),
        "{got}"
    );
}

fn ground(backend: &str, namespace: &str, head: &str, target: &str) -> Value {
    let url = env("BORING_TEST_SURREAL_URL");
    ground_at(&url, backend, namespace, head, target)
}

fn ground_at(url: &str, backend: &str, namespace: &str, head: &str, target: &str) -> Value {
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
        .env("BORING_SURREAL_URL", url)
        .env(
            "BORING_EVAL_PG_DSN",
            std::env::var("BORING_TEST_DATABASE_URL").unwrap_or_default(),
        )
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
#[ignore = "needs throwaway pg+surreal and python3"]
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
