use crate::config::BoringConfig;
use crate::hook::{Env, Outcome, events};
use crate::ingest::slugify;
use crate::label_judge::LlmSettings;
use crate::vault::split_frontmatter;
use crate::worker::{lock, mirror};
use crate::{hook::markers, steward};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const COMPONENT: &str = "entity-curator";
const MAX_PICKS: usize = 4;
const EXCERPT_CHARS: usize = 1500;
const ATTACH_RANK: usize = 3;
const MAX_CANDIDATES: usize = 10;
const ENGINE_TIMEOUT: Duration = Duration::from_secs(120);
const MODEL_TIMEOUT: Duration = Duration::from_secs(180);
const RECORD_TIMEOUT: Duration = Duration::from_secs(10);
const WAIT_SECS: u64 = 24 * 60 * 60;

enum Fault {
    Stop(String),
    Note(String),
    Unknown(String),
    Broken(String),
}

enum PostError {
    Status(u16),
    Other(String),
}

impl PostError {
    fn text(&self, what: &str) -> String {
        match self {
            Self::Status(code) => format!("{what}: HTTP {code}"),
            Self::Other(why) => format!("{what}: {why}"),
        }
    }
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

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    last: u64,
    #[serde(default)]
    waiting: BTreeMap<u64, u64>,
}

struct Curator {
    client: reqwest::Client,
    door: String,
    sink: String,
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
    ) -> Result<Value, PostError> {
        let mut request = self.client.post(url).timeout(timeout).json(body);
        if !key.is_empty() {
            request = request.bearer_auth(key);
        }
        let other = |e: reqwest::Error| PostError::Other(e.without_url().to_string());
        let reply = request.send().await.map_err(other)?;
        if !reply.status().is_success() {
            return Err(PostError::Status(reply.status().as_u16()));
        }
        reply.json().await.map_err(other)
    }

    async fn entity(&self, arguments: Value) -> Result<Value, Fault> {
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "entity", "arguments": arguments},
        });
        let url = format!("{}/mcp", self.door);
        let mut reply = self
            .post(url, &body, "", ENGINE_TIMEOUT)
            .await
            .map_err(|e| Fault::Stop(e.text("entity")))?;
        if let Some(error) = reply.get("error") {
            let message = error.get("message").and_then(Value::as_str).unwrap_or("");
            let text = format!("entity: {error}");
            return Err(match error.get("code").and_then(Value::as_i64) {
                Some(-32602) if message.contains("no note with source_path") => {
                    Fault::Unknown(text)
                }
                Some(-32603) => Fault::Broken(text),
                _ => Fault::Stop(text),
            });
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
            .await
            .map_err(|e| match e {
                PostError::Status(400..=499) if !matches!(e, PostError::Status(408 | 429)) => {
                    Fault::Note(e.text("model"))
                }
                _ => Fault::Stop(e.text("model")),
            })?;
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

    async fn record(&self, event: &str, fields: &[(&str, Value)]) -> Result<(), String> {
        let status = if event == "proposed" { "ok" } else { event };
        events::send_to_engine(
            &self.client,
            &self.sink,
            (COMPONENT, event, status),
            fields,
            RECORD_TIMEOUT,
        )
        .await
    }
}

fn wiki_notes(wiki: &Path) -> Result<BTreeMap<u64, PathBuf>> {
    let mut notes = BTreeMap::new();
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
            notes.insert(number, path);
        }
    }
    Ok(notes)
}

fn read_state(path: &Path) -> Result<Option<State>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let state = serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some(state))
}

fn write_state(path: &Path, state: &State) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string(state).context("encode the state")?;
    std::fs::write(&tmp, text)
        .and_then(|()| std::fs::rename(&tmp, path))
        .with_context(|| format!("write {}", path.display()))
}

fn seconds_since_epoch(time: SystemTime) -> Result<u64> {
    Ok(time
        .duration_since(UNIX_EPOCH)
        .context("a time before 1970")?
        .as_secs())
}

struct Pass {
    curator: Curator,
    state_path: PathBuf,
    state: State,
    tally: Tally,
}

