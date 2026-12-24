#![allow(
    clippy::all,
    clippy::pedantic,
    clippy::panic,
    clippy::expect_used,
    clippy::unwrap_used
)]
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use drudge::config::SurrealConfig;
use drudge::store::{NoteChunk, NoteWrite, Store, SurrealClient};
use serde_json::{Value, json};

const DIM: usize = 16;

fn env(n: &str) -> String {
    std::env::var(n).expect(n)
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (self.0 >> 33) % n
    }
}

#[derive(Clone)]
struct Note {
    chunks: Vec<(String, u64)>,
    project: &'static str,
    origin: &'static str,
    us: i64,
}

fn emb(seed: u64) -> Vec<f32> {
    let mut v = vec![0.125_f32; DIM];
    v[(seed % DIM as u64) as usize] = 0.5 + (seed % 7) as f32 * 0.1;
    v
}

async fn put(c: &SurrealClient, path: &str, n: &Note) -> anyhow::Result<()> {
    let ids: Vec<String> = (0..n.chunks.len()).map(|i| format!("{path}#{i}")).collect();
    let embs: Vec<Vec<f32>> = n.chunks.iter().map(|(_, e)| emb(*e)).collect();
    let chunks: Vec<NoteChunk<'_>> = (0..n.chunks.len())
        .map(|i| NoteChunk {
            id: &ids[i],
            content: &n.chunks[i].0,
            embedding: &embs[i],
        })
        .collect();
    c.write_note(&NoteWrite {
        path,
        origin: n.origin,
        project: n.project,
        kind: "note",
        title: None,
        tags: &[],
        sha: "s",
        author: "agent",
        updated_us: n.us,
        chunks: &chunks,
        dim: DIM,
    })
    .await
}

type Rows = BTreeMap<String, Value>;

async fn rows(c: &SurrealClient, table: &str) -> Rows {
    let out = c
        .run(&format!("SELECT cid, source_path, project, doc_updated_us, content, origin, embedding FROM {table};"))
        .await
        .expect(table);
    out[0]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["cid"].as_str().unwrap().to_owned(), r.clone()))
        .collect()
}

fn want(model: &BTreeMap<String, Note>, project: Option<&str>) -> Rows {
    let mut out = Rows::new();
    for (path, n) in model {
        if project.is_some_and(|p| p != n.project) {
            continue;
        }
        for (i, (content, e)) in n.chunks.iter().enumerate() {
            let cid = format!("{path}#{i}");
            out.insert(cid.clone(), json!({"cid": cid, "source_path": path, "project": n.project,
                "doc_updated_us": n.us, "content": content, "origin": n.origin, "embedding": emb(*e)}));
        }
    }
    out
}

fn differs(have: &Rows, want: &Rows) -> Option<String> {
    if have.keys().collect::<Vec<_>>() != want.keys().collect::<Vec<_>>() {
        return Some(format!(
            "keys have={:?} want={:?}",
            have.keys().collect::<Vec<_>>(),
            want.keys().collect::<Vec<_>>()
        ));
    }
    for (k, h) in have {
        let w = &want[k];
        for f in [
            "source_path",
            "project",
            "doc_updated_us",
            "content",
            "origin",
        ] {
            if h[f] != w[f] {
                return Some(format!("{k}.{f}: {} != {}", h[f], w[f]));
            }
        }
        let (a, b) = (
            h["embedding"].as_array().unwrap(),
            w["embedding"].as_array().unwrap(),
        );
        if a.len() != b.len()
            || a.iter()
                .zip(b)
                .any(|(x, y)| (x.as_f64().unwrap() - y.as_f64().unwrap()).abs() > 1e-6)
        {
            return Some(format!("{k}.embedding"));
        }
    }
    None
}

async fn dirty(c: &SurrealClient, t: &str) -> u64 {
    let out = c
        .run(&format!(
            "SELECT VALUE dirty FROM type::record('vector_meta', '{t}');"
        ))
        .await
        .unwrap();
    out[0][0].as_u64().unwrap_or(0)
}

