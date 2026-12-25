use crate::config::BoringConfig;
use crate::hook::{Env, Outcome, events};
use crate::ingest::slugify;
use crate::label_judge::LlmSettings;
use crate::vault::split_frontmatter;
use crate::worker::{lock, mirror};
use crate::{hook::markers, steward};
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const COMPONENT: &str = "entity-curator";
const MAX_PICKS: usize = 4;
const EXCERPT_CHARS: usize = 1500;
const ATTACH_RANK: usize = 3;
const MAX_CANDIDATES: usize = 10;
const ENGINE_TIMEOUT: Duration = Duration::from_secs(120);
const MODEL_TIMEOUT: Duration = Duration::from_secs(180);

enum Fault {
    Stop(String),
    Note(String),
    Unknown(String),
}

#[derive(Deserialize)]
struct Candidate {
    slug: String,
    score: f64,
}

#[derive(Deserialize)]
struct NoteConcepts {
    #[serde(default)]
    concepts: Option<Vec<String>>,
}

struct Note {
    title: String,
    excerpt: String,
    concepts: Vec<String>,
}

struct Curator {
    client: reqwest::Client,
    door: String,
    llm: LlmSettings,
}

#[derive(Default)]
struct Tally {
    proposed: usize,
    skipped: usize,
    failed: usize,
}

fn read_note(path: &Path) -> Result<Note, Fault> {
    let raw = std::fs::read_to_string(path).map_err(|e| Fault::Note(format!("read: {e}")))?;
    let text = raw.replace("\r\n", "\n").replace('\r', "\n");
    let (front, body) = split_frontmatter(&text).unwrap_or(("", &text));
    let title = front
        .lines()
        .find_map(|l| l.strip_prefix("title:"))
        .map_or("", |v| v.trim().trim_matches(['\'', '"']));
    let concepts = if front.trim().is_empty() {
        None
    } else {
        serde_yaml::from_str::<NoteConcepts>(front)
            .map_err(|e| Fault::Note(format!("frontmatter: {e}")))?
            .concepts
    };
    Ok(Note {
        title: title.to_owned(),
        excerpt: body.chars().take(EXCERPT_CHARS).collect(),
        concepts: concepts.unwrap_or_default(),
    })
}

fn pick_prompt(title: &str, excerpt: &str, slugs: &[&str]) -> String {
    format!(
        "Below is a note excerpt and candidate concept slugs (lowercase, separators removed). \
         Pick ONLY the concepts this note is substantially about (a topic it actually discusses). \
         Pick 0 to {MAX_PICKS}; precision matters more than coverage. Use only slugs from the list, \
         copied exactly. Answer with JSON only: {{\"picks\": [...]}}\n\nNOTE:\n\
         title: {title}\n\nbody (first {EXCERPT_CHARS} chars):\n{}\n\nCANDIDATES: {}",
        excerpt.trim(),
        slugs.join(", ")
    )
}

fn same_prompt(new_names: &[String], slugs: &[&str]) -> String {
    format!(
        "Below are NEW concept names and EXISTING concept slugs. For each new name, if one existing \
         slug means exactly the same thing, give that pair. A slug that is only similar or broader \
         is not the same. Copy names exactly. Answer with JSON only: \
         {{\"same\": [{{\"new\": ..., \"existing\": ...}}]}} with an empty list when none is the same.\
         \n\nNEW: {}\n\nEXISTING: {}",
        new_names.join(", "),
        slugs.join(", ")
    )
}

fn prompt_order<'a>(source_path: &str, candidates: &'a [Candidate]) -> Vec<&'a str> {
    let mut order: Vec<&str> = candidates.iter().map(|c| c.slug.as_str()).collect();
    order.sort_by_cached_key(|slug| Sha256::digest(format!("{source_path}\0{slug}")));
    order
}

fn reply_list(reply: &str, key: &str) -> Result<Vec<Value>, Fault> {
    let bad = |why: &str| Fault::Note(format!("model reply: {why}"));
    let (Some(start), Some(end)) = (reply.find('{'), reply.rfind('}')) else {
        return Err(bad("no JSON object"));
    };
    let span = reply
        .get(start..=end)
        .ok_or_else(|| bad("no JSON object"))?;
    let mut doc: Value = serde_json::from_str(span).map_err(|_| bad("not JSON"))?;
    match doc.get_mut(key).map(Value::take) {
        Some(Value::Array(items)) => Ok(items),
        _ => Err(bad(&format!("{key} is not a list"))),
    }
}

