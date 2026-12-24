#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, SystemTime};

use drudge::config::SurrealConfig;
use drudge::frontmatter::FrontMatter;
use drudge::store::{ChangedDocs, Store, SurrealClient, VectorRoute};
use drudge::vector::VectorIndex;
use serde_json::{Value, json};
use tokio_postgres::NoTls;

const DIM: usize = 1024;
const SIZES: [usize; 4] = [0, 1, 32, 33];

fn env(name: &str) -> String {
    std::env::var(name).expect(name)
}

fn client_at(namespace: &str) -> SurrealClient {
    let config: SurrealConfig = serde_json::from_value(json!({
        "url": env("BORING_TEST_SURREAL_URL"), "namespace": namespace, "database": "batches"
    }))
    .unwrap();
    SurrealClient::new(config.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap()
}

async fn empty_copy(namespace: &str) -> SurrealClient {
    let client = client_at(namespace);
    let store = Store::open(&env("BORING_TEST_DATABASE_URL"), DIM)
        .await
        .expect("open store");
    client.fill_from(&store).await.expect("fill");
    client
        .run("DELETE document; DELETE chunk; DELETE edge; DELETE node;")
        .await
        .expect("empty the copy");
    client
}

fn path(i: usize) -> String {
    format!("/vault/wiki/b{i:03}.md")
}

fn doc(i: usize) -> String {
    format!("doc:{}", path(i))
}

fn unit(axis: usize) -> Vec<f32> {
    let mut v = vec![0.0; DIM];
    v[axis % DIM] = 1.0;
    v
}

fn apart(i: usize) -> Vec<f32> {
    let mut v = vec![0.0; DIM];
    v[i % 400] = 2048.0;
    v[500 + i / 400] = f32::from(u16::try_from(i + 1).unwrap());
    v
}

async fn put_edge(client: &SurrealClient, src: &str, dst: &str, kind: &str) {
    let key = json!(format!("{src}|{dst}|{kind}"));
    client
        .run(&format!(
            "UPSERT type::record('edge', {key}) CONTENT {{cid: {key}, src: {}, dst: {}, kind: {}}};",
            json!(src),
            json!(dst),
            json!(kind)
        ))
        .await
        .expect("seed edge");
}

async fn seed(client: &SurrealClient) {
    for i in 0..34 {
        let p = json!(path(i));
        let project = if i % 2 == 0 { "even" } else { "odd" };
        client
            .run(&format!(
                "UPSERT type::record('document', {p}) CONTENT {{cid: {p}, source_path: {p}, \
                 origin: 'personal', project: '{project}', kind: 'note', tags: [], sha: 's', \
                 extracted_sha: '', updated_us: 1, author: 'unknown', ingested_us: {i}}};"
            ))
            .await
            .expect("seed document");
        let c = json!(format!("{}#0", path(i)));
        client
            .run(&format!(
                "UPSERT type::record('chunk', {c}) CONTENT {{cid: {c}, source_path: {p}, \
                 project: '{project}', doc_updated_us: 1, content: 'c', origin: 'personal', \
                 embedding: {}}};",
                json!(unit(i))
            ))
            .await
            .expect("seed chunk");
        for concept in ["concept:z", "concept:a"] {
            put_edge(client, &doc(i), concept, "about").await;
        }
        put_edge(client, &doc((i + 1) % 34), &doc(i), "supersedes").await;
        put_edge(client, &doc((i + 2) % 34), &doc(i), "supersedes").await;
    }
    for concept in ["a", "z"] {
        client
            .run(&format!(
                "UPSERT type::record('node', 'concept:{concept}') CONTENT \
                 {{cid: 'concept:{concept}', kind: 'concept', label: '{concept}'}};"
            ))
            .await
            .expect("seed node");
    }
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

fn bare(node: &str) -> String {
    node.strip_prefix("doc:").unwrap_or(node).to_owned()
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal"]
async fn batched_reads_past_the_index_batch_walk_no_table() {
    let client = empty_copy("batch_read_plans").await;
    let values: Vec<String> = (0..801).map(path).collect();
    let plans = client
        .explain_batched_reads(&values)
        .await
        .expect("explain");
    let mut faults = BTreeMap::new();
    for (what, plan) in &plans {
        let index = match *what {
            "edges by src" | "edge pairs by src" | "about pairs" => "edge_src",
            "edges by dst" | "edge pairs by dst" => "edge_dst",
            "changed chunks" if plan.contains("IndexCountScan") => "IndexCountScan",
            "changed chunks" | "chunk contents" => "chunk_source_path",
            "changed projects" | "documents by path" | "authors" => "document_source_path",
            "claim priors" => "claim_row_slot",
            _ => continue,
        };
        if plan.contains("TableScan") || plan.contains("DynamicScan") || !plan.contains(index) {
            let shown: String = plan.chars().take(300).collect();
            faults.insert(*what, format!("not read off {index}: {shown}"));
        }
    }
    let scans = plans
        .iter()
        .filter(|(what, plan)| {
            *what == "recurrences" && (plan.contains("TableScan") || plan.contains("DynamicScan"))
        })
        .count();
    if scans > 1 {
        faults.insert(
            "recurrences",
            format!("801 claims scan a table {scans} times"),
        );
    }
    assert!(faults.is_empty(), "{faults:#?}");
    let control = client
        .run(&format!(
            "SELECT src FROM edge WHERE src IN {} EXPLAIN;",
            json!(values[..33])
        ))
        .await
        .expect("control");
    assert!(
        control[0].to_string().contains("TableScan"),
        "{}",
        control[0]
    );
    let control = client
        .run(&format!(
            "SELECT count() AS n FROM chunk WHERE source_path IN {} GROUP ALL EXPLAIN;",
            json!(values[..33])
        ))
        .await
        .expect("count control");
    assert!(
        control[0].to_string().contains("TableScan"),
        "{}",
        control[0]
    );
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal"]
async fn batched_reads_answer_what_one_list_did() {
    let client = empty_copy("batch_read_values").await;
    seed(&client).await;
    for size in SIZES {
        let once: Vec<String> = (0..size).map(path).collect();
        let twice: Vec<String> = once.iter().chain(&once).cloned().collect();
        for paths in [&once, &twice] {
            let what = format!("{} paths", paths.len());
            let docs: Vec<String> = paths.iter().map(|p| format!("doc:{p}")).collect();
            let docs = json!(docs);

            let mut want: HashMap<String, Vec<String>> = HashMap::new();
            for e in rows(
                &client,
                &format!(
                    "SELECT src, dst, kind, cid FROM edge WHERE dst IN {docs} AND (kind = 'supersedes') ORDER BY cid;"
                ),
            )
            .await
            {
                want.entry(bare(&s(&e, "dst")))
                    .or_default()
                    .push(bare(&s(&e, "src")));
            }
            let got = client.superseded_by(paths).await.expect("superseded_by");
            assert_eq!(got.len(), size, "superseded_by {what}");
            assert_eq!(got, want, "superseded_by {what}");

            let concepts = client.concepts_of(paths).await.expect("concepts_of");
            assert_eq!(concepts.len(), size, "concepts_of {what}");
            assert!(
                concepts.values().all(|labels| labels == &["a", "z"]),
                "concepts_of {what}: {concepts:?}"
            );

            let projects: BTreeSet<String> = rows(
                &client,
                &format!(
                    "SELECT project FROM document WHERE source_path IN {};",
                    json!(paths)
                ),
            )
            .await
            .iter()
            .map(|r| s(r, "project"))
            .collect();
            let want: BTreeSet<String> = rows(
                &client,
                &format!(
                    "SELECT source_path FROM document WHERE project IN {};",
                    json!(projects)
                ),
            )
            .await
            .iter()
            .map(|r| s(r, "source_path"))
            .collect();
            let got = client.docs_in_projects_of(paths).await.expect("projects");
            assert_eq!(got.len(), want.len(), "docs_in_projects_of {what}");
            assert_eq!(
                got.into_iter().collect::<BTreeSet<_>>(),
                want,
                "docs_in_projects_of {what}"
            );

            let reached = client
                .shared_reach(paths, &HashMap::new())
                .await
                .expect("shared_reach");
            let want: BTreeSet<String> = match size {
                0 => BTreeSet::new(),
                1 => (1..34).map(path).collect(),
                _ => (0..34).map(path).collect(),
            };
            assert_eq!(reached, want, "shared_reach {what}");
        }
    }
    for size in SIZES {
        let since = i64::try_from(34 - size).unwrap() - 1;
        let want: BTreeSet<String> = (34 - size..34).map(path).collect();
        for (max, over) in [(size, false), (size.saturating_sub(1), size > 0)] {
            match client.changed_docs(since, max).await.expect("changed_docs") {
                ChangedDocs::TooMany => assert!(over, "size={size} max={max}"),
                ChangedDocs::Within(paths) => {
                    assert!(!over, "size={size} max={max}");
                    assert_eq!(paths.into_iter().collect::<BTreeSet<_>>(), want);
                }
            }
        }
    }
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal"]
async fn recurrences_past_a_page_equal_pg() {
    let dsn = env("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
    tokio::spawn(conn);
    db.batch_execute(
        "DELETE FROM claim; DELETE FROM edge; DELETE FROM node; DELETE FROM document;",
    )
    .await
    .unwrap();
    let project = "batch-recurrences";
    let now = SystemTime::now();
    let notes: Vec<String> = (0..3).map(path).collect();
    for note in &notes {
        let front = FrontMatter {
            origin: "personal".to_owned(),
            project: project.to_owned(),
            kind: "note".to_owned(),
            source_path: note.clone(),
            ..Default::default()
        };
        pg.upsert_document(&front, "sha", now).await.unwrap();
    }
    let mut made = 0_usize;
    for size in [0, 1, 33, 400, 401, 801] {
        for i in made..size {
            let note = i / 400;
            let age = Duration::from_hours(24 * (40 - 10 * u64::try_from(note).unwrap()))
                + Duration::from_mins(u64::try_from(i).unwrap());
            pg.upsert_claim(
                &format!("subject-{i:04}"),
                "observed",
                &format!("a long enough value for the recurring claim {i:04}"),
                &notes[note],
                now - age,
                &apart(i),
                if i % 2 == 0 { "risk" } else { "blocked" },
                "certain",
            )
            .await
            .unwrap();
        }
        made = size;
        let client = client_at(&format!("batch_recurrences_{size}"));
        client.fill_from(&pg).await.expect("fill");
        let routed = Store::open(&dsn, DIM)
            .await
            .unwrap()
            .with_vector_route(VectorRoute::Surreal(client));
        let a = pg.recurrences(60, Some(project), 1000).await.unwrap();
        let b = routed.recurrences(60, Some(project), 1000).await.unwrap();
        assert_eq!(a.len(), size.saturating_sub(400), "size={size}: oracle");
        let distances: BTreeSet<u32> = a.iter().map(|r| r.distance.to_bits()).collect();
        assert_eq!(distances.len(), a.len(), "size={size}: tied distances");
        assert_eq!(format!("{a:?}"), format!("{b:?}"), "size={size}");
    }
}

const WIDE: [usize; 4] = [32, 33, 64, 65];

async fn seed_wide(client: &SurrealClient) {
    for i in 0..70 {
        let p = json!(path(i));
        let origin = if i == 7 { "hidden" } else { "personal" };
        client
            .run(&format!(
                "UPSERT type::record('document', {p}) CONTENT {{cid: {p}, source_path: {p}, \
                 origin: '{origin}', project: 'wide', kind: 'note', tags: ['t{i}'], sha: 's', \
                 extracted_sha: '', updated_us: {}, author: '{}', ingested_us: {i}}};",
                i / 3,
                if i % 2 == 0 { "owner" } else { "agent" }
            ))
            .await
            .expect("seed document");
        for idx in [1, 0] {
            let c = json!(format!("{}#{idx}", path(i)));
            client
                .run(&format!(
                    "UPSERT type::record('chunk', {c}) CONTENT {{cid: {c}, source_path: {p}, \
                     project: 'wide', doc_updated_us: 1, content: 'b{i}-{idx}', \
                     origin: '{origin}', embedding: {}}};",
                    json!(unit(i))
                ))
                .await
                .expect("seed chunk");
        }
        for concept in ["concept:z", "concept:a"] {
            put_edge(client, &doc(i), concept, "about").await;
        }
    }
    for concept in ["a", "z"] {
        client
            .run(&format!(
                "UPSERT type::record('node', 'concept:{concept}') CONTENT \
                 {{cid: 'concept:{concept}', kind: 'concept', label: '{concept}'}};"
            ))
            .await
            .expect("seed node");
    }
    for size in WIDE {
        for i in 0..size {
            let key = json!(format!("w{size}-{i}"));
            client
                .run(&format!(
                    "UPSERT type::record('claim_row', {key}) CONTENT {{cid: {key}, \
                     subject: 'w{size}', predicate: 'p{i}', value: 'v{i}', source_path: {}, \
                     valid_from_us: {i}, kind: 'fact', confidence: 'certain', era: 'e'}};",
                    json!(path(i.min(size - 2)))
                ))
                .await
                .expect("seed claim");
        }
    }
}

async fn joined(client: &SurrealClient, paths: &[String]) -> HashMap<String, String> {
    let mut chunks = rows(
        client,
        &format!(
            "SELECT source_path, cid, content FROM chunk WHERE source_path IN {};",
            json!(paths)
        ),
    )
    .await;
    chunks.sort_by_key(|c| s(c, "cid"));
    let mut bodies: HashMap<String, Vec<String>> = HashMap::new();
    for c in chunks {
        bodies
            .entry(s(&c, "source_path"))
            .or_default()
            .push(s(&c, "content"));
    }
    bodies
        .into_iter()
        .map(|(p, parts)| (p, parts.join("\n")))
        .collect()
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal"]
async fn document_reads_answer_what_one_list_did() {
    let client = empty_copy("batch_read_documents").await;
    seed_wide(&client).await;
    let routed = Store::open(&env("BORING_TEST_DATABASE_URL"), DIM)
        .await
        .expect("open store")
        .with_vector_route(VectorRoute::Surreal(client.clone()));
    let hidden = vec!["hidden".to_owned()];
    for size in WIDE {
        let limit = i64::try_from(size).unwrap();
        let listed = rows(
            &client,
            "SELECT source_path, updated_us FROM document WHERE origin != 'hidden' \
             ORDER BY updated_us DESC, source_path ASC;",
        )
        .await;
        let want: Vec<String> = listed
            .iter()
            .take(size)
            .map(|d| s(d, "source_path"))
            .collect();
        let bodies = joined(&client, &want).await;
        let got = client
            .recent_docs(limit, &hidden, None, None)
            .await
            .expect("recent_docs");
        assert_eq!(
            got.iter().map(|d| &d.source_path).collect::<Vec<_>>(),
            want.iter().collect::<Vec<_>>(),
            "recent_docs {size}"
        );
        for d in got {
            assert_eq!(d.content, bodies[&d.source_path], "recent_docs {size}");
        }

        let want: Vec<String> = (1..=size).map(path).collect();
        let bodies = joined(&client, &want).await;
        let got = client
            .related_doc_content(&path(0), limit)
            .await
            .expect("related_doc_content");
        assert_eq!(
            got.iter().map(|d| &d.source_path).collect::<Vec<_>>(),
            want.iter().collect::<Vec<_>>(),
            "related {size}"
        );
        for d in got {
            assert_eq!(d.content, bodies[&d.source_path], "related {size}");
            assert_eq!(d.project, "wide", "related {size}");
        }

        let got = client
            .claim_source_rows(&format!("w{size}"))
            .await
            .expect("claim_source_rows");
        assert_eq!(got.len(), size, "claim_source_rows {size}");
        let authors: HashMap<String, String> = rows(
            &client,
            &format!(
                "SELECT source_path, author FROM document WHERE source_path IN {};",
                json!(got.iter().map(|r| &r.source_path).collect::<Vec<_>>())
            ),
        )
        .await
        .iter()
        .map(|a| (s(a, "source_path"), s(a, "author")))
        .collect();
        for (n, r) in got.iter().enumerate() {
            assert_eq!(r.value, format!("v{}", size - 1 - n), "claim order {size}");
            assert_eq!(r.author, authors[&r.source_path], "claim author {size}");
        }

        let once: Vec<String> = (0..size).map(path).collect();
        let twice: Vec<String> = once.iter().chain(&once).cloned().collect();
        let srcs: Vec<String> = once.iter().map(|p| format!("doc:{p}")).collect();
        let want: Vec<(String, String)> = rows(
            &client,
            &format!(
                "SELECT src, dst, cid FROM edge WHERE kind = 'about' AND src IN {} ORDER BY cid;",
                json!(srcs)
            ),
        )
        .await
        .iter()
        .map(|e| (bare(&s(e, "src")), s(e, "dst")))
        .filter(|(p, _)| *p != path(7))
        .collect();
        for paths in [&once, &twice] {
            let got = routed
                .entity_about_pairs(paths, &hidden)
                .await
                .expect("entity_about_pairs");
            assert_eq!(got, want, "about pairs {}", paths.len());
        }
    }
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal"]
async fn recurrences_leave_out_sealed_claims() {
    let dsn = env("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
    tokio::spawn(conn);
    db.batch_execute("TRUNCATE claim, edge, node, document CASCADE;")
        .await
        .unwrap();
    let project = "sealed-recurrences";
    let now = SystemTime::now();
    for (i, subject, days) in [(0, "newer", 10), (400, "open", 30), (800, "sealed", 40)] {
        let note = format!("/vault/wiki/{subject}.md");
        let front = FrontMatter {
            origin: "personal".to_owned(),
            project: project.to_owned(),
            kind: "note".to_owned(),
            source_path: note.clone(),
            ..Default::default()
        };
        pg.upsert_document(&front, "sha", now).await.unwrap();
        pg.upsert_claim(
            subject,
            "observed",
            &format!("a long enough value for the recurring claim {subject}"),
            &note,
            now - Duration::from_hours(24 * days),
            &apart(i),
            "risk",
            "certain",
        )
        .await
        .unwrap();
    }
    let client = client_at("sealed_recurrences");
    client.fill_from(&pg).await.expect("fill");
    db.execute(
        "UPDATE claim SET superseded_at = now() WHERE subject = 'sealed'",
        &[],
    )
    .await
    .unwrap();
    client
        .run("UPDATE claim_row SET superseded_us = 1 WHERE subject = 'sealed';")
        .await
        .expect("seal the claim_row copy and leave the vector row");
    let still = rows(&client, "SELECT cid FROM claim WHERE subject = 'sealed';").await;
    assert_eq!(still.len(), 1, "the vector row is still there");
    let routed = Store::open(&dsn, DIM)
        .await
        .unwrap()
        .with_vector_route(VectorRoute::Surreal(client));
    let a = pg.recurrences(60, Some(project), 1000).await.unwrap();
    let b = routed.recurrences(60, Some(project), 1000).await.unwrap();
    assert_eq!((a.len(), a[0].older.len()), (1, 1), "oracle");
    assert_eq!(format!("{a:?}"), format!("{b:?}"));
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal"]
async fn claim_priors_past_the_index_batch_equal_pg() {
    let dsn = env("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
    tokio::spawn(conn);
    db.batch_execute("TRUNCATE claim, edge, node, document CASCADE;")
        .await
        .unwrap();
    let now = SystemTime::now();
    let sizes = [0_usize, 1, 32, 33, 64, 65];
    let note = |age: &str, size: usize| format!("/vault/wiki/prior-{age}-{size}.md");
    for size in sizes {
        for (age, days) in [("oldest", 30), ("old", 20), ("new", 10)] {
            let path = note(age, size);
            let front = FrontMatter {
                origin: "personal".to_owned(),
                project: "priors".to_owned(),
                kind: "note".to_owned(),
                source_path: path.clone(),
                ..Default::default()
            };
            pg.upsert_document(&front, "sha", now).await.unwrap();
            for i in 0..size {
                if age != "new" && i % 3 == 0 {
                    continue;
                }
                let minutes = Duration::from_mins(u64::try_from(i).unwrap());
                pg.upsert_claim(
                    &format!("prior-{size}-{i:03}"),
                    "state",
                    &format!("the {age} value of claim {i:03}"),
                    &path,
                    now - Duration::from_hours(24 * days) - minutes,
                    &unit(i),
                    "fact",
                    "certain",
                )
                .await
                .unwrap();
            }
        }
    }
    db.batch_execute(
        "UPDATE claim SET superseded_at = valid_from + interval '1 day';
         UPDATE claim SET superseded_at = NULL WHERE source_path LIKE '/vault/wiki/prior-new-%';",
    )
    .await
    .unwrap();
    let client = client_at("batch_claim_priors");
    client.fill_from(&pg).await.expect("fill");
    let routed = Store::open(&dsn, DIM)
        .await
        .unwrap()
        .with_vector_route(VectorRoute::Surreal(client));
    for size in sizes {
        let path = note("new", size);
        let a = pg.claim_priors(&path).await.unwrap();
        let b = routed.claim_priors(&path).await.unwrap();
        let priors = a
            .iter()
            .filter(|p| format!("{p:?}").contains("the old value"))
            .count();
        assert_eq!(
            (a.len(), priors),
            (size, size - size.div_ceil(3)),
            "size={size}: oracle"
        );
        assert_eq!(format!("{a:?}"), format!("{b:?}"), "size={size}");
    }
}
