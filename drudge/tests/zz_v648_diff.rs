#![allow(
    clippy::all,
    clippy::pedantic,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic
)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use drudge::config::SurrealConfig;
use drudge::entity::{self, Ask};
use drudge::store::{ChangedDocs, RegisterAsk, Store, SurrealClient, VectorRoute};
use drudge::vector::VectorIndex;
use serde_json::json;

const DIM: usize = 1024;
const HOUR: i64 = 3_600_000_000;

fn env(n: &str) -> String {
    std::env::var(n).expect(n)
}

struct Rng(u64);
impl Rng {
    fn n(&mut self, m: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % m.max(1) as u64) as usize
    }
    fn pick<'a>(&mut self, v: &[&'a str]) -> &'a str {
        v[self.n(v.len())]
    }
}

fn client_at(ns: &str) -> SurrealClient {
    let c: SurrealConfig = serde_json::from_value(json!({
        "url": env("BORING_TEST_SURREAL_URL"), "namespace": ns, "database": "d"
    }))
    .unwrap();
    SurrealClient::new(c.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap()
}

fn path(i: usize) -> String {
    if i % 23 == 22 {
        format!("/v/wiki/daily-brief-{i}.md")
    } else {
        format!("/v/wiki/n{i:04}.md")
    }
}

fn now_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64
}

const KINDS: [&str; 8] = [
    "fact",
    "decision",
    "next",
    "blocked",
    "risk",
    "rule",
    "assumption",
    "term",
];
const PREDS: [&str; 9] = [
    "p",
    "goal",
    "check",
    "decision",
    "next step",
    "b:c",
    "c",
    "상태",
    "when",
];

fn subject(r: &mut Rng, pool: usize) -> String {
    match r.n(12) {
        0 => "a".into(),
        1 => "a:b".into(),
        2 => "north".into(),
        3 => "한글 \"주제\" \\x".into(),
        _ => format!("s{}", r.n(pool)),
    }
}

async fn send(c: &SurrealClient, stmts: &[String]) {
    for b in stmts.chunks(40) {
        c.run(&b.concat()).await.expect("seed");
    }
}

