//! C-ONTO1-METRICS1: `scripts/lib/graph-onto.sql` (doctor's graph yardsticks 1..4) run for real on
//! pg, against a small fixed graph. doctor's own shell suite answers that query with a fake docker,
//! so only this test can see the SQL die (`relation "ab" does not exist`, a `tool:*` tag leaking in).
//!
//! The query reads unqualified `document` / `edge` / `event_log`, so the fixture lives in a scratch
//! schema of its own (copies of the real tables, `search_path` pointed at it) and the shared test
//! database is left alone. Needs a throwaway pgvector:
//!   BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!   cargo test --test graph_onto_sql
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::used_underscore_binding
)]

use std::fmt::Write as _;
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use drudge::store::Store;
use tokio_postgres::{NoTls, SimpleQueryMessage};

const SQL: &str = include_str!("../../scripts/lib/graph-onto.sql");
const AWK: &str = "../scripts/lib/graph-components.awk";
const DIM: usize = 1024;

fn dsn() -> String {
    std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL")
}

/// Run the query file as one simple-query batch (begin … commit) and keep the answer rows. A
/// failure comes back as a value, so the caller drops the scratch schema before it panics.
async fn answer(db: &tokio_postgres::Client, sql: &str) -> Result<Vec<String>, String> {
    let messages = db
        .simple_query(sql)
        .await
        .map_err(|e| format!("graph-onto.sql must run on pg: {e}"))?;
    Ok(messages
        .into_iter()
        .filter_map(|m| match m {
            SimpleQueryMessage::Row(r) => r.get(0).map(str::to_owned),
            _ => None,
        })
        .collect())
}

/// Note ids are wiki paths; `doc:` + path is the edge `src`, as the ingest writes it.
fn note(n: u32) -> String {
    format!("/vault/wiki/wiki-{n:011}.md")
}

#[tokio::test]
async fn the_query_counts_a_fixed_graph() {
    // Creates the real tables once; the scratch schema below copies their shape.
    Store::open(&dsn(), DIM).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn(), NoTls)
        .await
        .expect("connect");
    tokio::spawn(conn);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let schema = format!("graph_onto_{nanos}");
    let mut setup = format!("CREATE SCHEMA {schema};");
    for table in ["document", "edge", "event_log"] {
        write!(
            setup,
            "CREATE TABLE {schema}.{table} (LIKE public.{table} INCLUDING DEFAULTS);"
        )
        .unwrap();
    }
    write!(setup, "SET search_path TO {schema};").unwrap();

    // Notes 1..6 are wiki notes; the 7th document is no note. Concepts: x(1,2) y(2,3) z(4,5) w(5).
    // Components over notes: {1,2,3}, {4,5}, {6} → largest 3 of 6. Note 6 has no concept — only a
    // tool tag, which must not count. Tool tags also touch notes 1 and 4: if they counted, the two
    // components would join (largest 5) and note 6 would have a concept.
    let mut data = String::new();
    for n in 1..=6 {
        write!(
            data,
            "INSERT INTO document (source_path) VALUES ('{}');",
            note(n)
        )
        .unwrap();
    }
    data.push_str("INSERT INTO document (source_path) VALUES ('/vault/other/not-a-note.md');");
    let edges = [
        (1, "about", "concept:x"),
        (2, "about", "concept:x"),
        (2, "about", "concept:y"),
        (3, "about", "concept:y"),
        (4, "about", "concept:z"),
        (5, "about", "concept:z"),
        (5, "about", "concept:w"),
        (1, "about", "tool:rust"),
        (4, "about", "tool:rust"),
        (6, "about", "tool:rust"),
        // another edge kind to a concept: not an `about`, so it joins nothing and adds no note
        (3, "mentions", "concept:w"),
    ];
    for (n, kind, dst) in edges {
        write!(
            data,
            "INSERT INTO edge (src, dst, kind) VALUES ('doc:{}', '{dst}', '{kind}');",
            note(n)
        )
        .unwrap();
    }
    // A document that is no note also names concept x: it is outside the graph.
    data.push_str(
        "INSERT INTO edge (src, dst, kind) VALUES ('doc:/vault/other/not-a-note.md', 'concept:x', 'about');",
    );
    // Events. Approvals count from the first concept_merged on: the drop at 09:00 is older than it.
    let events = [
        (
            "repair_reviewed",
            r#"{"kind":"concept","choice":"drop"}"#,
            "09:00",
        ), // before: not counted
        ("concept_merged", r#"{"judge":"owner"}"#, "10:00"),
        ("concept_merged", r#"{"judge":"owner"}"#, "11:00"),
        ("concept_merged", r#"{"judge":"script"}"#, "11:30"), // not the owner
        (
            "repair_reviewed",
            r#"{"kind":"concept","choice":"drop"}"#,
            "12:00",
        ),
        (
            "repair_reviewed",
            r#"{"kind":"concept","choice":"drop"}"#,
            "13:00",
        ),
        (
            "repair_reviewed",
            r#"{"kind":"concept","choice":"defer"}"#,
            "13:30",
        ), // a hold
        (
            "repair_reviewed",
            r#"{"kind":"subject","choice":"drop"}"#,
            "14:00",
        ), // another lane
    ];
    for (name, attrs, at) in events {
        write!(
            data,
            "INSERT INTO event_log (event_name, attributes, observed_at) \
             VALUES ('{name}', '{attrs}'::jsonb, '2026-12-20 {at}+00');"
        )
        .unwrap();
    }

    // Setup, fixture and query all answer before anything is asserted, and the scratch schema is
    // dropped whichever way they went: a failing query no longer leaves `graph_onto_*` behind.
    let run = async {
        db.batch_execute(&setup)
            .await
            .map_err(|e| format!("scratch schema: {e}"))?;
        db.batch_execute(&data)
            .await
            .map_err(|e| format!("fixture: {e}"))?;
        answer(&db, SQL).await
    }
    .await;
    let dropped = db
        .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE;"))
        .await;
    let rows = run.expect("graph-onto.sql on the fixed graph");

    // S|notes|no_concept|concepts|single|approved|declined
    assert_eq!(
        rows.first().map(String::as_str),
        Some("S|6|1|4|1|2|2"),
        "rows: {rows:?}"
    );
    let edge_lines: Vec<&str> = rows.iter().skip(1).map(String::as_str).collect();
    assert_eq!(
        edge_lines.len(),
        7,
        "the seven about→concept edges of wiki notes: {rows:?}"
    );
    assert!(
        edge_lines
            .iter()
            .all(|l| l.starts_with("E|doc:/vault/wiki/"))
    );

    // The component counter reads the same answer: {1,2,3} is the largest.
    let mut awk = Command::new("awk")
        .args(["-f", AWK])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("awk");
    awk.stdin
        .take()
        .unwrap()
        .write_all(rows.join("\n").as_bytes())
        .unwrap();
    let out = awk.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "3");

    dropped.expect("drop scratch schema");
}
