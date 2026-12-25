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

/// The batch fixture: a throwaway Postgres plus the notes of a temp vault, as the engine would
/// have them after a sync. The plural has MORE notes than the singular in every plural-only
/// bundle, so the old "most notes" representative is the plural and only the batch's rule can
/// make it the singular.
async fn seed_batch_fixture(dsn: &str, vault: &std::path::Path) -> Vec<String> {
    std::fs::create_dir_all(vault.join("wiki")).unwrap();
    let store = Store::open(dsn, 1024).await.unwrap();
    let db = raw_client(dsn).await;
    db.batch_execute(
        "DELETE FROM event_log; DELETE FROM claim; DELETE FROM edge; DELETE FROM node; DELETE FROM document;",
    )
    .await
    .unwrap();
    let notes: [&[&str]; 10] = [
        &["handoffs", "rust"],
        &["handoffs", "deploys"], // one note in two bundles
        &["handoff"],
        &["deploys"],
        &["code-reviews", "code-review"],
        &["windows"], // NOT_PLURAL: `windows` is not several `window`
        &["window"],
        &["building", "build"], // -ing is the per-bundle button's, not the batch's
        &["tests", "testing", "test"], // a plural next to an -ing: not plural-only
        &["deploy"],
    ];
    let mut paths = Vec::new();
    for (i, concepts) in notes.iter().enumerate() {
        let path = vault
            .join("wiki")
            .join(format!("mb-{i}.md"))
            .to_string_lossy()
            .into_owned();
        std::fs::write(&path, note(&path, concepts, Author::Unknown)).unwrap();
        let front = FrontMatter {
            origin: "personal".to_owned(),
            source_path: path.clone(),
            ..Default::default()
        };
        store
            .upsert_document(&front, "sha-x", SystemTime::now())
            .await
            .unwrap();
        for c in *concepts {
            let slug = crate::ingest::slugify(c);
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
    paths
}

/// C-MERGE-BATCH1: one owner press merges every plural-only bundle into its singular, and nothing
/// else — not a `NOT_PLURAL` name, not a `-ing` / `-ed` bundle — and nothing merges without it.
#[tokio::test]
async fn the_batch_press_merges_only_plural_only_bundles_into_the_singular() {
    let Some(dsn) = dsn() else {
        eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
        return;
    };
    let vault = tempfile::tempdir().unwrap();
    let paths = seed_batch_fixture(&dsn, vault.path()).await;
    let db = raw_client(&dsn).await;
    let before: Vec<Vec<u8>> = paths.iter().map(|p| std::fs::read(p).unwrap()).collect();

    let store = Store::open(&dsn, 1024).await.unwrap();
    let mut state = state_with(Some(store), Some("tok"));
    state.vault_dir = std::sync::Arc::new(Some(vault.path().to_path_buf()));
    let router = build_router(state);
    let owner = [("x-boring-owner-token", "tok")];

    // reading offers the batch and merges nothing
    let (status, body) = call(
        &router,
        "GET",
        "/repairs/concept-variants?limit=50",
        &[],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let read: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(read["total_groups"], 6, "{read}");
    assert_eq!(read["plural_batch"]["bundles"], 3, "{read}");
    assert_eq!(read["plural_batch"]["notes"], 4, "{read}");
    let flags: Vec<bool> = read["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["plural_only"].as_bool().unwrap())
        .collect();
    assert_eq!(flags.iter().filter(|f| **f).count(), 3, "{read}");
    // the card's view: only the bundles approved one by one, so its 50-group scan is not spent
    // on the batch's
    let (status, body) = call(
        &router,
        "GET",
        "/repairs/concept-variants?limit=2&plural=exclude",
        &[],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rest: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(rest["total_groups"], 3, "{rest}");
    assert_eq!(rest["groups"].as_array().map(Vec::len), Some(2), "{rest}");
    assert_eq!(rest["plural_batch"]["bundles"], 3, "{rest}");
    assert!(
        rest["groups"]
            .as_array()
            .unwrap()
            .iter()
            .all(|g| g["plural_only"] == false),
        "{rest}"
    );
    let unchanged =
        || -> Vec<Vec<u8>> { paths.iter().map(|p| std::fs::read(p).unwrap()).collect() };
    assert_eq!(unchanged(), before, "a read merges nothing");

    // the press needs the owner's token: without it nothing merges
    for who in [&[][..], &[("x-boring-owner-token", "wrong")][..]] {
        let (status, _) = call(
            &router,
            "POST",
            "/repairs/concept-variants",
            who,
            r#"{"batch":"plural"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let (status, _) = call(
        &router,
        "POST",
        "/repairs/concept-variants",
        &owner,
        r#"{"batch":"every-bundle"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(unchanged(), before, "no press, no merge");
    let events: i64 = db
        .query_one(
            "select count(*) from event_log where event_name = 'concept_merged'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(events, 0);

    // the press
    let (status, body) = call(
        &router,
        "POST",
        "/repairs/concept-variants",
        &owner,
        r#"{"batch":"plural"}"#,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let merged: Value = serde_json::from_slice(&body).unwrap();
    println!("C-MERGE-BATCH1 POST: {merged}");
    assert_eq!(merged["bundles"], 3, "{merged}");
    assert_eq!(merged["merged_bundles"], 3, "{merged}");
    assert_eq!(merged["rewritten_notes"], 4, "{merged}");
    assert_eq!(merged["reread_notes"], 4, "{merged}");
    assert_eq!(
        merged["skipped"].as_array().map(Vec::len),
        Some(0),
        "{merged}"
    );

    let after = unchanged();
    // the `concepts:` list of a note, without the provenance that still names the old spelling
    let text = |i: usize| {
        let all = String::from_utf8(after[i].clone()).unwrap();
        all.split("concepts_merged:").next().unwrap().to_owned()
    };
    // the singular survives, with its own label; the plural is gone from the note
    assert!(
        text(0).contains("- handoff\n") && !text(0).contains("handoffs"),
        "{}",
        text(0)
    );
    assert!(
        text(3).contains("- deploy") && !text(3).contains("deploys"),
        "{}",
        text(3)
    );
    assert!(
        text(4).contains("- code-review\n") && !text(4).contains("code-reviews"),
        "{}",
        text(4)
    );
    // a note in two bundles is rewritten once, for both
    assert!(
        text(1).contains("- handoff\n") && text(1).contains("- deploy\n"),
        "{}",
        text(1)
    );
    let two = String::from_utf8(after[1].clone()).unwrap();
    assert_eq!(two.matches("concepts_merged:").count(), 1);
    // NOT_PLURAL, -ing and the chain with an -ing are not touched, byte for byte
    for i in [2, 5, 6, 7, 8, 9] {
        assert_eq!(after[i], before[i], "note {i} must stay as it was");
    }
    // one owner-marked concept_merged event per bundle, the singular as canonical
    let rows = db
        .query(
            "select attributes->>'canonical', attributes->>'judge' from event_log \
             where event_name = 'concept_merged' order by 1",
            &[],
        )
        .await
        .unwrap();
    let got: Vec<(String, String)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    assert_eq!(
        got,
        [
            ("codereview".to_owned(), "owner".to_owned()),
            ("deploy".to_owned(), "owner".to_owned()),
            ("handoff".to_owned(), "owner".to_owned()),
        ]
    );

    // revert works from that event's canonical: the notes of that bundle go back byte for byte
    // (note 1 carried two bundles, so it goes back whole; note 3 belongs to the deploy bundle only)
    let (status, body) = call(
        &router,
        "POST",
        "/repairs/concept-variants/revert",
        &owner,
        r#"{"canonical":"handoff"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let restored = unchanged();
    for i in [0, 1, 2] {
        assert_eq!(restored[i], before[i], "note {i} is back byte for byte");
    }
    assert_ne!(restored[3], before[3], "the deploy bundle stays merged");
    println!("C-MERGE-BATCH1 revert: handoff bundle's notes byte-identical");
}
