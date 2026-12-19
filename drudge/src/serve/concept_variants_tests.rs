//! `/repairs/concept-variants*` against a throwaway Postgres (`BORING_TEST_DATABASE_URL`; skipped
//! without it, run with `--test-threads=1`) and a temp vault: the owner's button is one POST, and
//! a revert puts every note back byte for byte.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use std::time::SystemTime;

use axum::http::StatusCode;
use serde_json::Value;

use super::split_tests::{call, dsn, raw_client, state_with};
use crate::frontmatter::{Author, FrontMatter};
use crate::serve::build_router;
use crate::store::Store;

fn note(path: &str, concepts: &[&str], author: Author) -> String {
    let front = FrontMatter {
        origin: "personal".to_owned(),
        kind: "note".to_owned(),
        source_path: path.to_owned(),
        concepts: concepts.iter().map(|c| (*c).to_owned()).collect(),
        author,
        ..Default::default()
    };
    crate::frontmatter::render(&front, "body\n").unwrap()
}

#[tokio::test]
async fn the_button_is_one_post_and_the_revert_is_byte_identical() {
    let Some(dsn) = dsn() else {
        eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
        return;
    };
    let vault = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(vault.path().join("wiki")).unwrap();
    let store = Store::open(&dsn, 1024).await.unwrap();
    let db = raw_client(&dsn).await;
    db.batch_execute(
        "DELETE FROM claim; DELETE FROM edge; DELETE FROM node; DELETE FROM document;",
    )
    .await
    .unwrap();
    // (concepts, author): note 1 is the owner's own
    let notes = [
        (vec!["Handoff", "rust"], Author::Unknown),
        (vec!["handoffs", "rust"], Author::Unknown),
        (vec!["handoffs", "handoff"], Author::Owner),
        (vec!["handoff"], Author::Unknown),
    ];
    let mut paths = Vec::new();
    for (i, (concepts, author)) in notes.iter().enumerate() {
        let path = vault
            .path()
            .join("wiki")
            .join(format!("cv-{i}.md"))
            .to_string_lossy()
            .into_owned();
        std::fs::write(&path, note(&path, concepts, author.clone())).unwrap();
        let front = FrontMatter {
            origin: "personal".to_owned(),
            source_path: path.clone(),
            ..Default::default()
        };
        store
            .upsert_document(&front, "sha-x", SystemTime::now())
            .await
            .unwrap();
        for c in concepts {
            let slug = c.to_lowercase();
            db.execute(
                "INSERT INTO node (id, kind, label) VALUES ($1, 'concept', $2) ON CONFLICT DO NOTHING",
                &[&format!("concept:{slug}"), c],
            )
            .await
            .unwrap();
            db.execute(
                "INSERT INTO edge (src, dst, kind) VALUES ($1, $2, 'about') ON CONFLICT DO NOTHING",
                &[&format!("doc:{path}"), &format!("concept:{slug}")],
            )
            .await
            .unwrap();
        }
        paths.push(path);
    }
    let before: Vec<Vec<u8>> = paths.iter().map(|p| std::fs::read(p).unwrap()).collect();

    // no vault: the write is refused, the read is not
    let bare = build_router(state_with(Some(store), Some("tok")));
    let (status, body) = call(&bare, "GET", "/repairs/concept-variants?limit=5", &[], "").await;
    assert_eq!(status, StatusCode::OK);
    let read: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(read["total_groups"], 1, "{read}");
    let group = &read["groups"][0];
    assert_eq!(group["canonical"], "handoff");
    assert_eq!(
        group["variants"],
        serde_json::json!(["Handoff", "handoffs"])
    );
    assert_eq!(
        (group["rows"].as_u64(), group["notes"].as_u64()),
        (Some(5), Some(4))
    );
    let (status, _) = call(
        &bare,
        "POST",
        "/repairs/concept-variants",
        &[],
        r#"{"canonical":"handoff"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let (status, _) = call(&bare, "GET", "/repairs/concept-variants?limit=0", &[], "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let store = Store::open(&dsn, 1024).await.unwrap();
    let mut state = state_with(Some(store), Some("tok"));
    state.vault_dir = std::sync::Arc::new(Some(vault.path().to_path_buf()));
    let router = build_router(state);

    for (body, want) in [
        ("{}", StatusCode::BAD_REQUEST),
        ("nope", StatusCode::BAD_REQUEST),
    ] {
        let (status, _) = call(&router, "POST", "/repairs/concept-variants", &[], body).await;
        assert_eq!(status, want, "{body}");
    }
    let (status, _) = call(
        &router,
        "POST",
        "/repairs/concept-variants",
        &[],
        r#"{"canonical":"nothing"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // without the owner token the owner's own note (2) is held back
    let (status, body) = call(
        &router,
        "POST",
        "/repairs/concept-variants",
        &[],
        r#"{"canonical":"Handoff"}"#,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let merged: Value = serde_json::from_slice(&body).unwrap();
    println!("C-ENTITY3 POST: {merged}");
    assert_eq!(merged["rewritten_notes"], 1, "{merged}");
    assert_eq!(merged["reread_notes"], 1);
    assert_eq!(merged["owner_held"], serde_json::json!([paths[2]]));
    let after: Vec<Vec<u8>> = paths.iter().map(|p| std::fs::read(p).unwrap()).collect();
    assert_ne!(after[1], before[1]);
    assert_eq!(
        (&after[0], &after[2], &after[3]),
        (&before[0], &before[2], &before[3])
    );
    let blank: i64 = db
        .query_one("select count(*) from document where sha = ''", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(blank, 1, "only the rewritten note is read again");

    // the owner's press takes the held note too (second press: note 1 already carries provenance)
    let (status, body) = call(
        &router,
        "POST",
        "/repairs/concept-variants",
        &[("x-boring-owner-token", "tok")],
        r#"{"canonical":"handoff"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let again: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(again["rewritten_notes"], 1, "{again}");
    assert_eq!(
        again["skipped"].as_array().map(Vec::len),
        Some(0),
        "{again}"
    );

    let (status, body) = call(
        &router,
        "POST",
        "/repairs/concept-variants/revert",
        &[("x-boring-owner-token", "tok")],
        r#"{"canonical":"handoff"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let reverted: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(reverted["reverted_notes"], 2, "{reverted}");
    let restored: Vec<Vec<u8>> = paths.iter().map(|p| std::fs::read(p).unwrap()).collect();
    assert_eq!(restored, before, "revert is byte-identical");
    println!("C-ENTITY3 revert: {} notes byte-identical", restored.len());
}
