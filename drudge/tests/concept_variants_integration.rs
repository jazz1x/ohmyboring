//! C-ENTITY3-RS: concept-name variant candidates. One scratch pg is seeded, copied into a scratch
//! Surreal, and both routes are asked for the groups; each route then merges and reverts on a
//! temp vault, and the notes must come back byte for byte.
//!
//! Needs a throwaway pgvector and a throwaway SurrealDB (never the live ones). Run:
//!   BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!   BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \
//!   cargo test --test concept_variants_integration -- --ignored --nocapture --test-threads=1
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use drudge::concept_variants::{
    find_group, merge_files, notes_to_rewrite, read_groups, revert_files,
};
use drudge::config::SurrealConfig;
use drudge::frontmatter::FrontMatter;
use drudge::store::{Store, SurrealClient, VectorRoute};
use serde_json::json;
use tokio_postgres::NoTls;

const DIM: usize = 1024;

fn env(name: &str) -> String {
    std::env::var(name).expect(name)
}

fn nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// Notes (concepts as the note writes them) and the label each concept node carries.
const NOTES: [&[&str]; 5] = [
    &["Handoff", "rust"],
    &["handoffs", "Rust", "unrelated-thing"],
    &["handoffs", "handoff"],
    &["testing", "tests", "test"],
    &["logs", "logging"],
];
const NODES: [(&str, &str); 10] = [
    ("handoff", "Handoff"),
    ("handoffs", "handoffs"),
    ("rust", "rust"),
    ("unrelatedthing", "unrelated-thing"),
    ("test", "test"),
    ("tests", "tests"),
    ("testing", "testing"),
    ("logs", "logs"),
    ("logging", "logging"),
    ("lone", "lone"),
];

fn note_text(i: usize, path: &Path) -> String {
    let front = FrontMatter {
        origin: "personal".to_owned(),
        project: "cv".to_owned(),
        kind: "note".to_owned(),
        source_path: path.to_string_lossy().into_owned(),
        title: Some(format!("cv {i}")),
        concepts: NOTES[i].iter().map(|c| (*c).to_owned()).collect(),
        ..Default::default()
    };
    drudge::frontmatter::render(&front, "body\n").unwrap()
}

/// Writes the vault, seeds pg and returns the note paths.
async fn seed(vault: &Path, db: &tokio_postgres::Client, pg: &Store) -> Vec<PathBuf> {
    db.batch_execute(
        "DELETE FROM claim; DELETE FROM edge; DELETE FROM node; DELETE FROM document;",
    )
    .await
    .unwrap();
    std::fs::create_dir_all(vault.join("wiki")).unwrap();
    let mut paths = Vec::new();
    for i in 0..NOTES.len() {
        let path = vault.join("wiki").join(format!("cv-{i}.md"));
        std::fs::write(&path, note_text(i, &path)).unwrap();
        let front = FrontMatter {
            origin: "personal".to_owned(),
            project: "cv".to_owned(),
            kind: "note".to_owned(),
            source_path: path.to_string_lossy().into_owned(),
            title: Some(format!("cv {i}")),
            ..Default::default()
        };
        pg.upsert_document(&front, &format!("sha-{i}"), SystemTime::now())
            .await
            .unwrap();
        paths.push(path);
    }
    for (slug, label) in NODES {
        db.execute(
            "INSERT INTO node (id, kind, label) VALUES ($1, 'concept', $2)",
            &[&format!("concept:{slug}"), &label],
        )
        .await
        .unwrap();
    }
    for (i, names) in NOTES.iter().enumerate() {
        for name in *names {
            let slug: String = name
                .to_lowercase()
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .collect();
            db.execute(
                "INSERT INTO edge (src, dst, kind) VALUES ($1, $2, 'about') ON CONFLICT DO NOTHING",
                &[
                    &format!("doc:{}", paths[i].to_string_lossy()),
                    &format!("concept:{slug}"),
                ],
            )
            .await
            .unwrap();
        }
    }
    // an about edge from a note that has no document row must not count
    db.execute(
        "INSERT INTO edge (src, dst, kind) VALUES ('doc:/gone/ghost.md', 'concept:handoffs', 'about')",
        &[],
    )
    .await
    .unwrap();
    paths
}

