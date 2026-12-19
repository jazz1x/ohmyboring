//! C-PORT-S3: `POST /repairs/split-subjects` with `BORING_SPLIT_SETTLE=on` answers and does what
//! the Python door did around the engine. `tests/fixtures/split_settle_python.json` is the real
//! door's record (frozen — its generator `split_settle_python_golden.py` was deleted with the Python door): its status and
//! body text, the Slack calls it made (history read, `chat.update` blocks), per case. Each case is
//! replayed here on a throwaway Postgres and a throwaway Surreal against a fake Slack, and the
//! status, the body bytes and the Slack calls must equal the record.
//!
//! The door's engine failures map to this process's own: `unanswered_502*` is the store refusing
//! the merge (a trigger raising on pg, a dead Surreal), `unanswered_timeout*` the merge outliving
//! `merge_timeout` (a table lock on pg, a Surreal that never answers). The door's 502 body was the
//! engine's own (`store unreachable`), its timeout body `engine unreachable` + an `upstream` that
//! has no meaning here; both carry a `detail` instead, so those bodies are compared on status and
//! `error` (the card button writes `error` into the row's reason), and the card row text is exact.
//!
//! Needs `BORING_TEST_DATABASE_URL` and, for the Surreal half, `BORING_TEST_SURREAL_URL` with
//! `BORING_SURREAL_PASSWORD=root`; each part is skipped without its URL. Run serially.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::panic
)]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::pg_failure_tests::{admin, fresh_store, unique};
use super::split_settle::SplitSettle;
use super::split_tests::{call, dsn, raw_client, seeded_store, state_with};
use crate::serve::build_router;
use crate::store::{Store, SurrealClient, VectorRoute};

const GOLDEN: &str = include_str!("../../tests/fixtures/split_settle_python.json");
const OWNER_TOKEN: &str = "tok";
const CASE_WAIT: Duration = Duration::from_secs(60);
const QUIET: Duration = Duration::from_millis(400);

enum Slack {
    History(HashMap<String, String>),
    Update(Value),
}

#[derive(Clone)]
struct FakeSlack {
    blocks: Option<Value>,
    calls: mpsc::UnboundedSender<Slack>,
}

async fn history(
    State(fake): State<FakeSlack>,
    Query(params): Query<HashMap<String, String>>,
) -> axum::Json<Value> {
    let ts = params["latest"].clone();
    fake.calls.send(Slack::History(params)).unwrap();
    axum::Json(match fake.blocks {
        Some(blocks) => json!({"ok": true, "messages": [{"ts": ts, "blocks": blocks}]}),
        None => json!({"ok": true, "messages": []}),
    })
}

async fn update(
    State(fake): State<FakeSlack>,
    axum::Json(body): axum::Json<Value>,
) -> axum::Json<Value> {
    fake.calls.send(Slack::Update(body)).unwrap();
    axum::Json(json!({"ok": true}))
}

async fn fake_slack(blocks: Option<Value>) -> (String, mpsc::UnboundedReceiver<Slack>) {
    let (calls, received) = mpsc::unbounded_channel();
    let app = axum::Router::new()
        .route("/conversations.history", axum::routing::get(history))
        .route("/chat.update", axum::routing::post(update))
        .with_state(FakeSlack { blocks, calls });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, received)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Backend {
    Pg,
    Surreal,
}

#[derive(PartialEq, Eq)]
enum Fault {
    None,
    StoreRefuses,
    Stalls,
}

fn surreal_at(url: &str, namespace: &str) -> SurrealClient {
    let config: crate::config::SurrealConfig =
        serde_json::from_value(json!({"url": url, "namespace": namespace, "database": namespace}))
            .unwrap();
    SurrealClient::new(config.settings(&|n| std::env::var(n).ok()).unwrap()).unwrap()
}

/// A listener that takes connections and says nothing for a second, then hangs up — longer than
/// the merge deadline, short enough that the reread queued behind it ends.
async fn blackhole() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                drop(socket);
            });
        }
    });
    url
}

fn as_strings(golden: &Value) -> HashMap<String, String> {
    golden
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| {
            let text = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
            (k.clone(), text)
        })
        .collect()
}

/// A pg-side stand-in for the fault, held until `release`.
struct Held(Option<tokio_postgres::Client>);

impl Held {
    async fn release(&mut self) {
        if let Some(db) = self.0.take() {
            db.batch_execute("ROLLBACK").await.ok();
        }
    }
}

