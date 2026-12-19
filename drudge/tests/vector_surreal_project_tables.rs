//! C-SURCOMBO1 S2: every chunk is written to the global `chunk` table and to its project's table
//! `chunk_p_<slug>`; a project-filtered KNN reads the project table when it exists.
//!
//! Needs a throwaway pgvector (its document and claim tables are emptied on each run) and a
//! throwaway SurrealDB. Run:
//!   BORING_TEST_DATABASE_URL=postgresql://boring:boring@127.0.0.1:<pg-port>/boring \
//!   BORING_TEST_SURREAL_URL=http://127.0.0.1:<surreal-port> BORING_SURREAL_PASSWORD=root \
//!   cargo test --test vector_surreal_project_tables -- --ignored --nocapture --test-threads=1
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

use std::time::Duration;

use drudge::config::SurrealConfig;
use drudge::frontmatter::FrontMatter;
use drudge::store::{
    NoteChunk, NoteWrite, ProjectTable, ProjectTableError, Store, SurrealClient, TxPlace,
    VectorRoute,
};
use drudge::vector::VectorIndex;
use serde_json::{Value, json};
use tokio_postgres::NoTls;

const DIM: usize = 1024;

fn vec_at(i: usize) -> Vec<f32> {
    let mut v = vec![0.0; DIM];
    v[i % DIM] = 1.0;
    v
}

fn front(path: &str, project: &str) -> FrontMatter {
    FrontMatter {
        origin: "personal".to_string(),
        project: project.to_string(),
        kind: "note".to_string(),
        source_path: path.to_string(),
        title: Some("s2".to_string()),
        ..Default::default()
    }
}

struct Fixture {
    store: Store,
    client: SurrealClient,
    /// The notes written so far, path -> project: what the chunk tables must hold. (pg no longer
    /// receives them: C0b1 writes document and chunk straight into Surreal.)
    notes: std::sync::Mutex<std::collections::BTreeMap<String, String>>,
}

async fn fixture(namespace: &str) -> Fixture {
    let dsn = std::env::var("BORING_TEST_DATABASE_URL").expect("BORING_TEST_DATABASE_URL");
    let url = std::env::var("BORING_TEST_SURREAL_URL").expect("BORING_TEST_SURREAL_URL");
    let config: SurrealConfig =
        serde_json::from_value(json!({"url": url, "namespace": namespace, "database": namespace}))
            .unwrap();
    let client = SurrealClient::new(config.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap();
    let pg = Store::open(&dsn, DIM).await.expect("open store");
    let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.expect("connect");
    tokio::spawn(conn);
    db.batch_execute("DELETE FROM claim; DELETE FROM document;")
        .await
        .unwrap();
    client.fill_from(&pg).await.expect("fill of an empty pg");
    Fixture {
        store: pg.with_vector_route(VectorRoute::Surreal(client.clone())),
        client,
        notes: std::sync::Mutex::new(std::collections::BTreeMap::new()),
    }
}

/// A note of project `alpha` with `n` chunks.
async fn alpha(client: &SurrealClient, path: &str, n: usize) -> anyhow::Result<()> {
    let rows: Vec<(String, Vec<f32>)> =
        (0..n).map(|i| (format!("{path}#{i}"), vec_at(i))).collect();
    let chunks: Vec<NoteChunk> = rows
        .iter()
        .map(|(id, embedding)| NoteChunk {
            id,
            content: "c",
            embedding,
        })
        .collect();
    client
        .write_note(&NoteWrite {
            path,
            origin: "personal",
            project: "alpha",
            kind: "note",
            title: None,
            tags: &[],
            sha: "sha",
            author: "unknown",
            updated_us: 1_700_000_000_000_000,
            chunks: &chunks,
            dim: DIM,
        })
        .await
}

impl Fixture {
    async fn note(&self, path: &str, project: &str, hot: usize) {
        let front = front(path, project);
        let id = format!("{path}#0");
        let content = format!("chunk of {path}");
        let embedding = vec_at(hot);
        let chunks = [NoteChunk {
            id: &id,
            content: &content,
            embedding: &embedding,
        }];
        self.client
            .write_note(&NoteWrite {
                path,
                origin: &front.origin,
                project: &front.project,
                kind: &front.kind,
                title: front.title.as_deref(),
                tags: &front.tags,
                sha: "sha",
                author: "unknown",
                updated_us: 1_700_000_000_000_000,
                chunks: &chunks,
                dim: DIM,
            })
            .await
            .expect("document and chunk");
        self.notes
            .lock()
            .unwrap()
            .insert(path.to_owned(), project.to_owned());
    }

    async fn alpha(&self, path: &str, n: usize) -> anyhow::Result<()> {
        alpha(&self.client, path, n).await
    }

    async fn drop_alpha(&self) {
        self.client
            .write_retrying(TxPlace::Doc, "REMOVE TABLE chunk_p_alpha;")
            .await
            .expect("drop the project table");
    }

    fn forget(&self, path: &str) {
        self.notes.lock().unwrap().remove(path);
    }

    async fn cids(&self, sql: &str) -> Vec<String> {
        let rows = self.client.run(sql).await.unwrap();
        let mut cids: Vec<String> = serde_json::from_value::<Vec<Vec<Value>>>(Value::Array(rows))
            .unwrap()[0]
            .iter()
            .map(|v| v["cid"].as_str().unwrap().to_string())
            .collect();
        cids.sort();
        cids
    }

    fn expected_cids(&self, project: Option<&str>) -> Vec<String> {
        let mut cids: Vec<String> = self
            .notes
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| project.is_none_or(|want| p.as_str() == want))
            .map(|(path, _)| format!("{path}#0"))
            .collect();
        cids.sort();
        cids
    }
}