async fn seed(ns: &str, seed: u64, state: usize) {
    let store = Store::open(&env("BORING_TEST_DATABASE_URL"), DIM)
        .await
        .unwrap();
    let c = client_at(ns);
    c.fill_from(&store).await.expect("fill");
    c.run(
        "DELETE claim_row; DELETE claim; DELETE edge; DELETE document; DELETE chunk; DELETE node;",
    )
    .await
    .unwrap();
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let docs = [0, 1, 40, 70, 700, 1100][state % 6];
    let claims = [0, 1, 70, 400, 1500, 4200][state % 6];
    let pool = 1 + r.n(if claims > 500 { 900 } else { 40 });
    let now = now_us();
    let mut s = Vec::new();
    for i in 0..docs {
        let p = json!(path(i));
        let mut row = json!({"cid": path(i), "source_path": path(i), "origin": r.pick(&["personal", "personal", "company"]),
            "project": r.pick(&["p", "q", ""]), "kind": "note", "tags": [], "sha": "s", "extracted_sha": "",
            "updated_us": now - (r.n(30) as i64) * HOUR, "author": r.pick(&["owner", "unknown", "agent"]), "ingested_us": i});
        row["title"] = json!(format!("t{i}"));
        s.push(format!(
            "UPSERT type::record('document', {p}) CONTENT {row};"
        ));
        let ch = format!("{}#0", path(i));
        let mut v = vec![0.0f32; DIM];
        v[i % DIM] = 1.0;
        s.push(format!(
            "UPSERT type::record('chunk', {k}) CONTENT {{cid: {k}, source_path: {p}, project: 'p', doc_updated_us: 1, content: 'c{i}', origin: 'personal', embedding: {e}}};",
            k = json!(ch), e = json!(v)
        ));
    }
    let concepts = 1 + r.n(90);
    for i in 0..concepts {
        let id = format!("concept:c{i}");
        s.push(format!(
            "UPSERT type::record('node', {k}) CONTENT {{cid: {k}, kind: 'concept', label: {l}}};",
            k = json!(id),
            l = json!(format!("c{i}"))
        ));
    }
    let sessions = if docs == 0 { 0 } else { 45 };
    for i in 0..sessions {
        let id = format!("session:s{i}");
        let day = now - (r.n(40) as i64) * 24 * HOUR;
        let label = chrono::DateTime::from_timestamp_micros(day)
            .unwrap()
            .format("%Y-%m-%d_%H%M")
            .to_string();
        s.push(format!(
            "UPSERT type::record('node', {k}) CONTENT {{cid: {k}, kind: 'session', label: {l}}};",
            k = json!(id),
            l = json!(label)
        ));
    }
    let mut slots: Vec<(String, String)> = Vec::new();
    for i in 0..claims {
        let subj = subject(&mut r, pool);
        let pred = r.pick(&PREDS).to_string();
        slots.push((subj.clone(), pred.clone()));
        let cid = format!("k{:08x}-{i}", r.n(1 << 30));
        let kind = r.pick(&KINDS);
        let value = if r.n(5) == 0 {
            format!("v{}", r.n(9))
        } else {
            format!("a long enough value to count as a statement {}", r.n(200))
        };
        let vf = now - (r.n(60) as i64) * 17 * HOUR - HOUR / 2;
        let src = if r.n(9) == 0 || docs == 0 {
            "/v/wiki/absent.md".to_string()
        } else {
            let span = if r.n(3) == 0 { 3 } else { docs };
            path(r.n(docs.min(span)))
        };
        let mut row = json!({"cid": cid, "subject": subj, "predicate": pred, "value": value, "source_path": src,
            "kind": kind, "confidence": r.pick(&["certain", "tentative"]), "era": "unanchored", "valid_from_us": vf});
        match r.n(8) {
            0 => {}
            1 => row["origin"] = json!("company"),
            _ => row["origin"] = json!("personal"),
        }
        match r.n(4) {
            0 => {}
            1 => row["project"] = json!("q"),
            _ => row["project"] = json!("p"),
        }
        let closed = r.n(5) == 0;
        if closed {
            row["superseded_us"] = json!(vf + 1);
        }
        if r.n(11) == 0 {
            row["said_by"] = json!("owner");
        }
        s.push(format!(
            "UPSERT type::record('claim_row', {}) CONTENT {row};",
            json!(cid)
        ));
        if (kind == "risk" || kind == "blocked") && r.n(8) != 0 {
            let mut v = vec![0.0f32; DIM];
            v[r.n(12)] = 1.0;
            v[20 + r.n(3)] = 0.05;
            s.push(format!(
                "UPSERT type::record('claim', {k}) CONTENT {{cid: {k}, subject: {su}, predicate: {pr}, valid_from_us: {vf}, source_path: {sp}, origin: 'personal', project: 'p', kind: {kd}, embedding: {e}}};",
                k = json!(cid), su = row["subject"], pr = row["predicate"], sp = row["source_path"], kd = json!(kind), e = json!(v)
            ));
        }
    }
    let edge = |src: String, dst: String, kind: &str, s: &mut Vec<String>| {
        let key = format!("{src}|{dst}|{kind}");
        s.push(format!(
            "UPSERT type::record('edge', {k}) CONTENT {{cid: {k}, src: {}, dst: {}, kind: {}}};",
            json!(src),
            json!(dst),
            json!(kind),
            k = json!(key)
        ));
    };
    for i in 0..docs {
        let me = format!("doc:{}", path(i));
        for _ in 0..r.n(5) {
            let d = format!("concept:c{}", r.n(concepts));
            edge(me.clone(), d, "about", &mut s);
        }
        if !slots.is_empty() {
            let many = if i == 1 { 70 } else { r.n(5) };
            for _ in 0..many {
                let (su, pr) = &slots[r.n(slots.len())];
                edge(me.clone(), format!("claim:{su}:{pr}"), "claims", &mut s);
            }
        }
        if r.n(6) == 0 {
            edge(
                me.clone(),
                format!("doc:{}", path(r.n(docs))),
                "supersedes",
                &mut s,
            );
        }
        if r.n(8) == 0 {
            edge(
                me.clone(),
                format!("doc:{}", path(r.n(docs))),
                "mentions",
                &mut s,
            );
        }
        if r.n(4) == 0 {
            edge(
                me.clone(),
                format!("project:{}", r.n(3)),
                "in_project",
                &mut s,
            );
        }
    }
    for i in 0..sessions {
        for _ in 0..r.n(8) {
            let k = r.pick(&["used", "contested", "handed"]);
            edge(
                format!("session:s{i}"),
                format!("doc:{}", path(r.n(docs))),
                k,
                &mut s,
            );
        }
    }
    send(&c, &s).await;
    println!("seeded state={state} docs={docs} claims={claims}");
}

fn sorted<V: std::fmt::Debug>(m: HashMap<String, V>) -> String {
    let b: BTreeMap<String, V> = m.into_iter().collect();
    format!("{b:?}")
}

fn regs(m: HashMap<String, drudge::store::RegisterRows>) -> String {
    let b: BTreeMap<String, (i64, String)> = m
        .into_iter()
        .map(|(k, v)| (k, (v.total_matching, format!("{:?}", v.rows))))
        .collect();
    format!("{b:?}")
}