#[tokio::test]
#[ignore = "verify"]
async fn zz_random_writes_equal_full_rewrite() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let admin = env("BORING_TEST_DATABASE_URL");
    let (db, conn) = tokio_postgres::connect(&admin, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    let name = format!("zzdiff_{stamp}");
    db.batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .unwrap();
    let dsn = format!("{}/{name}", admin.rsplit_once('/').unwrap().0);
    let pg = Store::open(&dsn, DIM).await.unwrap();
    let mut totals = BTreeMap::<&str, usize>::new();
    for seed in 1..=8_u64 {
        let ns = format!("{name}_{seed}");
        let cfg: SurrealConfig = serde_json::from_value(
            json!({"url": env("BORING_TEST_SURREAL_URL"), "namespace": ns, "database": ns}),
        )
        .unwrap();
        let c = SurrealClient::new(cfg.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap();
        c.fill_from(&pg).await.unwrap();
        let mut r = Rng(seed);
        let mut model = BTreeMap::<String, Note>::new();
        for step in 0..150 {
            let path = format!("/r/n{}.md", r.below(4));
            let tables = ["chunk", "chunk_p_alpha", "chunk_p_beta"];
            let have: Vec<String> = serde_json::from_value(
                c.run("RETURN object::keys((INFO FOR DB).tables);")
                    .await
                    .unwrap()[0]
                    .clone(),
            )
            .unwrap();
            let mut before = Vec::new();
            for t in tables {
                if have.iter().any(|h| h == t) {
                    before.push((t, rows(&c, t).await, dirty(&c, t).await));
                }
            }
            let fresh = |r: &mut Rng| (format!("text {}", r.below(6)), r.below(9));
            let base = model.get(&path).cloned().unwrap_or_else(|| Note {
                chunks: vec![fresh(&mut r)],
                project: "alpha",
                origin: "personal",
                us: 1,
            });
            let mut n = base.clone();
            let len = n.chunks.len() as u64;
            let op = [
                "same",
                "content",
                "embedding",
                "swap",
                "append",
                "truncate",
                "project",
                "origin",
                "mtime",
                "delete",
                "failed",
                "swapidx",
                "bulk",
            ][r.below(13) as usize];
            match op {
                "content" => {
                    let i = r.below(len) as usize;
                    n.chunks[i].0 = format!("edit {}", r.below(1000));
                }
                "embedding" => {
                    let i = r.below(len) as usize;
                    n.chunks[i].1 += 1;
                }
                "swap" => {
                    let (i, j) = (r.below(len) as usize, r.below(len) as usize);
                    n.chunks.swap(i, j);
                }
                "append" => n.chunks.push(fresh(&mut r)),
                "truncate" => {
                    if len > 1 {
                        n.chunks.truncate(1 + r.below(len - 1) as usize);
                    }
                }
                "project" => n.project = ["", "alpha", "beta", "Bad Slug"][r.below(4) as usize],
                "origin" => n.origin = ["personal", "work"][r.below(2) as usize],
                "mtime" => n.us += 1,
                "bulk" => {
                    n.chunks = (0..1 + r.below(12)).map(|_| fresh(&mut r)).collect();
                }
                _ => {}
            }
            *totals.entry(op).or_default() += 1;
            match op {
                "delete" => {
                    c.delete_note(&path).await.unwrap();
                    model.remove(&path);
                }
                "failed" => {
                    n.chunks.push(fresh(&mut r));
                    c.run("DEFINE EVENT zzboom ON TABLE chunk WHEN true THEN { THROW 'boom' };")
                        .await
                        .unwrap();
                    assert!(
                        put(&c, &path, &n).await.is_err(),
                        "seed {seed} step {step}: injected failure"
                    );
                    c.run("REMOVE EVENT zzboom ON TABLE chunk;").await.unwrap();
                }
                "swapidx" => {
                    c.swap_if_changed().await.unwrap();
                }
                _ => {
                    put(&c, &path, &n).await.expect("put");
                    model.insert(path.clone(), n.clone());
                }
            }
            let have: Vec<String> = serde_json::from_value(
                c.run("RETURN object::keys((INFO FOR DB).tables);")
                    .await
                    .unwrap()[0]
                    .clone(),
            )
            .unwrap();
            for (t, project) in [
                ("chunk", None),
                ("chunk_p_alpha", Some("alpha")),
                ("chunk_p_beta", Some("beta")),
            ] {
                if !have.iter().any(|h| h == t) {
                    continue;
                }
                let now = rows(&c, t).await;
                if let Some(why) = differs(&now, &want(&model, project)) {
                    panic!("seed {seed} step {step} op {op} table {t}: {why}");
                }
                if op != "swapidx"
                    && let Some((_, old, d)) = before.iter().find(|b| b.0 == t)
                    && differs(&now, old).is_some()
                {
                    assert!(
                        dirty(&c, t).await > *d,
                        "seed {seed} step {step} op {op}: {t} changed, dirty stayed {d}"
                    );
                }
            }
        }
        c.run(&format!("REMOVE NAMESPACE {ns};")).await.unwrap();
    }
    println!("ZZ ops={totals:?}");
}