async fn run_case(
    backend: Backend,
    admin_dsn: &str,
    surreal_url: &str,
    case: &Value,
    cards: &Value,
) {
    let name = case["name"].as_str().unwrap();
    let fault = if name.starts_with("unanswered_502") {
        Fault::StoreRefuses
    } else if name.starts_with("unanswered_timeout") {
        Fault::Stalls
    } else {
        Fault::None
    };
    let db_name = unique("tsettle");
    let (_, case_dsn) = fresh_store(admin_dsn, &db_name).await;
    let store = seeded_store(&case_dsn).await;
    let db = raw_client(&case_dsn).await;
    db.batch_execute("update document set sha = 'x'")
        .await
        .unwrap();

    let mut held = Held(None);
    let mut merge_timeout = Duration::from_secs(60);
    let store: Store = match backend {
        Backend::Pg => {
            match fault {
                Fault::StoreRefuses => db
                    .batch_execute(
                        "CREATE FUNCTION s3_fail() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 's3 injected'; END $$;
                         CREATE TRIGGER s3_fail_update BEFORE UPDATE ON document FOR EACH ROW EXECUTE FUNCTION s3_fail();",
                    )
                    .await
                    .unwrap(),
                Fault::Stalls => {
                    merge_timeout = Duration::from_millis(300);
                    let locker = raw_client(&case_dsn).await;
                    locker
                        .batch_execute("BEGIN; LOCK TABLE claim IN ACCESS EXCLUSIVE MODE")
                        .await
                        .unwrap();
                    held = Held(Some(locker));
                }
                Fault::None => {}
            }
            store
        }
        Backend::Surreal => {
            let client = match fault {
                Fault::StoreRefuses => surreal_at("http://127.0.0.1:1", &db_name),
                Fault::Stalls => {
                    merge_timeout = Duration::from_millis(300);
                    surreal_at(&blackhole().await, &db_name)
                }
                Fault::None => {
                    let client = surreal_at(surreal_url, &db_name);
                    client.fill_from(&store).await.expect("fill surreal");
                    client
                }
            };
            store.with_vector_route(VectorRoute::Surreal(client))
        }
    };

    let card = case["card"].as_str().unwrap();
    let blocks = match card {
        "missing_message" => None,
        _ => Some(cards[if card == "no_token" { "pending" } else { card }].clone()),
    };
    let (slack_url, mut slack) = fake_slack(blocks).await;
    let mut state = state_with(Some(store), Some(OWNER_TOKEN));
    state.split_settle = Arc::new(SplitSettle {
        enabled: true,
        slack_token: (card != "no_token").then(|| "xoxb-test".to_owned()),
        slack_api: slack_url,
        merge_timeout,
    });
    state.cfg = Arc::new(crate::config::BoringConfig {
        note_lang: match case["lang"].as_str().unwrap() {
            "en" => crate::config::NoteLang::En,
            _ => crate::config::NoteLang::Ko,
        },
        ..Default::default()
    });
    let router = build_router(state);

    let headers: Vec<(&str, &str)> = case["headers"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str().unwrap()))
        .collect();
    let (status, body) = call(
        &router,
        "POST",
        "/repairs/split-subjects",
        &headers,
        case["body_in"].as_str().unwrap(),
    )
    .await;
    held.release().await;

    let want_status = u16::try_from(case["status"].as_u64().unwrap()).unwrap();
    let want_body = case["body"].as_str().unwrap();
    let label = format!(
        "{name} on {}",
        if backend == Backend::Pg {
            "pg"
        } else {
            "surreal"
        }
    );
    assert_eq!(
        status.as_u16(),
        want_status,
        "{label}: status, body {}",
        String::from_utf8_lossy(&body)
    );
    if fault == Fault::None && !case["detail_free"].as_bool().unwrap() {
        assert_eq!(
            String::from_utf8_lossy(&body),
            want_body,
            "{label}: body bytes"
        );
    } else {
        let got: Value = serde_json::from_slice(&body).unwrap();
        let want: Value = serde_json::from_str(want_body).unwrap();
        // The card button reads `error` into the row's reason, so it must be the door's own word.
        assert_eq!(got["error"], want["error"], "{label}: error");
        if fault != Fault::None || case["detail_free"].as_bool().unwrap() {
            let detail = got["detail"].as_str().unwrap_or_default();
            assert!(!detail.is_empty(), "{label}: a detail, got {got}");
        }
    }

    let mut expected = 0;
    for key in ["history", "update"] {
        if !case[key].is_null() {
            expected += 1;
        }
    }
    let mut seen_history = None;
    let mut seen_update = None;
    for _ in 0..expected {
        match tokio::time::timeout(CASE_WAIT, slack.recv()).await {
            Ok(Some(Slack::History(params))) => seen_history = Some(params),
            Ok(Some(Slack::Update(body))) => seen_update = Some(body),
            _ => panic!("{label}: Slack saw fewer than {expected} calls"),
        }
    }
    if let Ok(Some(_)) = tokio::time::timeout(QUIET, slack.recv()).await {
        panic!("{label}: Slack saw more than {expected} calls");
    }
    match (case["history"].is_null(), &seen_history) {
        (true, None) => {}
        (false, Some(params)) => {
            let mut want = as_strings(&case["history"]);
            want.insert("inclusive".to_owned(), "true".to_owned());
            assert_eq!(params, &want, "{label}: history read");
        }
        _ => panic!("{label}: history read differs from the record"),
    }
    match (case["update"].is_null(), &seen_update) {
        (true, None) => {}
        (false, Some(body)) => assert_eq!(body, &case["update"], "{label}: chat.update"),
        _ => panic!("{label}: chat.update differs from the record"),
    }

    if fault == Fault::Stalls {
        // The merge outlived its deadline and runs on: wait for it to end (it logs one line).
        tokio::time::timeout(CASE_WAIT, super::split_settle::late_merge_ended())
            .await
            .expect("the late merge never ended");
    }
    super::http::reread_idle().await;
    if backend == Backend::Pg {
        let merged = want_status == 202;
        let (claims, blanked): (i64, i64) = {
            let row = db
                .query_one(
                    "select (select count(*) from claim), (select count(*) from document where sha = '')",
                    &[],
                )
                .await
                .unwrap();
            (row.get(0), row.get(1))
        };
        if merged {
            // The reread that follows blanks nothing and re-reads an empty vault: only the
            // merge's own deletes are certain, and they are the golden's deleted_rows.
            let deleted = case["reread"]["deleted_rows"].as_i64().unwrap();
            assert!(claims <= 18 - deleted, "{label}: {claims} claim rows left");
        } else if fault == Fault::Stalls {
            // The door's engine merge committed after its client hung up; so does this one.
            assert!(claims < 18, "{label}: the late merge did not commit");
        } else {
            assert_eq!(
                (claims, blanked),
                (18, 0),
                "{label}: a refused merge changed rows"
            );
        }
        let events: i64 = db
            .query_one(
                "select count(*) from event_log where event_name = 'subject_merged'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        let counted = merged && !case["reread"].is_null();
        assert_eq!(
            events,
            i64::from(counted && case["reread_outcome"]["outcome"] == "done"),
            "{label}: subject_merged events"
        );
    }
    drop(db);
    admin(admin_dsn)
        .await
        .batch_execute(&format!("DROP DATABASE {db_name} WITH (FORCE)"))
        .await
        .ok();
}

