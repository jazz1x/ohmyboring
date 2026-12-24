#![allow(
    clippy::all,
    clippy::pedantic,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic
)]

use std::fmt::Write as _;

use drudge::config::SurrealConfig;
use drudge::store::SurrealClient;
use serde_json::json;

const SYMBOLS: [&str; 8] = [
    "none",
    "one",
    "many",
    "ties",
    "other-only",
    "nulls",
    "huge",
    "missing",
];

fn env(n: &str) -> String {
    std::env::var(n).expect(n)
}

fn client_at(ns: &str) -> SurrealClient {
    let c: SurrealConfig = serde_json::from_value(json!({
        "url": env("BORING_TEST_SURREAL_URL"), "namespace": ns, "database": "d"
    }))
    .unwrap();
    SurrealClient::new(c.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap()
}

fn id(n: usize) -> String {
    format!(
        "{:016x}",
        (n as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)
    )
}

async fn send(c: &SurrealClient, stmts: &[String]) {
    for b in stmts.chunks(50) {
        c.run(&b.concat()).await.expect("seed");
    }
}

async fn schema(c: &SurrealClient, relations: bool) {
    let mut s = String::from(
        "DEFINE NAMESPACE IF NOT EXISTS {ns}; DEFINE DATABASE IF NOT EXISTS d;
         DEFINE TABLE IF NOT EXISTS code_file SCHEMALESS;
         DEFINE TABLE IF NOT EXISTS code_symbol SCHEMALESS;
         DEFINE INDEX IF NOT EXISTS code_symbol_repo ON code_symbol FIELDS repository_id;",
    );
    if relations {
        s.push_str(
            "DEFINE TABLE IF NOT EXISTS code_relation SCHEMALESS;
             DEFINE INDEX IF NOT EXISTS code_relation_repo ON code_relation FIELDS repository_id;
             DEFINE INDEX IF NOT EXISTS code_relation_target ON code_relation FIELDS target_symbol_id;
             DEFINE INDEX IF NOT EXISTS code_relation_file ON code_relation FIELDS repository_id, file_id;
             DEFINE INDEX IF NOT EXISTS code_relation_source ON code_relation FIELDS source_symbol_id;",
        );
    }
    c.run(&s.replace("{ns}", "v666")).await.expect("schema");
}

async fn symbols(c: &SurrealClient) {
    let mut s = Vec::new();
    for repo in ["r1", "r2"] {
        s.push(format!(
            "UPSERT type::record('code_file', 'f-{repo}') CONTENT {{cid: 'f-{repo}', repository_id: '{repo}', relative_path: 'src/{repo}.rs'}};"
        ));
    }
    for name in SYMBOLS.iter().filter(|n| **n != "missing") {
        s.push(format!(
            "UPSERT type::record('code_symbol', '{name}') CONTENT {{cid: '{name}', repository_id: 'r1', file_id: 'f-r1', kind: 'function', name: '{name}', qualified_name: 'a::{name}', start_line: 1, end_line: 2}};"
        ));
    }
    send(c, &s).await;
}

fn row(
    n: usize,
    repo: &str,
    source: &str,
    kind: &str,
    target: Option<&str>,
    at: (usize, usize),
) -> String {
    let cid = id(n);
    let mut r = json!({"cid": cid, "repository_id": repo, "file_id": format!("f-{repo}"),
        "source_symbol_id": source, "kind": kind, "start_byte": at.0, "end_byte": at.1});
    if let Some(t) = target {
        r["target_name"] = json!(t);
        r["target_symbol_id"] = json!(format!("t-{t}-{}", n % 3));
    }
    format!("UPSERT type::record('code_relation', '{cid}') CONTENT {r};")
}

async fn relations(c: &SurrealClient) {
    let mut s = Vec::new();
    let mut n = 0;
    let mut add =
        |repo: &str, source: &str, kind: &str, target: Option<&str>, at: (usize, usize)| {
            n += 1;
            s.push(row(n, repo, source, kind, target, at));
        };
    add("r1", "one", "calls", Some("x"), (5, 9));
    for i in 0..300usize {
        add(
            "r1",
            "many",
            ["calls", "imports"][i % 2],
            Some(&format!("m{}", i % 17)),
            (i * 7 % 101, i),
        );
        add(
            "r2",
            "many",
            "calls",
            Some(&format!("foreign{i}")),
            (i, i + 1),
        );
    }
    for i in 0..60usize {
        add("r1", "ties", "calls", Some("same"), (10, 20 + i));
    }
    for i in 0..5usize {
        add("r2", "other-only", "calls", Some("foreign"), (i, i + 1));
    }
    for i in 0..40usize {
        add("r1", "nulls", "calls", None, (i % 4, 100 + i));
        add("r1", "nulls", "calls", Some("named"), (i % 4, 200 + i));
    }
    for i in 0..5000usize {
        add(
            "r1",
            "huge",
            "calls",
            Some(&format!("h{}", i % 50)),
            (i % 997, i),
        );
    }
    for i in 0..3000usize {
        add(
            "r1",
            &format!("noise{}", i % 30),
            "calls",
            Some("z"),
            (i, i + 1),
        );
    }
    send(c, &s).await;
}

async fn status(c: &SurrealClient) -> String {
    match c
        .run("INFO FOR INDEX code_relation_source ON code_relation;")
        .await
    {
        Ok(v) => v[0]["building"]["status"]
            .as_str()
            .unwrap_or("none")
            .to_owned(),
        Err(e) => format!("err {e}"),
    }
}

async fn answers(c: &SurrealClient, out: &mut String) {
    for name in SYMBOLS {
        match c.code_symbol(name).await {
            Ok(None) => writeln!(out, "{name} none").unwrap(),
            Ok(Some(d)) => {
                let repos = d.relations.len();
                writeln!(out, "{name} n={repos} {:?}", d).unwrap();
            }
            Err(e) => writeln!(out, "{name} ERR {e:#}").unwrap(),
        }
    }
}

fn save(state: &str, text: &str) {
    std::fs::write(
        format!("{}/{}_{state}.txt", env("V666_OUT"), env("V666_TAG")),
        text,
    )
    .unwrap();
    let head: Vec<String> = text.lines().map(|l| l.chars().take(70).collect()).collect();
    println!("== {state}\n{}", head.join("\n"));
}

#[tokio::test]
#[ignore = "needs a throwaway surreal"]
async fn v666() {
    let tag = env("V666_TAG");

    let c = client_at("v666");
    let mut out = String::new();
    answers(&c, &mut out).await;
    save(&format!("0-nothing"), &out);

    schema(&c, false).await;
    let mut out = String::new();
    answers(&c, &mut out).await;
    save("1-no-relation-table-empty", &out);
    symbols(&c).await;
    let mut out = String::new();
    answers(&c, &mut out).await;
    save("2-no-relation-table", &out);

    schema(&c, true).await;
    relations(&c).await;
    let mut out = String::new();
    answers(&c, &mut out).await;
    save("3-ready", &out);

    for (name, repo) in [("many", "r1"), ("huge", "r1"), ("ties", "r1")] {
        let scan = c
            .run(&format!(
                "SELECT count() AS n FROM code_relation WITH NOINDEX WHERE repository_id = '{repo}' AND source_symbol_id = '{name}' GROUP ALL;"
            ))
            .await
            .unwrap();
        println!("scan count {name}: {}", scan[0]);
    }

    c.run("REMOVE INDEX code_relation_source ON code_relation;")
        .await
        .unwrap();
    let mut out = String::new();
    answers(&c, &mut out).await;
    save("4-source-index-absent", &out);

    let filler = "INSERT INTO code_relation array::range(0, 5000).map(|$i| { repository_id: 'r1', file_id: 'filler', source_symbol_id: 'filler', kind: 'calls', start_byte: 0, end_byte: 1 });";
    for _ in 0..30 {
        c.run(filler).await.unwrap();
    }
    c.run(
        "DEFINE INDEX code_relation_source ON code_relation FIELDS source_symbol_id CONCURRENTLY;",
    )
    .await
    .unwrap();
    for name in SYMBOLS {
        let before = status(&c).await;
        let mut one = String::new();
        match c.code_symbol(name).await {
            Ok(None) => one.push_str("none"),
            Ok(Some(d)) => write!(one, "{:?}", d).unwrap(),
            Err(e) => write!(one, "ERR {e:#}").unwrap(),
        }
        println!(
            "building read {name}: {before} -> {} len={}",
            status(&c).await,
            one.len()
        );
    }
    let before = status(&c).await;
    let mut out = String::new();
    answers(&c, &mut out).await;
    println!(
        "status around building answers: {before} -> {}",
        status(&c).await
    );
    save("5-source-index-building", &out);
    while status(&c).await != "ready" {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let mut out = String::new();
    answers(&c, &mut out).await;
    save("6-rebuilt", &out);

    for index in [
        "code_relation_source",
        "code_relation_repo",
        "code_relation_file",
        "code_relation_target",
    ] {
        c.run(&format!("REMOVE INDEX {index} ON code_relation;"))
            .await
            .unwrap();
    }
    let mut out = String::new();
    answers(&c, &mut out).await;
    save("7-no-index-at-all", &out);
    println!("done {tag}");
}