#[test]
fn slug_with_a_bad_char_is_rejected_not_mapped() {
    assert_eq!(
        ProjectTable::parse("my proj"),
        Err(ProjectTableError::BadChar {
            slug: "my proj".into(),
            bad: ' '
        })
    );
    assert!(matches!(
        ProjectTable::parse("Alpha"),
        Err(ProjectTableError::BadChar { bad: 'A', .. })
    ));
    assert!(matches!(
        ProjectTable::parse("a`; REMOVE TABLE chunk; --"),
        Err(ProjectTableError::BadChar { .. })
    ));
    assert_eq!(ProjectTable::parse(""), Err(ProjectTableError::Empty));
    assert_eq!(
        ProjectTable::parse("alpha_2").unwrap().name(),
        "chunk_p_alpha_2"
    );
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn mirror_keeps_global_and_project_tables_equal() {
    let f = fixture("pt_equal").await;
    f.note("/v/a1.md", "alpha", 1).await;
    f.note("/v/a2.md", "alpha", 2).await;
    f.note("/v/b1.md", "beta", 3).await;
    f.note("/v/x1.md", "bad slug", 4).await;

    let global = f.cids("SELECT cid FROM chunk;").await;
    let alpha = f.cids("SELECT cid FROM chunk_p_alpha;").await;
    let beta = f.cids("SELECT cid FROM chunk_p_beta;").await;
    println!(
        "global {}/{} alpha {}/{} beta {}/{}",
        global.len(),
        f.expected_cids(None).len(),
        alpha.len(),
        f.expected_cids(Some("alpha")).len(),
        beta.len(),
        f.expected_cids(Some("beta")).len()
    );
    assert_eq!(global, f.expected_cids(None));
    assert_eq!(alpha, f.expected_cids(Some("alpha")));
    assert_eq!(beta, f.expected_cids(Some("beta")));

    // A note changes project and another is deleted: reconcile reaches the project tables.
    f.note("/v/a2.md", "beta", 2).await;
    f.store.delete_document("/v/a1.md").await.expect("delete");
    f.forget("/v/a1.md");
    assert_eq!(
        f.cids("SELECT cid FROM chunk_p_alpha;").await,
        f.expected_cids(Some("alpha"))
    );
    assert_eq!(
        f.cids("SELECT cid FROM chunk_p_beta;").await,
        f.expected_cids(Some("beta"))
    );
    assert_eq!(
        f.cids("SELECT cid FROM chunk;").await,
        f.expected_cids(None)
    );

    // A project whose table appears after its notes were written is created whole.
    f.client
        .run("REMOVE TABLE chunk_p_beta;")
        .await
        .expect("drop the project table");
    f.note("/v/b2.md", "beta", 5).await;
    assert_eq!(
        f.cids("SELECT cid FROM chunk_p_beta;").await,
        f.expected_cids(Some("beta")),
        "a recreated project table holds every chunk of the project, not only the new one"
    );
}

/// Two notes of a project that has no table yet, written at once, each make it. `RocksDB` refuses
/// one of the two copies with a conflict (14 of 15 rounds when the copy was its own request); the
/// table it left then counted as whole, and the project's older chunks stayed out of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_project_table_two_writers_make_at_once_holds_every_older_chunk() {
    let f = fixture("pt_two_makers").await;
    f.alpha("/v/old.md", 300).await.expect("older chunks");
    for round in 0..5 {
        f.drop_alpha().await;
        let (a, b) = tokio::join!(f.alpha("/v/1.md", 1), async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            f.alpha("/v/2.md", 1).await
        });
        a.expect("first maker");
        b.expect("second maker");
        assert_eq!(
            f.cids("SELECT cid FROM chunk_p_alpha;").await,
            f.cids("SELECT cid FROM chunk;").await,
            "round {round}"
        );
    }
}