impl Pass {
    async fn note(&mut self, number: u64, path: Option<&Path>, wiki: &Path) -> Result<()> {
        let path = path.map_or_else(
            || wiki.join(format!("wiki-{number:011}.md")),
            Path::to_path_buf,
        );
        let source_path = path.to_string_lossy();
        let started = Instant::now();
        let looked = self.curator.look(&path, &source_path).await;
        let mut stop = None;
        let (event, mut fields) = match looked {
            Ok(fields) => ("proposed", fields),
            Err(Fault::Note(why)) => ("failed", vec![("error", json!(why))]),
            Err(Fault::Stop(why)) => {
                stop = Some(why.clone());
                ("failed", vec![("error", json!(why))])
            }
            Err(fault @ (Fault::Unknown(_) | Fault::Broken(_))) => {
                let born = match self.state.waiting.get(&number) {
                    Some(born) => *born,
                    None => seconds_since_epoch(
                        std::fs::metadata(&path)
                            .and_then(|m| m.modified())
                            .with_context(|| format!("age of {}", path.display()))?,
                    )?,
                };
                if seconds_since_epoch(SystemTime::now())?.saturating_sub(born) < WAIT_SECS {
                    self.state.waiting.insert(number, born);
                    return self.advance(number);
                }
                match fault {
                    Fault::Broken(why) => ("failed", vec![("error", json!(why))]),
                    Fault::Unknown(why) | Fault::Stop(why) | Fault::Note(why) => {
                        ("skipped", vec![("error", json!(why))])
                    }
                }
            }
        };
        let took = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let about = [
            ("source_path", json!(source_path)),
            ("model", json!(self.curator.llm.model)),
            ("took_ms", json!(took)),
        ];
        fields.extend(about.clone());
        let mut accepted = self.curator.record(event, &fields).await;
        if stop.is_none()
            && let Err(e) = &accepted
        {
            let why = format!("the engine did not accept the record: {e}");
            let mut row = vec![("error", json!(why))];
            row.extend(about);
            accepted = self.curator.record("failed", &row).await;
            stop = Some(why);
        }
        if let Some(why) = stop {
            let unrecorded = accepted
                .err()
                .map(|e| format!("; the failed row was not accepted: {e}"))
                .unwrap_or_default();
            anyhow::bail!("stopped at wiki note {number}: {why}{unrecorded}");
        }
        match event {
            "proposed" => self.tally.proposed += 1,
            "skipped" => self.tally.skipped += 1,
            _ => self.tally.failed += 1,
        }
        self.state.waiting.remove(&number);
        self.advance(number)
    }

    fn advance(&mut self, number: u64) -> Result<()> {
        self.state.last = self.state.last.max(number);
        write_state(&self.state_path, &self.state)
    }
}

async fn tick(env: &Env, cfg: &BoringConfig, limit: usize, out: &mut Outcome) -> Result<()> {
    anyhow::ensure!(
        env.in_container(),
        "runs only inside the container (BORING_IN_CONTAINER is not set): note paths on a host do \
         not match the engine's"
    );
    let sink = events::sink_url(env)
        .filter(|_| env.nonempty("BORING_EVENT_ISOLATED_LOG").is_none())
        .context(
            "sending events to the engine is off (BORING_EVENT_SINK, BORING_EVENT_DB_MIRROR or \
             BORING_EVENT_ISOLATED_LOG), so nothing can be recorded",
        )?;
    let env = mirror::view_of(env);
    let _held = match lock::acquire_file(&env, "curate.lock").map_err(|c| anyhow::anyhow!(c.0))? {
        Ok(held) => held,
        Err(why) => {
            out.stdout = format!("curate: {why}; nothing done\n");
            return Ok(());
        }
    };
    let wiki = steward::wiki_dir(None, &|name| env.get(name).map(str::to_owned))?;
    let notes = wiki_notes(&wiki)?;
    let state_path = markers::mark_dir(&env).join("curate.json");
    let Some(state) = read_state(&state_path)? else {
        out.stdout = match notes.keys().next_back() {
            Some(&newest) => {
                let first = State {
                    last: newest,
                    waiting: BTreeMap::new(),
                };
                write_state(&state_path, &first)?;
                format!("curate: first run, starting after wiki note {newest}\n")
            }
            None => "curate: no wiki notes yet\n".to_owned(),
        };
        return Ok(());
    };
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("http client")?;
    let queue: Vec<u64> = state
        .waiting
        .keys()
        .copied()
        .chain(
            notes
                .keys()
                .copied()
                .filter(|n| *n > state.last)
                .take(limit),
        )
        .collect();
    let mut pass = Pass {
        curator: Curator {
            client,
            door: env.door_url().trim_end_matches('/').to_owned(),
            sink,
            llm: LlmSettings::resolve(cfg, &env),
        },
        state_path,
        state,
        tally: Tally::default(),
    };
    for number in queue {
        pass.note(number, notes.get(&number).map(PathBuf::as_path), &wiki)
            .await?;
    }
    out.stdout = format!(
        "curate: proposed={} skipped={} failed={} waiting={} last={}\n",
        pass.tally.proposed,
        pass.tally.skipped,
        pass.tally.failed,
        pass.state.waiting.len(),
        pass.state.last
    );
    Ok(())
}