fn kept_picks(items: &[Value], slugs: &[&str]) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for slug in items.iter().filter_map(Value::as_str) {
        if slugs.contains(&slug) && !kept.iter().any(|k| k == slug) {
            kept.push(slug.to_owned());
        }
    }
    kept.truncate(MAX_PICKS);
    kept
}

fn kept_pairs(items: &[Value], new_names: &[String], slugs: &[&str]) -> Vec<Value> {
    let mut kept: Vec<Value> = Vec::new();
    for item in items {
        let new = item.get("new").and_then(Value::as_str);
        let existing = item.get("existing").and_then(Value::as_str);
        if let (Some(new), Some(existing)) = (new, existing)
            && new_names.iter().any(|n| n == new)
            && slugs.contains(&existing)
        {
            let pair = json!({"new": new, "existing": existing});
            if !kept.contains(&pair) {
                kept.push(pair);
            }
        }
    }
    kept
}

impl Curator {
    async fn post(
        &self,
        url: String,
        body: &Value,
        key: &str,
        timeout: Duration,
    ) -> Result<Value, Fault> {
        let mut request = self.client.post(&url).timeout(timeout).json(body);
        if !key.is_empty() {
            request = request.bearer_auth(key);
        }
        let stop = |e: reqwest::Error| Fault::Stop(format!("{url}: {e}"));
        let reply = request.send().await.map_err(stop)?;
        let reply = reply.error_for_status().map_err(stop)?;
        reply.json().await.map_err(stop)
    }

    async fn entity(&self, arguments: Value) -> Result<Value, Fault> {
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "entity", "arguments": arguments},
        });
        let url = format!("{}/mcp", self.door);
        let mut reply = self.post(url, &body, "", ENGINE_TIMEOUT).await?;
        if let Some(error) = reply.get("error") {
            let message = error.get("message").and_then(Value::as_str).unwrap_or("");
            let text = format!("entity: {error}");
            return Err(
                if error.get("code").and_then(Value::as_i64) == Some(-32602)
                    && message.contains("no note with source_path")
                {
                    Fault::Unknown(text)
                } else {
                    Fault::Stop(text)
                },
            );
        }
        match reply.pointer_mut("/result/structuredContent") {
            Some(content) => Ok(content.take()),
            None => Err(Fault::Stop("entity: no structuredContent".to_owned())),
        }
    }

    async fn ask(&self, prompt: &str) -> Result<String, Fault> {
        let body = json!({
            "model": self.llm.model,
            "messages": [{"role": "user", "content": prompt}],
            "reasoning_effort": "none",
            "temperature": 0,
        });
        let url = format!(
            "{}/chat/completions",
            self.llm.base_url.trim_end_matches('/')
        );
        let reply = self
            .post(url, &body, &self.llm.api_key, MODEL_TIMEOUT)
            .await?;
        let message = reply
            .pointer("/choices/0/message")
            .ok_or_else(|| Fault::Stop("model: no choices[0].message".to_owned()))?;
        Ok(message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned())
    }

    async fn look(
        &self,
        path: &Path,
        source_path: &str,
    ) -> Result<Vec<(&'static str, Value)>, Fault> {
        let note = read_note(path)?;
        let mut proposal = self.entity(json!({"source_path": source_path})).await?;
        let mut candidates: Vec<Candidate> = proposal
            .get_mut("candidates")
            .map(Value::take)
            .and_then(|c| serde_json::from_value(c).ok())
            .ok_or_else(|| Fault::Stop("entity: no candidates list".to_owned()))?;
        candidates.truncate(MAX_CANDIDATES);
        let mut new_names = Vec::new();
        for name in note.concepts.iter().filter(|n| !slugify(n).is_empty()) {
            let found = self.entity(json!({"name": name})).await?;
            if found.get("note_count").and_then(Value::as_u64) == Some(1) {
                new_names.push(name.clone());
            }
        }
        let order = prompt_order(source_path, &candidates);
        let mut picked = Vec::new();
        let mut same = Vec::new();
        if !order.is_empty() {
            let reply = self
                .ask(&pick_prompt(&note.title, &note.excerpt, &order))
                .await?;
            picked = kept_picks(&reply_list(&reply, "picks")?, &order);
            if !new_names.is_empty() {
                let reply = self.ask(&same_prompt(&new_names, &order)).await?;
                same = kept_pairs(&reply_list(&reply, "same")?, &new_names, &order);
            }
        }
        let would_attach: Vec<&String> = picked
            .iter()
            .filter(|p| {
                candidates
                    .iter()
                    .take(ATTACH_RANK)
                    .any(|c| c.slug == p.as_str())
            })
            .collect();
        let ranked: Vec<Value> = candidates
            .iter()
            .map(|c| json!({"slug": c.slug, "score": c.score}))
            .collect();
        Ok(vec![
            ("candidates", json!(ranked)),
            ("would_attach", json!(would_attach)),
            ("picked", json!(picked)),
            ("new_names", json!(new_names)),
            ("same", json!(same)),
        ])
    }
}