/// A copy refused with a conflict while nobody else made the table is sent again. A real server
/// gives that conflict too rarely to wait for, so a stand-in refuses the first copy.
#[tokio::test]
async fn a_copy_in_conflict_is_sent_again() {
    use axum::{Json, Router, extract::State, routing::post};
    use std::sync::{Arc, Mutex};

    async fn rpc(State(made): State<Arc<Mutex<u32>>>, Json(ask): Json<Value>) -> Json<Value> {
        let sql = ask["params"][0].as_str().unwrap();
        let (mut status, mut result) = ("OK", json!({"tables": {}}));
        if sql.contains("SCHEMAFULL") {
            let mut made = made.lock().unwrap();
            *made += 1;
            if *made == 1 {
                status = "ERR";
                result =
                    json!("Transaction conflict: Resource busy. This transaction can be retried");
            }
        }
        Json(json!({"id": 1, "result": [{"status": status, "result": result, "time": "1ms"}]}))
    }
    let made = Arc::new(Mutex::new(0));
    let app = Router::new()
        .route("/signin", post(|| async { Json(json!({"token": "t"})) }))
        .route("/rpc", post(rpc))
        .with_state(made.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let config: SurrealConfig =
        serde_json::from_value(json!({"url": url, "namespace": "n", "database": "n"})).unwrap();
    let password = |k: &str| (k == "BORING_SURREAL_PASSWORD").then(|| "p".to_owned());
    let settings = config.settings(&password).unwrap();
    let client = SurrealClient::new(settings).unwrap();
    alpha(&client, "/v/new.md", 1).await.expect("the note");
    assert_eq!(*made.lock().unwrap(), 2, "refused once, sent again once");
}

/// A copy that cannot finish leaves no table, so the next write of the project makes it whole.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_failed_copy_leaves_no_project_table_and_the_next_write_finishes_it() {
    let f = fixture("pt_failed_copy").await;
    f.note("/v/a1.md", "alpha", 1).await;
    f.note("/v/a2.md", "alpha", 2).await;
    // The project table's HNSW index refuses a vector of another width, and the global table's is
    // out of the way for this one row: the copy fails on it after the table is defined.
    let sql = "REMOVE TABLE chunk_p_alpha; REMOVE INDEX chunk_embedding ON chunk;
               UPDATE chunk SET embedding = [1.0] WHERE cid = '/v/a2.md#0';";
    f.client
        .run(sql)
        .await
        .expect("a row that cannot be copied");
    let said = f.alpha("/v/a3.md", 1).await.expect_err("copy refused");
    assert!(format!("{said:#}").contains("dimension"), "{said:#}");
    let mended = format!(
        "UPDATE chunk SET embedding = {} WHERE cid = '/v/a2.md#0';",
        json!(vec_at(2))
    );
    f.client.run(&mended).await.expect("mend the row");
    f.alpha("/v/a3.md", 1).await.expect("the next write");
    assert_eq!(
        f.cids("SELECT cid FROM chunk_p_alpha;").await,
        ["/v/a1.md#0", "/v/a2.md#0", "/v/a3.md#0"]
    );
}

