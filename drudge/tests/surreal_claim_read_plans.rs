#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use drudge::config::SurrealConfig;
use drudge::store::{RegisterAsk, Store, SurrealClient};
use serde_json::{Value, json};

const DIM: usize = 1024;
const SIZES: [usize; 4] = [0, 1, 32, 33];
const HOUR_US: i64 = 3_600_000_000;
const NOT_NOTES: &str = r#""(^|/)(eval-|daily-brief-|weekly-brief-)[^/]*\\.md$""#;
const TAUTOLOGY: &str = r#""(?i)^(incident|decision|status|state|상태|결정|next[-_ ]?(step|action)|action|다음 작업)$""#;

fn env(name: &str) -> String {
    std::env::var(name).expect(name)
}

async fn empty_copy(namespace: &str) -> (Store, SurrealClient) {
    let config: SurrealConfig = serde_json::from_value(json!({
        "url": env("BORING_TEST_SURREAL_URL"), "namespace": namespace, "database": "reads"
    }))
    .unwrap();
    let client = SurrealClient::new(config.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap();
    let store = Store::open(&env("BORING_TEST_DATABASE_URL"), DIM)
        .await
        .expect("open store");
    client.fill_from(&store).await.expect("fill");
    client
        .run("DELETE claim_row; DELETE edge;")
        .await
        .expect("empty the copy");
    (store, client)
}

fn now_us() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros(),
    )
    .unwrap()
}

struct Seed {
    cid: String,
    subject: String,
    predicate: String,
    kind: String,
    value: String,
    source_path: String,
    origin: String,
    valid_from_us: i64,
    superseded: bool,
}

impl Seed {
    fn new(cid: &str, subject: &str, predicate: &str, kind: &str) -> Self {
        Self {
            cid: cid.to_owned(),
            subject: subject.to_owned(),
            predicate: predicate.to_owned(),
            kind: kind.to_owned(),
            value: format!("a long enough value to count as a statement {cid}"),
            source_path: format!("/vault/wiki/{cid}.md"),
            origin: "personal".to_owned(),
            valid_from_us: now_us() - HOUR_US,
            superseded: false,
        }
    }
}

async fn put(client: &SurrealClient, seeds: &[Seed]) {
    for batch in seeds.chunks(20) {
        let sql: Vec<String> = batch
            .iter()
            .map(|s| {
                let mut row = json!({
                    "cid": s.cid, "subject": s.subject, "predicate": s.predicate,
                    "value": s.value, "source_path": s.source_path, "origin": s.origin,
                    "project": "p", "kind": s.kind, "confidence": "certain", "era": "unanchored",
                    "valid_from_us": s.valid_from_us,
                });
                if s.superseded {
                    row["superseded_us"] = json!(s.valid_from_us);
                }
                format!(
                    "UPSERT type::record('claim_row', {}) CONTENT {row};",
                    json!(s.cid)
                )
            })
            .collect();
        client.run(&sql.concat()).await.expect("seed claim_row");
    }
}

async fn claims_edge(client: &SurrealClient, src: &str, dst: &str) {
    let key = json!(format!("{src}|{dst}"));
    client
        .run(&format!(
            "UPSERT type::record('edge', {key}) CONTENT {{cid: {key}, src: {}, dst: {}, kind: 'claims'}};",
            json!(src),
            json!(dst)
        ))
        .await
        .expect("seed edge");
}