fn wiki_notes(wiki: &Path) -> Result<Vec<(u64, PathBuf)>> {
    let mut notes = Vec::new();
    let entries = std::fs::read_dir(wiki).with_context(|| format!("read {}", wiki.display()))?;
    for entry in entries {
        let path = entry
            .with_context(|| format!("read {}", wiki.display()))?
            .path();
        let number = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("wiki-")?.strip_suffix(".md"))
            .and_then(|n| n.parse::<u64>().ok());
        if let Some(number) = number {
            notes.push((number, path));
        }
    }
    notes.sort();
    Ok(notes)
}

fn read_last(state: &Path) -> Result<Option<u64>> {
    #[derive(Deserialize)]
    struct State {
        last: u64,
    }
    let text = match std::fs::read_to_string(state) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", state.display())),
    };
    let parsed: State =
        serde_json::from_str(&text).with_context(|| format!("parse {}", state.display()))?;
    Ok(Some(parsed.last))
}

fn write_last(state: &Path, last: u64) -> Result<()> {
    let tmp = state.with_extension("json.tmp");
    std::fs::write(&tmp, json!({"last": last}).to_string())
        .and_then(|()| std::fs::rename(&tmp, state))
        .with_context(|| format!("write {}", state.display()))
}

async fn tick(env: &Env, cfg: &BoringConfig, limit: usize, out: &mut Outcome) -> Result<()> {
    let _held = match lock::acquire_file(env, "curate.lock").map_err(|c| anyhow::anyhow!(c.0))? {
        Ok(held) => held,
        Err(why) => {
            out.stdout = format!("curate: {why}; nothing done\n");
            return Ok(());
        }
    };
    let wiki = steward::wiki_dir(None, &|name| env.get(name).map(str::to_owned))?;
    let notes = wiki_notes(&wiki)?;
    let state = markers::mark_dir(env).join("curate.json");
    let Some(mut last) = read_last(&state)? else {
        out.stdout = match notes.last() {
            Some((newest, _)) => {
                write_last(&state, *newest)?;
                format!("curate: first run, starting after wiki note {newest}\n")
            }
            None => "curate: no wiki notes yet\n".to_owned(),
        };
        return Ok(());
    };
    let curator = Curator {
        client: reqwest::Client::new(),
        door: env.door_url().trim_end_matches('/').to_owned(),
        llm: LlmSettings::resolve(cfg, env),
    };
    let after = last;
    let mut tally = Tally::default();
    for (number, path) in notes.iter().filter(|(n, _)| *n > after).take(limit) {
        let source_path = path.to_string_lossy();
        let started = Instant::now();
        let (event, status, mut fields, stopped) = match curator.look(path, &source_path).await {
            Ok(fields) => {
                tally.proposed += 1;
                ("proposed", "ok", fields, None)
            }
            Err(Fault::Unknown(why)) => {
                tally.skipped += 1;
                ("skipped", "skipped", vec![("error", json!(why))], None)
            }
            Err(Fault::Note(why)) => {
                tally.failed += 1;
                ("failed", "failed", vec![("error", json!(why))], None)
            }
            Err(Fault::Stop(why)) => {
                tally.failed += 1;
                (
                    "failed",
                    "failed",
                    vec![("error", json!(why))],
                    Some(why.clone()),
                )
            }
        };
        let took = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        fields.extend([
            ("source_path", json!(source_path)),
            ("model", json!(curator.llm.model)),
            ("took_ms", json!(took)),
        ]);
        events::append(env, COMPONENT, event, status, &fields, out)
            .await
            .context("record the event")?;
        if let Some(why) = stopped {
            anyhow::bail!("stopped at wiki note {number}: {why}");
        }
        write_last(&state, *number)?;
        last = *number;
    }
    out.stdout = format!(
        "curate: proposed={} skipped={} failed={} last={last}\n",
        tally.proposed, tally.skipped, tally.failed
    );
    Ok(())
}