async fn query(ns: &str, seed: u64, state: usize) -> String {
    let c = client_at(ns);
    let routed = Store::open(&env("BORING_TEST_DATABASE_URL"), DIM)
        .await
        .unwrap()
        .with_vector_route(VectorRoute::Surreal(client_at(ns)));
    let mut r = Rng(seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1);
    let docs = [0, 1, 40, 70, 700, 1100][state % 6];
    let mut out = String::new();
    let excl: [Vec<String>; 3] = [
        vec![],
        vec!["company".into()],
        vec!["company".into(), "personal".into()],
    ];
    let kind_sets: [Option<Vec<String>>; 6] = [
        None,
        Some(vec!["decision".into()]),
        Some(vec!["risk".into(), "assumption".into(), "blocked".into()]),
        Some(vec!["next".into(), "blocked".into()]),
        Some(vec!["fact".into()]),
        Some(vec![]),
    ];
    for (ei, ex) in excl.iter().enumerate().take(2) {
        for (ki, kinds) in kind_sets.iter().enumerate() {
            for project in [None, Some("p"), Some("nope")] {
                for k in [0i64, 1, 8, 32, 33, 64, 65, 5000] {
                    let ask = RegisterAsk {
                        k,
                        project,
                        kinds: kinds.as_deref(),
                        exclude_origins: ex,
                    };
                    let a = c.register_rows(&ask).await.expect("register");
                    writeln!(
                        out,
                        "register e{ei} k{ki} {project:?} {k}: {} {:?}",
                        a.total_matching, a.rows
                    )
                    .unwrap();
                    for days in [0i64, 7] {
                        let b = c.stalled_register_rows(&ask, days).await.expect("stalled");
                        writeln!(
                            out,
                            "stalled e{ei} k{ki} {project:?} {k} {days}: {} {:?}",
                            b.total_matching, b.rows
                        )
                        .unwrap();
                    }
                }
            }
        }
    }
    writeln!(out, "rules: {:?}", c.rule_rows().await.expect("rules")).unwrap();
    let mut subjects: Vec<String> = vec![
        "a".into(),
        "a:b".into(),
        "north".into(),
        "한글 \"주제\" \\x".into(),
        "none".into(),
    ];
    subjects.extend((0..30).map(|i| format!("s{i}")));
    for su in &subjects {
        for preds in [
            vec![],
            vec!["goal".to_string(), "check".to_string()],
            PREDS.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
        ] {
            let v = c
                .north_star_claims(su, &preds, &excl[1])
                .await
                .expect("north");
            writeln!(out, "north {su} {}: {v:?}", preds.len()).unwrap();
        }
    }
    let sizes = [0usize, 1, 2, 31, 32, 33, 63, 64, 65, 160, 501, 1100];
    for size in sizes {
        let size = size.min(docs + 3);
        let mut paths: Vec<String> = (0..size).map(path).collect();
        for (variant, list) in [
            ("plain", paths.clone()),
            ("twice", paths.iter().chain(&paths).cloned().collect()),
            ("shuffled", {
                for i in (1..paths.len()).rev() {
                    paths.swap(i, r.n(i + 1));
                }
                paths.clone()
            }),
        ] {
            let what = format!("{size} {variant}");
            let asked: Vec<(String, String)> = list
                .iter()
                .map(|p| (format!("doc:{p}"), p.clone()))
                .collect();
            for per in [0i64, 1, 8, 100] {
                writeln!(
                    out,
                    "declared {what} {per}: {}",
                    regs(c.declared_claims(&asked, per).await.expect("declared"))
                )
                .unwrap();
            }
            writeln!(
                out,
                "superseded {what}: {}",
                sorted(c.superseded_by(&list).await.expect("sup"))
            )
            .unwrap();
            writeln!(
                out,
                "concepts {what}: {}",
                sorted(c.concepts_of(&list).await.expect("concepts"))
            )
            .unwrap();
            writeln!(
                out,
                "rank {what}: {}",
                sorted(c.rank_facts(&list).await.expect("rank"))
            )
            .unwrap();
            let pj: BTreeSet<String> = c
                .docs_in_projects_of(&list)
                .await
                .expect("proj")
                .into_iter()
                .collect();
            writeln!(out, "projects {what}: {pj:?}").unwrap();
            writeln!(
                out,
                "reach {what}: {:?}",
                c.shared_reach(&list, &HashMap::new()).await.expect("reach")
            )
            .unwrap();
        }
    }
    for max in [0usize, 1, 32, 33, 2000] {
        for since in [-1i64, 0, 5, docs as i64 - 34] {
            match c.changed_docs(since, max).await.expect("changed") {
                ChangedDocs::TooMany => writeln!(out, "changed {since} {max}: toomany").unwrap(),
                ChangedDocs::Within(mut p) => {
                    p.sort();
                    writeln!(out, "changed {since} {max}: {p:?}").unwrap();
                }
            }
        }
    }
    for i in 0..docs.min(50) {
        let p = path(i);
        writeln!(
            out,
            "related {p}: {:?} {:?}",
            c.related_docs(&p, 100).await.expect("rel"),
            c.related_docs_scored(&p, 7).await.expect("rels")
        )
        .unwrap();
        writeln!(
            out,
            "ground {p}: {:?}",
            c.related_by_shared_ground(&p, 40, 1)
                .await
                .map(|v| format!("{v:?}"))
                .expect("ground")
        )
        .unwrap();
        writeln!(
            out,
            "neigh {p}: {:?}",
            c.neighbor_labels(&format!("{p}#0"), &["about", "claims", "supersedes"])
                .await
                .expect("n")
        )
        .unwrap();
        writeln!(
            out,
            "mention {p}: {:?}",
            c.mention_targets(&p).await.expect("m")
        )
        .unwrap();
    }
    for days in [1i64, 7, 30, 100] {
        let v = c.reused_recently(days, 100).await.expect("reused");
        let v: Vec<(String, i64, i64)> = v
            .into_iter()
            .map(|(d, a, b)| (d.source_path, a, b))
            .collect();
        writeln!(out, "reused {days}: {v:?}").unwrap();
    }
    for days in [0i64, 7, 30] {
        for project in [None, Some("p"), Some("q")] {
            let v = routed
                .recurrences(days, project, 100000)
                .await
                .expect("rec");
            writeln!(out, "recur {days} {project:?} n={}: {v:?}", v.len()).unwrap();
        }
    }
    let hidden = vec!["company".to_string()];
    for size in [0usize, 1, 2, 31, 32, 33, 63, 64, 65, 160, 501, 1100] {
        let size = size.min(docs + 3);
        let list: Vec<String> = (0..size).map(path).collect();
        let v = routed
            .entity_about_pairs(&list, &hidden)
            .await
            .expect("pairs");
        let set: BTreeSet<&(String, String)> = v.iter().collect();
        writeln!(out, "pairs-set {size}: {} {set:?}", v.len()).unwrap();
        writeln!(out, "pairs-order {size}: {v:?}").unwrap();
        let v = c
            .recent_docs(size as i64, &hidden, None, None)
            .await
            .expect("recent");
        let v: Vec<String> = v.into_iter().map(|d| format!("{d:?}")).collect();
        writeln!(out, "recent-docs {size}: {v:?}").unwrap();
    }
    for i in 0..docs.min(20) {
        for size in [1i64, 32, 33, 64, 65, 500] {
            let v = c
                .related_doc_content(&path(i), size)
                .await
                .expect("content");
            let v: Vec<String> = v.into_iter().map(|d| format!("{d:?}")).collect();
            writeln!(out, "doc-content {i} {size}: {v:?}").unwrap();
        }
    }
    for su in &subjects {
        let v = c.claim_source_rows(su).await.expect("source");
        writeln!(out, "source-rows {su}: {v:?}").unwrap();
    }
    for p in PREDS {
        let v = c.claim_source_list_rows(p).await.expect("list");
        writeln!(out, "source-list {p}: {v:?}").unwrap();
    }
    let mut asks: Vec<Ask> = (0..12).map(|i| Ask::Find(format!("c{i}"))).collect();
    asks.push(Ask::Find("c".into()));
    asks.extend((0..docs.min(12)).map(|i| Ask::Propose(path(i))));
    for ask in &asks {
        for ex in [&excl[0], &hidden] {
            let v = entity::answer(&routed, ask, 40, ex)
                .await
                .map(|v| v.to_string())
                .unwrap_or_else(|e| format!("error {e:?}"));
            writeln!(out, "entity {ask:?} {}: {v}", ex.len()).unwrap();
        }
    }
    out
}

#[tokio::test]
#[ignore]
async fn v648_diff() {
    let Ok(mode) = std::env::var("V648_MODE") else {
        return;
    };
    let from: usize = env("V648_FROM").parse().unwrap();
    let to: usize = env("V648_TO").parse().unwrap();
    for i in from..to {
        let ns = format!("v648_{i}");
        let s = 1000 + i as u64;
        if mode == "catchup" {
            let store = Store::open(&env("BORING_TEST_DATABASE_URL"), DIM)
                .await
                .unwrap();
            client_at(&ns).catch_up(&store).await.expect("catch_up");
        } else if mode == "seed" {
            seed(&ns, s, i).await;
        } else {
            let out = query(&ns, s, i).await;
            std::fs::write(
                format!("{}/{}_{i}.txt", env("V648_OUT"), env("V648_TAG")),
                &out,
            )
            .unwrap();
            println!("state={i} lines={}", out.lines().count());
        }
    }
}