/// `-` is a real slug character (`oh-my-boring`); it is never mapped to `_`, so `oh-my-boring` and
/// `oh_my_boring` are two tables.
#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn a_slug_with_a_hyphen_gets_its_own_table_and_is_read() {
    let f = fixture("pt_hyphen").await;
    f.note("/v/h1.md", "oh-my-boring", 1).await;
    f.note("/v/u1.md", "oh_my_boring", 2).await;
    assert_eq!(
        f.cids("SELECT cid FROM `chunk_p_oh-my-boring`;").await,
        ["/v/h1.md#0"]
    );
    assert_eq!(
        f.cids("SELECT cid FROM chunk_p_oh_my_boring;").await,
        ["/v/u1.md#0"]
    );
    f.client
        .run("DELETE chunk WHERE cid = \"/v/h1.md#0\";")
        .await
        .expect("delete from global only");
    // The answer is read back from the global table, which no longer has the row: the error
    // naming it proves the ranking read the hyphen slug's own table.
    let err = f
        .store
        .vector_search_filtered(&vec_at(1), 5, Some("oh-my-boring"), None)
        .await
        .expect_err("the project table names a key the global table lost");
    assert!(
        err.to_string().contains("/v/h1.md#0"),
        "the hyphen slug's query must read its own table: {err:#}"
    );
}

#[tokio::test]
#[ignore = "needs throwaway pg+surreal: see the run command in this file's header"]
async fn project_filtered_query_reads_the_project_table() {
    let f = fixture("pt_read").await;
    f.note("/v/a1.md", "alpha", 1).await;
    f.note("/v/b1.md", "beta", 2).await;

    // Make the two tables disagree on purpose: the row leaves the global table only. A filtered
    // query that still finds it has read the project table; an unfiltered one has not.
    f.client
        .run("DELETE chunk WHERE cid = \"/v/a1.md#0\";")
        .await
        .expect("delete from global only");
    // The answer is read back from the global table, which no longer has the row: the error
    // naming it proves the filtered query ranked from chunk_p_alpha.
    let filtered = f
        .store
        .vector_search_filtered(&vec_at(1), 5, Some("alpha"), None)
        .await
        .expect_err("chunk_p_alpha names a key the global table lost");
    let unfiltered = f.store.vector_search(&vec_at(1), 5).await.expect("search");
    assert!(
        filtered.to_string().contains("/v/a1.md#0"),
        "project query must read chunk_p_alpha: {filtered:#}"
    );
    assert!(
        unfiltered.iter().all(|h| h.id != "/v/a1.md#0"),
        "global query reads the global table"
    );

    // No project table: the global table answers.
    f.client
        .run("REMOVE TABLE chunk_p_beta;")
        .await
        .expect("drop beta table");
    let beta = f
        .store
        .vector_search_filtered(&vec_at(2), 5, Some("beta"), None)
        .await
        .expect("filtered search without a table");
    assert!(beta.iter().any(|h| h.id == "/v/b1.md#0"));
}