async fn replay(backend: Backend) {
    let Some(admin_dsn) = dsn() else {
        eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
        return;
    };
    let surreal_url = std::env::var("BORING_TEST_SURREAL_URL").unwrap_or_default();
    if backend == Backend::Surreal && surreal_url.is_empty() {
        eprintln!("SKIP: BORING_TEST_SURREAL_URL not set");
        return;
    }
    let golden: Value = serde_json::from_str(GOLDEN).unwrap();
    let mut replayed = 0;
    for case in golden["route"].as_array().unwrap() {
        // The reread outcome the door was told is scripted there; here the real reread decides, and
        // the failed-reread rows are compared as pure folds in `split_card`.
        if case["name"] == "reread_failed" {
            continue;
        }
        run_case(backend, &admin_dsn, &surreal_url, case, &golden["cards"]).await;
        replayed += 1;
    }
    eprintln!(
        "PASS settle {} {replayed} cases",
        if backend == Backend::Pg {
            "pg"
        } else {
            "surreal"
        }
    );
}

#[tokio::test]
async fn settle_answers_and_settles_like_the_door_on_pg() {
    replay(Backend::Pg).await;
}

#[tokio::test]
async fn settle_answers_and_settles_like_the_door_on_surreal() {
    replay(Backend::Surreal).await;
}

/// Off (the default) the route is what it was: the `row` is none of its business, the 202 has the
/// engine's four keys, and nothing is queued.
#[tokio::test]
async fn without_the_switch_the_row_is_ignored_and_the_body_is_the_engines() {
    let Some(admin_dsn) = dsn() else {
        eprintln!("SKIP: BORING_TEST_DATABASE_URL not set");
        return;
    };
    let db_name = unique("tsettle_off");
    let (_, case_dsn) = fresh_store(&admin_dsn, &db_name).await;
    let store = seeded_store(&case_dsn).await;
    let router = build_router(state_with(Some(store), Some(OWNER_TOKEN)));
    let (status, body) = call(
        &router,
        "POST",
        "/repairs/split-subjects",
        &[],
        r#"{"subject":"mid","row":"not a row"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        String::from_utf8_lossy(&body),
        r#"{"subject":"mid","deleted_rows":2,"reread_notes":2,"owner_held":[]}"#
    );
    admin(&admin_dsn)
        .await
        .batch_execute(&format!("DROP DATABASE {db_name} WITH (FORCE)"))
        .await
        .ok();
}