pub async fn run(env: &Env, cfg: &BoringConfig, limit: usize) -> Outcome {
    let env = mirror::view_of(env);
    let mut out = Outcome::default();
    if let Err(e) = tick(&env, cfg, limit, &mut out).await {
        out.warn(&format!("curate: {e:#}"));
        out.exit = 1;
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use axum::{Json, Router, extract::State, routing::post};
    use std::process::Command;
    use std::sync::{Arc, Mutex};

    const SLUGS: [&str; 10] = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india", "juliet",
    ];

    #[derive(Default)]
    struct Seen {
        prompts: Vec<String>,
        bodies: Vec<Value>,
        events: Vec<Value>,
        entity_calls: usize,
    }

    #[derive(Clone)]
    struct Fake {
        seen: Arc<Mutex<Seen>>,
        replies: Arc<Mutex<Vec<String>>>,
    }

    async fn mcp(State(fake): State<Fake>, Json(body): Json<Value>) -> Json<Value> {
        fake.seen.lock().unwrap().entity_calls += 1;
        let args = &body["params"]["arguments"];
        let content = if let Some(name) = args["name"].as_str() {
            json!({"found": true, "note_count": if name.starts_with("fresh") { 1 } else { 7 }})
        } else {
            let candidates: Vec<Value> = SLUGS
                .iter()
                .zip([
                    0.99, 0.98, 0.97, 0.96, 0.95, 0.94, 0.93, 0.92, 0.91, 0.90_f64,
                ])
                .map(|(slug, score)| json!({"slug": slug, "score": score}))
                .collect();
            json!({"candidates": candidates})
        };
        Json(json!({"jsonrpc": "2.0", "id": 1, "result": {"structuredContent": content}}))
    }

    async fn chat(State(fake): State<Fake>, Json(body): Json<Value>) -> Json<Value> {
        let prompt = body["messages"][0]["content"].as_str().unwrap().to_owned();
        let same = prompt.starts_with("Below are NEW");
        let mut seen = fake.seen.lock().unwrap();
        seen.prompts.push(prompt);
        seen.bodies.push(body);
        drop(seen);
        let queued = {
            let mut replies = fake.replies.lock().unwrap();
            (!replies.is_empty()).then(|| replies.remove(0))
        };
        let reply = queued.unwrap_or_else(|| {
            if same {
                json!({"same": [
                    {"new": "fresh-name", "existing": "bravo"},
                    {"new": "fresh-name", "existing": "nowhere"},
                    {"new": "old", "existing": "alpha"},
                ]})
                .to_string()
            } else {
                "Sure: {\"picks\": [\"delta\", \"charlie\", \"nowhere\"]}".to_owned()
            }
        });
        Json(json!({"choices": [{"message": {"content": reply}}]}))
    }

    async fn record(State(fake): State<Fake>, Json(body): Json<Value>) -> Json<Value> {
        fake.seen.lock().unwrap().events.push(body);
        Json(json!({}))
    }

    async fn serve() -> (String, Fake) {
        let fake = Fake {
            seen: Arc::default(),
            replies: Arc::default(),
        };
        let app = Router::new()
            .route("/mcp", post(mcp))
            .route("/v1/chat/completions", post(chat))
            .route("/events", post(record))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, fake)
    }

    struct Scene {
        tmp: tempfile::TempDir,
        env: Env,
        cfg: BoringConfig,
        fake: Fake,
        url: String,
    }

    impl Scene {
        async fn new() -> Self {
            let (url, fake) = serve().await;
            let tmp = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(tmp.path().join("vault/wiki")).unwrap();
            let config = tmp.path().join("boring.json");
            std::fs::write(
                &config,
                json!({"llm": {"base_url": format!("{url}/v1")}}).to_string(),
            )
            .unwrap();
            let env = Env::from_pairs(&[
                ("HOME", tmp.path().to_str().unwrap()),
                (
                    "BORING_VAULT_DIR",
                    tmp.path().join("vault").to_str().unwrap(),
                ),
                ("BORING_DOOR_URL", &url),
                ("BORING_CONFIG", config.to_str().unwrap()),
                ("BORING_EVENT_SINK_TIMEOUT", "5"),
            ]);
            let mut cfg = BoringConfig::default();
            cfg.llm.model = "stand-in".to_owned();
            Self {
                tmp,
                env,
                cfg,
                fake,
                url,
            }
        }

        fn note(&self, number: u64, concepts: &str) -> PathBuf {
            let path = self
                .tmp
                .path()
                .join(format!("vault/wiki/wiki-{number:011}.md"));
            let body = "지어낸 문장 하나. ".repeat(300);
            std::fs::write(
                &path,
                format!(
                    "---\ntitle: \"Invented {number}\"\nconcepts: {concepts}\n---\n\n# h\n{body}\n"
                ),
            )
            .unwrap();
            path
        }

        fn last(&self) -> Option<u64> {
            read_last(&markers::mark_dir(&self.env).join("curate.json")).unwrap()
        }

        async fn started(&self) {
            self.note(1, "[]");
            assert_eq!(run(&self.env, &self.cfg, 20).await.exit, 0);
        }

        async fn pass(&self) -> Outcome {
            run(&self.env, &self.cfg, 20).await
        }

        fn events(&self) -> Vec<Value> {
            self.fake.seen.lock().unwrap().events.clone()
        }
    }

    #[tokio::test]
    async fn the_first_run_only_notes_the_newest_number() {
        let scene = Scene::new().await;
        scene.note(3, "[]");
        scene.note(5, "[]");
        let out = scene.pass().await;
        assert_eq!(out.exit, 0, "{}", out.stderr);
        assert_eq!(scene.last(), Some(5));
        let seen = scene.fake.seen.lock().unwrap();
        assert!(seen.prompts.is_empty() && seen.events.is_empty() && seen.entity_calls == 0);
    }

    #[tokio::test]
    async fn a_pick_ranked_fourth_is_picked_but_not_attached() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[old, fresh-name]");
        let out = scene.pass().await;
        assert_eq!(out.exit, 0, "{}", out.stderr);
        let event = &scene.events()[0];
        assert_eq!(event["component"], "entity-curator");
        assert_eq!(event["event"], "proposed");
        assert_eq!(event["picked"], json!(["delta", "charlie"]));
        assert_eq!(event["would_attach"], json!(["charlie"]));
        assert_eq!(event["new_names"], json!(["fresh-name"]));
        assert_eq!(
            event["same"],
            json!([{"new": "fresh-name", "existing": "bravo"}])
        );
        assert_eq!(event["candidates"][0]["slug"], "alpha");
        let bodies = &scene.fake.seen.lock().unwrap().bodies;
        assert_eq!(bodies[0]["model"], "stand-in");
        assert_eq!(bodies[0]["reasoning_effort"], "none");
        assert_eq!(bodies[0]["temperature"], 0);
        assert_eq!(bodies[0]["messages"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn two_runs_record_each_new_note_once() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        scene.note(3, "[]");
        assert_eq!(scene.pass().await.exit, 0);
        assert_eq!(scene.events().len(), 2);
        assert_eq!(scene.pass().await.exit, 0);
        assert_eq!(scene.events().len(), 2);
        assert_eq!(scene.last(), Some(3));
    }

    #[tokio::test]
    async fn an_unreachable_model_keeps_the_number_and_exits_one() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        scene.note(3, "[]");
        let env = scene
            .env
            .with_var("BORING_LLM_BASE_URL", "http://127.0.0.1:9/v1");
        let out = run(&env, &scene.cfg, 20).await;
        assert_eq!(out.exit, 1, "{}", out.stdout);
        assert_eq!(scene.last(), Some(1));
        let events = scene.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["event"], "failed");
    }

    #[tokio::test]
    async fn an_event_that_cannot_be_written_keeps_the_number() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        let env = scene
            .env
            .with_var("BORING_EVENT_SINK", "spool")
            .with_var("BORING_EVENT_LOG", scene.tmp.path().to_str().unwrap());
        assert_eq!(run(&env, &scene.cfg, 20).await.exit, 1);
        assert_eq!(scene.last(), Some(1));
    }

    #[tokio::test]
    async fn a_reply_that_is_not_json_does_not_block_the_next_note() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        scene.note(3, "[]");
        scene
            .fake
            .replies
            .lock()
            .unwrap()
            .push("I cannot tell.".to_owned());
        let out = scene.pass().await;
        assert_eq!(out.exit, 0, "{}", out.stderr);
        let events = scene.events();
        assert_eq!(events[0]["event"], "failed");
        assert_eq!(events[1]["event"], "proposed");
        assert_eq!(scene.last(), Some(3));
    }

    #[tokio::test]
    async fn distill_settings_do_not_move_the_model_address() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        let (other, outside) = serve().await;
        let env = scene
            .env
            .with_var("BORING_DISTILL_PROVIDER", "anthropic")
            .with_var("BORING_DISTILL_BASE_URL", &format!("{other}/v1"))
            .with_var("BORING_DISTILL_MODEL", "outside-model")
            .with_var("BORING_DISTILL_API_KEY", "not-a-key");
        let out = run(&env, &scene.cfg, 20).await;
        assert_eq!(out.exit, 0, "{}", out.stderr);
        assert_eq!(outside.seen.lock().unwrap().prompts.len(), 0);
        let seen = scene.fake.seen.lock().unwrap();
        assert_eq!(seen.prompts.len(), 1, "{}", scene.url);
        assert_eq!(seen.bodies[0]["model"], "stand-in");
    }

    #[tokio::test]
    async fn the_note_bytes_are_the_same_afterwards() {
        let scene = Scene::new().await;
        scene.started().await;
        let path = scene.note(2, "[old, fresh-name]");
        let before = std::fs::read(&path).unwrap();
        assert_eq!(scene.pass().await.exit, 0);
        assert_eq!(scene.events()[0]["event"], "proposed");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn the_prompt_is_the_one_entity_pick_builds() {
        const PY: &str = "import importlib.util, sys\n\
             spec = importlib.util.spec_from_file_location('entity_pick', sys.argv[1])\n\
             m = importlib.util.module_from_spec(spec)\n\
             spec.loader.exec_module(m)\n\
             text = open(sys.argv[2], encoding='utf-8').read()\n\
             sys.stdout.write(m.build_prompt(m.title_of(text), m.body_of(text)[:m.EXCERPT_CHARS], sys.argv[3].split(', ')))\n";
        let scene = Scene::new().await;
        scene.started().await;
        let path = scene.note(2, "[]");
        assert_eq!(scene.pass().await.exit, 0);
        let sent = scene.fake.seen.lock().unwrap().prompts[0].clone();
        let order = sent.rsplit_once("\n\nCANDIDATES: ").unwrap().1.to_owned();
        let mut sorted: Vec<&str> = order.split(", ").collect();
        assert_ne!(sorted, SLUGS, "the prompt leans on the ranking");
        sorted.sort_unstable();
        assert_eq!(sorted, SLUGS);
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/entity_pick.py");
        let python = Command::new("python3")
            .args(["-c", PY])
            .args([script.as_os_str(), path.as_os_str()])
            .arg(&order)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .output()
            .unwrap();
        assert!(
            python.status.success(),
            "{}",
            String::from_utf8_lossy(&python.stderr)
        );
        assert_eq!(sent, String::from_utf8(python.stdout).unwrap());
    }

    #[tokio::test]
    async fn a_held_lock_is_said_in_one_line() {
        let scene = Scene::new().await;
        let _held = lock::acquire_file(&scene.env, "curate.lock")
            .unwrap()
            .unwrap();
        let out = scene.pass().await;
        assert_eq!(out.exit, 0);
        assert_eq!(
            out.stdout,
            "curate: another tick holds the lock; nothing done\n"
        );
    }
}