async fn rows(client: &SurrealClient, sql: &str) -> Vec<Value> {
    client
        .run(sql)
        .await
        .expect(sql)
        .remove(0)
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn s(row: &Value, field: &str) -> String {
    row[field].as_str().unwrap_or_default().to_owned()
}

fn n(row: &Value, field: &str) -> i64 {
    row[field].as_i64().unwrap_or_default()
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn register_conditions(kinds: &[String], exclude: &[String]) -> String {
    format!(
        "superseded_us = NONE AND origin != NONE AND !(origin IN {}) \
         AND !string::matches(source_path, <regex> {NOT_NOTES}) AND kind IN {}",
        json!(exclude),
        json!(kinds)
    )
}

async fn expected_index(client: &SurrealClient, ask: &RegisterAsk<'_>) -> Vec<String> {
    let docs: Vec<String> = (0..40).map(|i| format!("doc:/d/{i}.md")).collect();
    let dsts: Vec<String> = (0..40).map(|i| format!("claim:s{i}:p")).collect();
    let plans = client
        .explain_claim_reads(ask, &docs, &dsts)
        .await
        .expect("explain");
    let mut faults = Vec::new();
    for (what, plan) in &plans {
        let index = match *what {
            "rules" | "register" | "stalled" => "claim_row_kind",
            "fact slots" => "claim_row_path",
            "declared edges" => "edge_src",
            _ => "claim_row_slot",
        };
        if plan.contains("TableScan") || plan.contains("DynamicScan") || !plan.contains(index) {
            faults.push(format!("{what} is not read off {index}: {plan}"));
        }
    }
    let register = plans.iter().filter(|(what, _)| *what == "register").count();
    if register != 1 {
        faults.push(format!(
            "a register answer reads claim_row {register} times"
        ));
    }
    faults
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn the_claim_reads_walk_no_table() {
    let (_store, client) = empty_copy("claim_read_plans").await;
    let none: Vec<String> = Vec::new();
    for kinds in [
        strings(&["decision"]),
        strings(&["risk", "assumption", "blocked"]),
    ] {
        let ask = RegisterAsk {
            k: 8,
            project: Some("p"),
            kinds: Some(&kinds),
            exclude_origins: &none,
        };
        let faults = expected_index(&client, &ask).await;
        assert!(faults.is_empty(), "{kinds:?}\n{}", faults.join("\n"));
    }
    let control = client
        .run("SELECT cid FROM claim_row WHERE string::concat('claim:', subject, ':', predicate) IN ['a'] EXPLAIN;")
        .await
        .expect("control");
    assert!(
        control[0].to_string().contains("TableScan"),
        "{}",
        control[0]
    );
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_filled_store_gets_the_kind_index_at_sync() {
    let (store, client) = empty_copy("claim_read_index").await;
    client
        .run("REMOVE INDEX IF EXISTS claim_row_kind ON claim_row;")
        .await
        .expect("as a store filled before the index");
    put(&client, &[Seed::new("r0", "subject", "when", "rule")]).await;
    client.catch_up(&store).await.expect("catch_up");
    client.catch_up(&store).await.expect("catch_up again");
    let none: Vec<String> = Vec::new();
    let ask = RegisterAsk {
        k: 8,
        project: None,
        kinds: None,
        exclude_origins: &none,
    };
    let plans = client
        .explain_claim_reads(&ask, &[], &[])
        .await
        .expect("explain");
    let (_, rules) = plans.iter().find(|(what, _)| *what == "rules").unwrap();
    assert!(rules.contains("claim_row_kind"), "{rules}");
    assert_eq!(client.rule_rows().await.expect("rules").len(), 1);
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn register_and_stalled_reads_answer_what_the_old_statements_did() {
    let (_store, client) = empty_copy("claim_read_register").await;
    let exclude = strings(&["company"]);
    let mut made = 0_usize;
    for size in [0, 1, 32, 33, 40] {
        let seeds: Vec<Seed> = (made..size)
            .map(|i| {
                let mut seed = Seed::new(&format!("c{i:03}"), &format!("s{i:03}"), "next", "next");
                seed.valid_from_us = now_us() - (20 * 24 + i64::try_from(i).unwrap()) * HOUR_US;
                if i % 5 == 1 {
                    "short".clone_into(&mut seed.value);
                }
                if i % 7 == 2 {
                    "decision".clone_into(&mut seed.kind);
                }
                seed
            })
            .collect();
        put(&client, &seeds).await;
        if made == 0 && size > 0 {
            let mut sealed = Seed::new("x-sealed", "x", "next", "next");
            sealed.superseded = true;
            let mut company = Seed::new("x-company", "y", "next", "next");
            "company".clone_into(&mut company.origin);
            let mut brief = Seed::new("x-brief", "z", "next", "next");
            "/vault/wiki/daily-brief-1.md".clone_into(&mut brief.source_path);
            put(&client, &[sealed, company, brief]).await;
        }
        made = size;

        for kinds in [strings(&["next"]), strings(&["next", "decision"])] {
            for k in [0_i64, 1, 32, 33, 100] {
                let ask = RegisterAsk {
                    k,
                    project: None,
                    kinds: Some(&kinds),
                    exclude_origins: &exclude,
                };
                let conds = register_conditions(&kinds, &exclude);
                let old = rows(
                    &client,
                    &format!(
                        "SELECT subject, predicate, value, kind, valid_from_us, source_path,
                                (IF string::len(value) < 25 {{ 1 }} ELSE {{ 0 }})
                                + (IF string::matches(predicate, <regex> {TAUTOLOGY}) {{ 1 }} ELSE {{ 0 }}) AS rank
                           FROM claim_row WHERE {conds}
                          ORDER BY rank ASC, valid_from_us DESC, subject ASC, predicate ASC LIMIT {k};"
                    ),
                )
                .await;
                let total = rows(
                    &client,
                    &format!("SELECT count() AS n FROM claim_row WHERE {conds} GROUP ALL;"),
                )
                .await
                .first()
                .map_or(0, |r| n(r, "n"));
                let new = client.register_rows(&ask).await.expect("register_rows");
                let what = format!("register size={size} kinds={kinds:?} k={k}");
                assert_eq!(new.total_matching, total, "{what}");
                assert_eq!(
                    new.rows
                        .iter()
                        .map(|r| (
                            r.subject.clone(),
                            r.value.clone(),
                            r.kind.clone(),
                            r.source_path.clone()
                        ))
                        .collect::<Vec<_>>(),
                    old.iter()
                        .map(|r| (
                            s(r, "subject"),
                            s(r, "value"),
                            s(r, "kind"),
                            Some(s(r, "source_path"))
                        ))
                        .collect::<Vec<_>>(),
                    "{what}"
                );

                let old = rows(
                    &client,
                    &format!(
                        "SELECT subject, value, source_path, valid_from_us FROM claim_row
                          WHERE {conds} AND valid_from_us < {} AND valid_from_us >= {}
                          ORDER BY valid_from_us ASC, source_path ASC, subject ASC, predicate ASC;",
                        now_us() - 7 * 24 * HOUR_US,
                        now_us() - 30 * 24 * HOUR_US,
                    ),
                )
                .await;
                let new = client
                    .stalled_register_rows(&ask, 7)
                    .await
                    .expect("stalled_register_rows");
                assert_eq!(
                    new.total_matching,
                    i64::try_from(old.len()).unwrap(),
                    "{what}"
                );
                assert_eq!(
                    new.rows
                        .iter()
                        .map(|r| r.subject.clone())
                        .collect::<Vec<_>>(),
                    old.iter()
                        .take(usize::try_from(k).unwrap())
                        .map(|r| s(r, "subject"))
                        .collect::<Vec<_>>(),
                    "stalled {what}"
                );
            }
        }
    }
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn rule_rows_answer_what_the_old_statement_did() {
    let (_store, client) = empty_copy("claim_read_rules").await;
    let mut made = 0_usize;
    for size in SIZES {
        let seeds: Vec<Seed> = (made..size)
            .map(|i| {
                let mut seed = Seed::new(
                    &format!("r{i:03}"),
                    &format!("s{:03}", i % 4),
                    "when",
                    "rule",
                );
                seed.valid_from_us = now_us() - i64::try_from(i + 1).unwrap() * HOUR_US;
                seed
            })
            .collect();
        put(&client, &seeds).await;
        if made == 0 && size > 0 {
            let mut sealed = Seed::new("x-sealed", "s000", "when", "rule");
            sealed.superseded = true;
            put(
                &client,
                &[sealed, Seed::new("x-fact", "s000", "is", "fact")],
            )
            .await;
        }
        made = size;
        let mut old: Vec<(String, String)> = rows(
            &client,
            "SELECT subject, value, valid_from_us, predicate, source_path FROM claim_row
              WHERE kind = 'rule' AND superseded_us = NONE
              ORDER BY valid_from_us DESC, predicate ASC, source_path ASC;",
        )
        .await
        .iter()
        .map(|r| (s(r, "subject"), s(r, "value")))
        .collect();
        old.sort_by(|a, b| a.0.cmp(&b.0));
        let new: Vec<(String, String)> = client
            .rule_rows()
            .await
            .expect("rule_rows")
            .into_iter()
            .map(|r| (r.subject, r.value))
            .collect();
        assert_eq!(old.len(), size, "rules size={size}: oracle");
        assert_eq!(new, old, "rules size={size}");
    }
}

async fn declared_matches_old(client: &SurrealClient, asked: &[(String, String)], what: &str) {
    let ids: Vec<&String> = asked.iter().map(|(id, _)| id).collect();
    let edges = rows(
        client,
        &format!(
            "SELECT src, dst FROM edge WHERE kind = 'claims' AND src IN {};",
            json!(ids)
        ),
    )
    .await;
    let dsts: Vec<String> = edges.iter().map(|e| s(e, "dst")).collect();
    let old = rows(
        client,
        &format!(
            "SELECT subject, predicate, value, kind, valid_from_us, source_path FROM claim_row
              WHERE superseded_us = NONE AND origin != NONE
                AND string::concat('claim:', subject, ':', predicate) IN {};",
            json!(dsts)
        ),
    )
    .await;
    let path_of: HashMap<&str, &str> = asked
        .iter()
        .map(|(id, path)| (id.as_str(), path.as_str()))
        .collect();
    let mut picked: HashMap<(&str, String), &Value> = HashMap::new();
    for e in &edges {
        let (src, dst) = (s(e, "src"), s(e, "dst"));
        let path = path_of[src.as_str()];
        let best = old
            .iter()
            .filter(|r| format!("claim:{}:{}", s(r, "subject"), s(r, "predicate")) == dst)
            .max_by_key(|r| (s(r, "source_path") == path, n(r, "valid_from_us")));
        if let Some(best) = best {
            picked.insert((path, dst), best);
        }
    }
    let mut want: Vec<(String, String)> = picked
        .iter()
        .map(|((path, _), r)| ((*path).to_owned(), s(r, "value")))
        .collect();
    want.sort();
    let answer = client
        .declared_claims(asked, 100)
        .await
        .expect("declared_claims");
    let mut got: Vec<(String, String)> = Vec::new();
    for (path, note) in &answer {
        assert_eq!(
            note.total_matching,
            i64::try_from(note.rows.len()).unwrap(),
            "{what}: {path}"
        );
        got.extend(note.rows.iter().map(|r| (path.clone(), r.value.clone())));
    }
    got.sort();
    assert_eq!(got, want, "{what}");
}

fn note(i: usize) -> (String, String) {
    let path = format!("/vault/wiki/n{i:03}.md");
    (format!("doc:{path}"), path)
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn declared_claims_answer_what_the_old_concat_read_did() {
    let (_store, client) = empty_copy("claim_read_declared").await;
    let mut seeds = Vec::new();
    let mut edges = Vec::new();
    for i in 0..33 {
        let (id, _) = note(i);
        seeds.push(Seed::new(
            &format!("a{i:03}"),
            &format!("a{i:03}"),
            "p",
            "fact",
        ));
        edges.push((id, format!("claim:a{i:03}:p")));
        seeds.push(Seed::new(
            &format!("m{i:03}"),
            &format!("m{i:03}"),
            "p",
            "risk",
        ));
        edges.push((note(40).0, format!("claim:m{i:03}:p")));
    }
    let mut own = Seed::new("d-own", "dup", "p", "decision");
    own.source_path = note(0).1;
    own.valid_from_us -= HOUR_US;
    let mut sealed = Seed::new("d-sealed", "dup", "p", "decision");
    sealed.superseded = true;
    seeds.extend([
        own,
        Seed::new("d-newer", "dup", "p", "decision"),
        sealed,
        Seed::new("colon-left", "a:b", "c", "fact"),
        Seed::new("colon-right", "a", "b:c", "fact"),
    ]);
    seeds.last_mut().unwrap().valid_from_us -= HOUR_US;
    edges.extend([
        (note(0).0, "claim:dup:p".to_owned()),
        (note(1).0, "claim:dup:p".to_owned()),
        (note(2).0, "claim:a:b:c".to_owned()),
        (note(3).0, "claim:absent:p".to_owned()),
        (note(3).0, "claim:no-colon".to_owned()),
    ]);
    seeds.push(Seed::new("orphan", "orphan", "p", "fact"));
    edges.push((note(0).0, "claim:orphan:p".to_owned()));
    put(&client, &seeds).await;
    client
        .run("UPDATE type::record('claim_row', 'orphan') UNSET origin;")
        .await
        .expect("a claim of no note");
    for (src, dst) in &edges {
        claims_edge(&client, src, dst).await;
    }
    for size in SIZES {
        let asked: Vec<(String, String)> = (0..size).map(note).collect();
        declared_matches_old(&client, &asked, &format!("{size} notes")).await;
    }
    declared_matches_old(&client, &[note(40)], "33 claims of one note").await;
    let twice: Vec<(String, String)> = (0..33).chain(0..33).map(note).collect();
    declared_matches_old(&client, &twice, "33 notes asked twice").await;
    for i in 0..33 {
        client
            .run(&format!(
                "DELETE edge WHERE src = {} AND dst = {};",
                json!(note(40).0),
                json!(format!("claim:m{i:03}:p"))
            ))
            .await
            .expect("drop an edge");
    }
    for size in SIZES {
        for i in 0..size {
            claims_edge(&client, &note(40).0, &format!("claim:m{i:03}:p")).await;
        }
        declared_matches_old(&client, &[note(40)], &format!("{size} claims")).await;
    }
}