fn client_at(namespace: &str) -> SurrealClient {
    let config: SurrealConfig = serde_json::from_value(
        json!({"url": env("BORING_TEST_SURREAL_URL"), "namespace": namespace, "database": namespace}),
    )
    .unwrap();
    SurrealClient::new(config.settings(&|n| std::env::var(n).ok()).unwrap()).unwrap()
}

fn read_all(paths: &[PathBuf]) -> Vec<Vec<u8>> {
    paths.iter().map(|p| std::fs::read(p).unwrap()).collect()
}

/// Merge then revert on one route; returns what the merge reported.
async fn round_trip(route: &str, store: &Store, vault: &Path, paths: &[PathBuf]) {
    let before = read_all(paths);
    let groups = read_groups(store).await.unwrap();
    let group = find_group(&groups, "handoff")
        .expect("handoff group")
        .clone();
    let to_rewrite = notes_to_rewrite(store, &group).await.unwrap();
    let report = merge_files(vault, &to_rewrite, &group, &group.subject, false);
    println!(
        "C-ENTITY3 {route}: canonical={} rewritten={} skipped={}",
        group.canonical,
        report.rewritten.len(),
        report.skipped.len()
    );
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    // notes 1 and 2 name `handoffs`; note 0 only the canonical
    assert_eq!(report.rewritten.len(), 2, "{route}");
    let blanked = store
        .concept_variant_blank_sha(&report.rewritten)
        .await
        .unwrap();
    assert_eq!(blanked, 2, "{route}: sha blanked on both notes");
    assert_eq!(
        store
            .get_doc_sha(&paths[1].to_string_lossy())
            .await
            .unwrap()
            .as_deref(),
        Some(""),
        "{route}: the rewritten note will be read again"
    );
    assert_eq!(
        store
            .get_doc_sha(&paths[0].to_string_lossy())
            .await
            .unwrap()
            .as_deref(),
        Some("sha-0"),
        "{route}: an untouched note keeps its sha"
    );
    let merged = String::from_utf8(std::fs::read(&paths[1]).unwrap()).unwrap();
    assert!(merged.contains("concepts_merged:"), "{merged}");
    assert!(!merged.contains("- handoffs\n"), "{merged}");
    assert_ne!(read_all(paths), before, "{route}: the merge changed bytes");

    let report = revert_files(vault, &group.canonical, false);
    assert_eq!(report.rewritten.len(), 2, "{route}: {report:?}");
    assert_eq!(
        read_all(paths),
        before,
        "{route}: merge + revert is byte-identical"
    );
    println!(
        "C-ENTITY3 {route}: merge+revert byte-identical over {} notes",
        paths.len()
    );
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn pg_and_surreal_agree_and_a_merge_reverts_byte_for_byte() {
    let dsn = env("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.unwrap();
    tokio::spawn(conn);
    let vault = tempfile::tempdir().unwrap();
    let paths = seed(vault.path(), &db, &pg).await;

    let client = client_at(&format!("cv_{}", nanos()));
    let tables = client.fill_from(&pg).await.expect("fill");
    assert!(tables.iter().all(drudge::store::FillTable::same), "fill");
    let sur = Store::open(&dsn, DIM)
        .await
        .unwrap()
        .with_vector_route(VectorRoute::Surreal(client));

    let a = read_groups(&pg).await.unwrap();
    let b = read_groups(&sur).await.unwrap();
    println!("C-ENTITY3 groups: pg={} surreal={}", a.len(), b.len());
    assert_eq!(format!("{a:?}"), format!("{b:?}"), "pg == Surreal");
    // handoff (3 distinct notes, the ghost does not count) and test; log/logs/logging is out
    let names: Vec<&str> = a.iter().map(|g| g.canonical.as_str()).collect();
    assert_eq!(names, ["handoff", "test"], "{a:?}");
    assert_eq!((a[0].rows, a[0].notes), (4, 3), "{:?}", a[0]);
    assert_eq!(a[0].variants, ["Handoff", "handoffs"]);
    assert_eq!(a[1].members, ["test", "testing", "tests"]);

    round_trip("pg", &pg, vault.path(), &paths).await;
    round_trip("surreal", &sur, vault.path(), &paths).await;
}
