#![allow(
    clippy::all,
    clippy::pedantic,
    clippy::panic,
    clippy::expect_used,
    clippy::unwrap_used
)]
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use drudge::config::{BoringConfig, SurrealConfig};
use drudge::ingest::{DefaultChunker, Embed, FrontmatterGraphExtractor, Stats, run_with};
use drudge::store::{CarryAsk, Store, SurrealClient, VectorRoute};
use serde_json::json;
use tokio_postgres::NoTls;

const DIM: usize = 16;

fn env(n: &str) -> String {
    std::env::var(n).expect(n)
}

struct E(Option<&'static str>);
impl Embed for E {
    fn embed(&self, t: &str) -> impl std::future::Future<Output = anyhow::Result<Vec<f32>>> + Send {
        let fail = self.0.is_some_and(|p| t.starts_with(p));
        std::future::ready(if fail {
            Err(anyhow::anyhow!("refused"))
        } else {
            Ok(vec![0.25; DIM])
        })
    }
}

fn note(tok: &str, v: &str) -> String {
    format!(
        "---\norigin: personal\nproject: guard\nkind: note\nclaims:\n  - subject: {tok}\n    predicate: axis\n    value: {v}\n    kind: fact\n    confidence: certain\n---\n\nbody {tok} {v}\n"
    )
}

async fn sync(s: &Store, dir: &str, fail: Option<&'static str>) -> Stats {
    run_with::<DefaultChunker, FrontmatterGraphExtractor, _>(
        s,
        &E(fail),
        &BoringConfig::default(),
        &[dir.to_owned()],
    )
    .await
    .expect("sync")
}

async fn held(db: &tokio_postgres::Client, path: &str) -> (String, Vec<String>) {
    let sha: String = db
        .query_opt("SELECT sha FROM document WHERE source_path=$1", &[&path])
        .await
        .unwrap()
        .map_or_else(|| "<none>".to_owned(), |r| r.get(0));
    let v = db
        .query(
            "SELECT value FROM claim WHERE source_path=$1 AND superseded_at IS NULL ORDER BY value",
            &[&path],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    (
        if sha.is_empty() {
            "<blank>".to_owned()
        } else {
            "set".to_owned()
        },
        v,
    )
}

#[tokio::test]
#[ignore = "verify"]
async fn zz_carry_back_with_blank_sha() {
    for case in ["edited-failed", "new-failed", "edited-ok", "new-ok"] {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let admin = env("BORING_TEST_DATABASE_URL");
        let (a, conn) = tokio_postgres::connect(&admin, NoTls).await.unwrap();
        tokio::spawn(conn);
        let name = format!("zzcarry_{stamp}");
        a.batch_execute(&format!("CREATE DATABASE {name}"))
            .await
            .unwrap();
        let dsn = format!("{}/{name}", admin.rsplit_once('/').unwrap().0);
        let pg = Store::open(&dsn, DIM).await.unwrap();
        let (db, conn) = tokio_postgres::connect(&dsn, NoTls).await.unwrap();
        tokio::spawn(conn);
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_string_lossy().into_owned();
        let path = dir.path().join("zztok.md");
        let p = path.to_string_lossy().into_owned();
        if case.starts_with("edited") {
            fs::write(&path, note("zztok", "v1")).unwrap();
            assert_eq!(sync(&pg, &d, None).await.failed, 0);
        }
        let cfg: SurrealConfig = serde_json::from_value(
            json!({"url": env("BORING_TEST_SURREAL_URL"), "namespace": name, "database": name}),
        )
        .unwrap();
        let c = SurrealClient::new(cfg.settings(&|k| std::env::var(k).ok()).unwrap()).unwrap();
        c.fill_from(&pg).await.unwrap();
        let routed = Store::open(&dsn, DIM)
            .await
            .unwrap()
            .with_vector_route(VectorRoute::Surreal(c.clone()));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        fs::write(&path, note("zztok", "v2")).unwrap();
        let s = sync(&routed, &d, case.ends_with("failed").then_some("zztok")).await;
        let surreal_sha = c.get_doc_sha(&p).await.unwrap();
        let done = c
            .carry_back(
                &pg,
                CarryAsk {
                    apply: true,
                    over_pg_writes: false,
                },
            )
            .await
            .expect("carry");
        let carried = held(&db, &p).await;
        let back = sync(&pg, &d, None).await;
        let after = held(&db, &p).await;
        let again = sync(&pg, &d, None).await;
        println!(
            "ZZ {case}: surreal_failed={} surreal_sha_blank={} refused={:?} applied={} pg_after_carry={carried:?} pg_sync(new={} upd={} unch={} failed={}) pg_final={after:?} third_unch={}",
            s.failed,
            surreal_sha.as_deref() == Some(""),
            done.refused,
            done.applied,
            back.new,
            back.updated,
            back.unchanged,
            back.failed,
            again.unchanged
        );
        c.run(&format!("REMOVE NAMESPACE {name};")).await.unwrap();
    }
}
