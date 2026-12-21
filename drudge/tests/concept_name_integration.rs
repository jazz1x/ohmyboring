//! C-CONCEPT-NAME1: a note's concept names are settled against the concept nodes a real pg holds
//! (`concept_name::settle_on`, the step `remember` takes before it writes the note).
//!
//! Needs a throwaway pgvector (never the live one; the test empties `node`). Run:
//!   BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!   cargo test --test concept_name_integration -- --ignored --test-threads=1
#![allow(clippy::expect_used, clippy::unwrap_used)]

use drudge::concept_name::{Why, settle_on};
use drudge::store::Store;
use tokio_postgres::NoTls;

const DIM: usize = 1024;

#[tokio::test]
#[ignore = "needs BORING_TEST_DATABASE_URL (a throwaway pgvector)"]
async fn names_settle_against_the_concept_nodes_pg_holds() {
    let dsn = std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL");
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.unwrap();
    tokio::spawn(conn);
    db.batch_execute("DELETE FROM edge; DELETE FROM node;")
        .await
        .unwrap();
    for (slug, label) in [
        ("ownerdecision", "owner decision"),
        ("mergegate", "merge-gate"),
    ] {
        db.execute(
            "INSERT INTO node (id, kind, label) VALUES ($1, 'concept', $2)",
            &[&format!("concept:{slug}"), &label],
        )
        .await
        .unwrap();
    }
    // a tool node with a concept's key is not a concept
    db.execute(
        "INSERT INTO node (id, kind, label) VALUES ('tool:newidea', 'tool', 'newidea')",
        &[],
    )
    .await
    .unwrap();

    let names: Vec<String> = ["Owner_Decisions", "merge gate", "pr-617", "new_idea"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let (kept, changes) = settle_on(Some(&pg), &names).await;
    println!("kept={kept:?}");
    println!("changes={}", serde_json::to_string(&changes).unwrap());
    assert_eq!(kept, ["owner-decision", "merge-gate", "new-idea"]);
    let whys: Vec<Why> = changes.iter().map(|c| c.why).collect();
    assert_eq!(
        whys,
        [Why::Plural, Why::Established, Why::Numbered, Why::Form]
    );
}