pub async fn run(env: &Env, cfg: &BoringConfig, limit: usize) -> Outcome {
    let mut out = Outcome::default();
    if let Err(e) = tick(env, cfg, limit, &mut out).await {
        out.warn(&format!("curate: {e:#}"));
        out.exit = 1;
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use axum::extract::State as Shared;
    use axum::http::{StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use axum::{Json, Router, routing::post};
    use std::process::Command;
    use std::sync::{Arc, Mutex, MutexGuard};

    const SLUGS: [&str; 12] = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
        "juliet", "kilo", "lima",
    ];

    #[derive(Default)]
    struct Fake {
        prompts: Vec<String>,
        bodies: Vec<Value>,
        events: Vec<Value>,
        requests: usize,
        replies: Vec<String>,
        chat_statuses: Vec<u16>,
        events_status: Option<u16>,
        events_delay: Duration,
        unknown: Vec<String>,
        broken: Vec<String>,
        candidates: Option<usize>,
        redirect_mcp: Option<String>,
        redirect_chat: Option<String>,
    }

    type Handle = Arc<Mutex<Fake>>;

    fn redirect(to: &str) -> Response {
        (
            StatusCode::TEMPORARY_REDIRECT,
            [(header::LOCATION, to.to_owned())],
        )
            .into_response()
    }

    async fn mcp(Shared(handle): Shared<Handle>, Json(body): Json<Value>) -> Response {
        let mut fake = handle.lock().unwrap();
        fake.requests += 1;
        if let Some(to) = &fake.redirect_mcp {
            return redirect(to);
        }
        let args = &body["params"]["arguments"];
        let error = |code: i64, message: &str| {
            Json(json!({"jsonrpc": "2.0", "id": 1, "error": {"code": code, "message": message}}))
                .into_response()
        };
        let content = if let Some(name) = args["name"].as_str() {
            json!({"found": true, "note_count": if name.starts_with("fresh") { 1 } else { 7 }})
        } else {
            let path = args["source_path"].as_str().unwrap();
            if fake.unknown.iter().any(|n| path.ends_with(n)) {
                return error(-32602, "entity: no note with source_path \"x\"");
            }
            if fake.broken.iter().any(|n| path.ends_with(n)) {
                return error(-32603, "entity: store read failed");
            }
            let candidates: Vec<Value> = SLUGS
                .iter()
                .take(fake.candidates.unwrap_or(10))
                .zip((0_i32..).map(|i| 0.99 - f64::from(i) / 100.0))
                .map(|(slug, score)| json!({"slug": slug, "score": score}))
                .collect();
            json!({"candidates": candidates})
        };
        Json(json!({"jsonrpc": "2.0", "id": 1, "result": {"structuredContent": content}}))
            .into_response()
    }

    async fn chat(Shared(handle): Shared<Handle>, Json(body): Json<Value>) -> Response {
        let mut fake = handle.lock().unwrap();
        fake.requests += 1;
        if let Some(to) = &fake.redirect_chat {
            return redirect(to);
        }
        let prompt = body["messages"][0]["content"].as_str().unwrap().to_owned();
        let same = prompt.starts_with("Below are NEW");
        fake.prompts.push(prompt);
        fake.bodies.push(body);
        if !fake.chat_statuses.is_empty() {
            return StatusCode::from_u16(fake.chat_statuses.remove(0))
                .unwrap()
                .into_response();
        }
        let reply = if !fake.replies.is_empty() {
            fake.replies.remove(0)
        } else if same {
            json!({"same": [
                {"new": "fresh-name", "existing": "bravo"},
                {"new": "fresh-name", "existing": "nowhere"},
                {"new": "old", "existing": "alpha"},
            ]})
            .to_string()
        } else {
            "Sure: {\"picks\": [\"delta\", \"charlie\", \"nowhere\"]}".to_owned()
        };
        Json(json!({"choices": [{"message": {"content": reply}}]})).into_response()
    }

    async fn event(Shared(handle): Shared<Handle>, Json(body): Json<Value>) -> Response {
        let (status, delay) = {
            let mut fake = handle.lock().unwrap();
            fake.requests += 1;
            fake.events.push(body);
            (fake.events_status.unwrap_or(200), fake.events_delay)
        };
        tokio::time::sleep(delay).await;
        StatusCode::from_u16(status).unwrap().into_response()
    }

    async fn serve() -> (String, Handle) {
        let handle = Handle::default();
        let app = Router::new()
            .route("/mcp", post(mcp))
            .route("/v1/chat/completions", post(chat))
            .route("/events", post(event))
            .with_state(handle.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, handle)
    }

    struct Scene {
        tmp: tempfile::TempDir,
        env: Env,
        cfg: BoringConfig,
        handle: Handle,
        url: String,
    }

    impl Scene {
        async fn new() -> Self {
            let (url, handle) = serve().await;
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
                ("BORING_IN_CONTAINER", "1"),
            ])
            .with_host_mount(tmp.path().join("host").to_str().unwrap());
            let mut cfg = BoringConfig::default();
            cfg.llm.model = "stand-in".to_owned();
            Self {
                tmp,
                env,
                cfg,
                handle,
                url,
            }
        }

        fn fake(&self) -> MutexGuard<'_, Fake> {
            self.handle.lock().unwrap()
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

        fn state_file(&self) -> PathBuf {
            markers::mark_dir(&mirror::view_of(&self.env)).join("curate.json")
        }

        fn state(&self) -> State {
            read_state(&self.state_file()).unwrap().unwrap()
        }

        fn waiting(&self) -> Vec<u64> {
            self.state().waiting.into_keys().collect()
        }

        async fn started(&self) {
            self.note(1, "[]");
            assert_eq!(self.pass().await.exit, 0);
        }

        async fn pass(&self) -> Outcome {
            run(&self.env, &self.cfg, 20).await
        }

        fn events(&self) -> Vec<Value> {
            self.fake().events.clone()
        }

        fn kinds(&self) -> Vec<String> {
            self.events()
                .iter()
                .map(|e| e["event"].as_str().unwrap().to_owned())
                .collect()
        }

        fn spool(&self) -> PathBuf {
            PathBuf::from(events::spool_path(&self.env))
        }
    }

    #[tokio::test]
    async fn the_first_run_only_notes_the_newest_number() {
        let scene = Scene::new().await;
        scene.note(3, "[]");
        scene.note(5, "[]");
        let out = scene.pass().await;
        assert_eq!(out.exit, 0, "{}", out.stderr);
        assert_eq!(scene.state().last, 5);
        assert_eq!(scene.fake().requests, 0);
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
        assert_eq!(
            event["otel"]["attributes"]["would_attach"],
            json!(["charlie"])
        );
        let bodies = &scene.fake().bodies;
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
        assert_eq!(scene.state().last, 3);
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
        assert_eq!(out.stderr.lines().count(), 1, "{}", out.stderr);
        assert_eq!(scene.state().last, 1);
        assert_eq!(scene.kinds(), ["failed"]);
    }

    #[tokio::test]
    async fn a_record_the_engine_refuses_keeps_the_number_and_spools_nothing() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        scene.note(3, "[]");
        scene.fake().events_status = Some(500);
        let out = scene.pass().await;
        assert_eq!(out.exit, 1, "{}", out.stdout);
        assert_eq!(out.stderr.lines().count(), 1, "{}", out.stderr);
        assert_eq!(scene.state().last, 1);
        assert_eq!(scene.kinds(), ["proposed", "failed"]);
        assert!(!scene.spool().exists());
    }

    #[tokio::test]
    async fn a_slow_engine_gets_one_row_and_the_number_moves() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        scene.fake().events_delay = Duration::from_millis(800);
        let out = scene.pass().await;
        assert_eq!(out.exit, 0, "{}", out.stderr);
        assert_eq!(scene.kinds(), ["proposed"]);
        assert_eq!(scene.state().last, 2);
        assert!(!scene.spool().exists());
    }

    #[tokio::test]
    async fn sending_turned_off_stops_at_the_start() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        let env = scene.env.with_var("BORING_EVENT_SINK", "spool");
        let out = run(&env, &scene.cfg, 20).await;
        assert_eq!(out.exit, 1);
        assert!(out.stderr.contains("BORING_EVENT_SINK"), "{}", out.stderr);
        assert_eq!(scene.state().last, 1);
        assert_eq!(scene.fake().requests, 0);
    }

    #[tokio::test]
    async fn an_unknown_note_waits_and_is_proposed_once_indexed() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        scene.note(3, "[]");
        scene.fake().unknown = vec!["wiki-00000000002.md".to_owned()];
        let out = scene.pass().await;
        assert_eq!(out.exit, 0, "{}", out.stderr);
        assert_eq!(scene.kinds(), ["proposed"]);
        assert_eq!(scene.waiting(), [2]);
        assert_eq!(scene.state().last, 3);
        scene.fake().unknown.clear();
        assert_eq!(scene.pass().await.exit, 0);
        assert_eq!(scene.kinds(), ["proposed", "proposed"]);
        let path = scene.events()[1]["source_path"].clone();
        assert!(path.as_str().unwrap().ends_with("wiki-00000000002.md"));
        assert_eq!(scene.waiting().len(), 0);
    }

    #[tokio::test]
    async fn a_note_still_unknown_after_a_day_is_recorded_and_dropped() {
        let scene = Scene::new().await;
        scene.started().await;
        for number in [2, 3] {
            let path = scene.note(number, "[]");
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_hours(25))
                .unwrap();
        }
        scene.fake().unknown = vec!["wiki-00000000002.md".to_owned()];
        scene.fake().broken = vec!["wiki-00000000003.md".to_owned()];
        let out = scene.pass().await;
        assert_eq!(out.exit, 0, "{}", out.stderr);
        assert_eq!(scene.kinds(), ["skipped", "failed"]);
        assert_eq!(scene.waiting().len(), 0);
        assert_eq!(scene.state().last, 3);
    }

    #[tokio::test]
    async fn a_broken_entity_read_waits_like_an_unknown_note() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        scene.fake().broken = vec!["wiki-00000000002.md".to_owned()];
        assert_eq!(scene.pass().await.exit, 0);
        assert_eq!(scene.events().len(), 0);
        assert_eq!(scene.waiting(), [2]);
    }

    #[tokio::test]
    async fn a_reply_that_is_not_json_does_not_block_the_next_note() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        scene.note(3, "[]");
        scene.fake().replies = vec!["I cannot tell.".to_owned()];
        let out = scene.pass().await;
        assert_eq!(out.exit, 0, "{}", out.stderr);
        assert_eq!(scene.kinds(), ["failed", "proposed"]);
        assert_eq!(scene.state().last, 3);
    }

    #[tokio::test]
    async fn a_model_400_on_one_note_does_not_block_the_next() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        scene.note(3, "[]");
        scene.fake().chat_statuses = vec![400];
        let out = scene.pass().await;
        assert_eq!(out.exit, 0, "{}", out.stderr);
        assert_eq!(scene.kinds(), ["failed", "proposed"]);
        assert_eq!(scene.state().last, 3);
    }

    #[tokio::test]
    async fn a_model_429_stops_and_keeps_the_number() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        scene.fake().chat_statuses = vec![429];
        assert_eq!(scene.pass().await.exit, 1);
        assert_eq!(scene.state().last, 1);
    }

    #[tokio::test]
    async fn outside_the_container_nothing_is_touched() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        let before = std::fs::read(scene.state_file()).unwrap();
        let env = scene.env.with_var("BORING_IN_CONTAINER", "0");
        let out = run(&env, &scene.cfg, 20).await;
        assert_eq!(out.exit, 1);
        assert!(out.stderr.contains("BORING_IN_CONTAINER"), "{}", out.stderr);
        assert_eq!(std::fs::read(scene.state_file()).unwrap(), before);
        assert!(!scene.tmp.path().join(".cache").exists());
        assert_eq!(scene.fake().requests, 0);
    }

    #[tokio::test]
    async fn a_broken_state_the_limit_and_extra_candidates() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        scene.note(3, "[]");
        scene.note(4, "[]");
        std::fs::write(scene.state_file(), "{broken").unwrap();
        let out = scene.pass().await;
        assert_eq!(out.exit, 1);
        assert_eq!(std::fs::read(scene.state_file()).unwrap(), b"{broken");
        assert_eq!(scene.fake().requests, 0);

        std::fs::write(scene.state_file(), r#"{"last":1}"#).unwrap();
        scene.fake().candidates = Some(12);
        scene.fake().unknown = vec!["wiki-00000000002.md".to_owned()];
        assert_eq!(run(&scene.env, &scene.cfg, 1).await.exit, 0);
        assert_eq!(scene.state().last, 2);
        assert_eq!(scene.events().len(), 0);
        assert_eq!(run(&scene.env, &scene.cfg, 1).await.exit, 0);
        assert_eq!(scene.state().last, 3);
        assert_eq!(scene.waiting(), [2]);
        assert_eq!(scene.events().len(), 1);
        assert_eq!(
            scene.events()[0]["candidates"].as_array().unwrap().len(),
            10
        );
        let prompt = scene.fake().prompts[0].clone();
        assert!(!prompt.contains("kilo") && !prompt.contains("lima"));
    }

    #[tokio::test]
    async fn redirects_are_not_followed_and_passwords_are_not_shown() {
        let scene = Scene::new().await;
        scene.started().await;
        scene.note(2, "[]");
        let (other, outside) = serve().await;
        let secret = |url: &str| url.replace("http://", "http://someone:s3cretpw@");
        let env = scene
            .env
            .with_var("BORING_DOOR_URL", &secret(&scene.url))
            .with_var("BORING_LLM_BASE_URL", &format!("{}/v1", secret(&scene.url)));
        let mut shown = String::new();

        scene.fake().redirect_chat = Some(format!("{other}/v1/chat/completions"));
        let out = run(&env, &scene.cfg, 20).await;
        assert_eq!(out.exit, 1, "{}", out.stdout);
        shown.push_str(&out.stderr);

        scene.fake().redirect_mcp = Some(format!("{other}/mcp"));
        let out = run(&env, &scene.cfg, 20).await;
        assert_eq!(out.exit, 1, "{}", out.stdout);
        shown.push_str(&out.stderr);

        let gone = env.with_var("BORING_DOOR_URL", "http://someone:s3cretpw@127.0.0.1:9");
        let out = run(&gone, &scene.cfg, 20).await;
        assert_eq!(out.exit, 1, "{}", out.stdout);
        shown.push_str(&out.stderr);

        assert_eq!(outside.lock().unwrap().requests, 0);
        assert!(!shown.contains("s3cretpw"), "{shown}");
        assert!(!Value::from(scene.events()).to_string().contains("s3cretpw"));
        assert_eq!(scene.state().last, 1);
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
        assert_eq!(outside.lock().unwrap().requests, 0);
        let fake = scene.fake();
        assert_eq!(fake.prompts.len(), 1);
        assert_eq!(fake.bodies[0]["model"], "stand-in");
    }

    #[tokio::test]
    async fn the_note_bytes_are_the_same_afterwards() {
        let scene = Scene::new().await;
        scene.started().await;
        let path = scene.note(2, "[old, fresh-name]");
        let before = std::fs::read(&path).unwrap();
        assert_eq!(scene.pass().await.exit, 0);
        assert_eq!(scene.kinds(), ["proposed"]);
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
        let sent = scene.fake().prompts[0].clone();
        let order = sent.rsplit_once("\n\nCANDIDATES: ").unwrap().1.to_owned();
        let mut sorted: Vec<&str> = order.split(", ").collect();
        assert_ne!(sorted, SLUGS[..10], "the prompt leans on the ranking");
        sorted.sort_unstable();
        assert_eq!(sorted, SLUGS[..10]);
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
        let _held = lock::acquire_file(&mirror::view_of(&scene.env), "curate.lock")
            .unwrap()
            .unwrap();
        let out = scene.pass().await;
        assert_eq!(out.exit, 0, "{}", out.stderr);
        assert_eq!(
            out.stdout,
            "curate: another tick holds the lock; nothing done\n"
        );
    }
}
