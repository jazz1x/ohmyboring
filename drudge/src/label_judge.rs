//! `drudge label-judge` — `scripts/label-recall.py --judge` as an engine subcommand.
//!
//! The nightly pass that asks the local model whether each injected recall hit would have helped,
//! and stores the verdict through the door. Same requests, same stdout lines, same exit code as
//! the Python script (the rollback behind `BORING_LABEL_RECALL_IMPL=python`); `--audit` and
//! `--report` stay Python, a person runs those by hand. `tests/maint_parity.rs` runs both.
//!
//! A judge call that fails is one missing label and one stderr line, never a failed run — that is
//! what the Python decided and what is copied here. A door call that fails ends the run: exit 1.

use crate::config::BoringConfig;
use crate::hook::Env;
use crate::hook::engine::Client;
use crate::hook::pyfmt::{J, head_chars, py_str, strip, truthy};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

const JUDGE: &str = "llm";
const ENDPOINT: &str = "search";
const VERDICTS: [&str; 3] = ["relevant", "irrelevant", "unsure"];
const EXCERPT_CHARS: usize = 1200;
const LABELS_SCANNED: i64 = 5000;
const DOOR_TIMEOUT: Duration = Duration::from_secs(10);
const JUDGE_TIMEOUT: Duration = Duration::from_secs(90);
const DEFAULT_LLM_BASE_URL: &str = "http://localhost:11434/v1";
const DEFAULT_LLM_MODEL: &str = "gemma4:12b";
const DEFAULT_API_KEY_ENV: &str = "BORING_LLM_API_KEY";

#[derive(Debug, Clone, Copy)]
pub struct Args {
    pub queries: i64,
    pub hits: i64,
    pub scan: i64,
    pub dry_run: bool,
}

/// `omb_env.llm_base_url()`, `llm_model()` and `llm_api_key()`: env, then boring.json's `llm`
/// block, then the default; on the host `host.docker.internal` reads as `localhost`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmSettings {
    pub base_url: String,
    pub model: String,
    pub api_key: String,
}

/// `_boring_llm().get("base_url")`: boring.json read as loose JSON, found the way Python finds
/// it; unreadable, not an object, or no string there reads as absent.
fn configured_base_url(env: &Env) -> Option<String> {
    let path = crate::hook::repo_table::discover_config(env)?;
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    doc.get("llm")?.get("base_url")?.as_str().map(str::to_owned)
}

impl LlmSettings {
    #[must_use]
    pub fn resolve(cfg: &BoringConfig, env: &Env) -> Self {
        let pick = |name: &str, configured: &str, default: &str| {
            env.nonempty(name)
                .or_else(|| Some(configured).filter(|c| !c.is_empty()))
                .unwrap_or(default)
                .to_owned()
        };
        // `cfg.llm.base_url` is the engine's own default (the in-container host) when the file
        // says nothing; Python's `_boring_llm().get("base_url")` is empty then, so ask the file.
        let configured = configured_base_url(env).unwrap_or_default();
        let mut base_url = pick("BORING_LLM_BASE_URL", &configured, DEFAULT_LLM_BASE_URL);
        if !env.in_container() {
            base_url = base_url.replace("host.docker.internal", "localhost");
        }
        let key_env = Some(cfg.llm.api_key_env.as_str())
            .filter(|k| !k.is_empty())
            .unwrap_or(DEFAULT_API_KEY_ENV);
        Self {
            base_url,
            model: pick("BORING_LLM_MODEL", &cfg.llm.model, DEFAULT_LLM_MODEL),
            api_key: env.nonempty(key_env).unwrap_or_default().to_owned(),
        }
    }
}

/// Where the notes the hits point at are read from: `$BORING_VAULT_DIR`, else `<home>/vault`.
fn vault_dir(env: &Env) -> PathBuf {
    env.nonempty("BORING_VAULT_DIR").map_or_else(
        || {
            let home = env
                .nonempty("BORING_HOME")
                .map_or_else(|| env.under_home("oh-my-boring"), str::to_owned);
            PathBuf::from(format!("{}/vault", home.trim_end_matches('/')))
        },
        PathBuf::from,
    )
}

struct Sample {
    query_log_id: Value,
    hit_index: usize,
    query: String,
    path: Value,
}

fn object<'a>(v: &'a Value, what: &str) -> Result<&'a serde_json::Map<String, Value>> {
    v.as_object()
        .with_context(|| format!("{what} is not an object"))
}

/// `(raw or {}).get("entries") or []`.
fn entries_of(raw: &Value) -> Result<Vec<Value>> {
    if !truthy(raw) {
        return Ok(Vec::new());
    }
    match object(raw, "engine reply")?.get("entries") {
        None => Ok(Vec::new()),
        Some(v) if !truthy(v) => Ok(Vec::new()),
        Some(Value::Array(a)) => Ok(a.clone()),
        Some(_) => bail!("engine reply entries is not a list"),
    }
}

fn key_of(id: &Value, hit_index: &Value) -> String {
    format!("{id}/{hit_index}")
}

/// `label_core.select_samples(..., judge="llm", endpoint="search")`: newest queries first,
/// skipping the hits the judge already ruled on.
fn select_samples(
    entries: &[Value],
    labels: &[Value],
    max_queries: i64,
    max_hits: i64,
) -> Result<Vec<Sample>> {
    let null = Value::Null;
    let mut seen: HashSet<String> = HashSet::new();
    for row in labels {
        let row = object(row, "label row")?;
        if row.get("judge").and_then(Value::as_str) == Some(JUDGE) {
            seen.insert(key_of(
                row.get("query_log_id").unwrap_or(&null),
                row.get("hit_index").unwrap_or(&null),
            ));
        }
    }
    let mut samples = Vec::new();
    let mut used_queries = 0;
    for entry in entries {
        let entry = object(entry, "query-log entry")?;
        if entry.get("endpoint").and_then(Value::as_str) != Some(ENDPOINT) {
            continue;
        }
        if used_queries >= max_queries {
            break;
        }
        let query = match entry.get("query") {
            None => "",
            Some(Value::String(s)) => strip(s),
            Some(v) if !truthy(v) => "",
            Some(_) => bail!("query-log query is not a string"),
        };
        if query.is_empty() {
            continue;
        }
        let paths: &[Value] = match entry.get("hit_paths") {
            None => &[],
            Some(Value::Array(a)) => a,
            Some(v) if !truthy(v) => &[],
            Some(_) => bail!("query-log hit_paths is not a list"),
        };
        let id = entry.get("id").unwrap_or(&null);
        let mut picked = 0;
        for (index, path) in paths.iter().enumerate() {
            if picked >= max_hits {
                break;
            }
            if seen.contains(&key_of(id, &Value::from(index))) {
                continue;
            }
            samples.push(Sample {
                query_log_id: id.clone(),
                hit_index: index,
                query: query.to_owned(),
                path: path.clone(),
            });
            picked += 1;
        }
        if picked > 0 {
            used_queries += 1;
        }
    }
    Ok(samples)
}

/// `label_core.judge_prompt`.
fn judge_prompt(query: &str, excerpt: &str) -> String {
    format!(
        "A memory system injected the note below into a session because of the prompt below.\n\
         Answer one question: would reading this note have helped answer that prompt?\n\n\
         PROMPT:\n\"\"\"\n{}\n\"\"\"\n\n\
         INJECTED NOTE:\n\"\"\"\n{}\n\"\"\"\n\n\
         Reply with JSON only: {{\"verdict\": \"relevant\"|\"irrelevant\"|\"unsure\", \"why\": \"<12 words>\"}}\n\
         \"relevant\" = it addresses the prompt's subject or would inform the answer.\n\
         \"irrelevant\" = a reader chasing this prompt gains nothing from it.\n\
         \"unsure\" = genuinely borderline; do not use it to avoid deciding.",
        strip(query),
        strip(excerpt)
    )
}

/// `label_core.parse_verdict`: `None` when the model did not answer the question asked.
fn parse_verdict(payload: Option<&Value>) -> Option<&'static str> {
    let raw = payload?.as_object()?.get("verdict")?.as_str()?;
    let verdict = strip(raw).to_lowercase();
    VERDICTS.into_iter().find(|v| *v == verdict)
}

/// `read_excerpt`: the note body for a logged hit path, or `None` when it is gone. Logged paths
/// are engine-side or host-side; both end in the basename the local vault is keyed by.
fn read_excerpt(vault: &std::path::Path, path: &Value) -> Result<Option<String>> {
    let shown = py_str(path);
    let name = shown.rsplit('/').next().unwrap_or_default();
    let candidate = vault.join("wiki").join(name);
    if !candidate.is_file() {
        return Ok(None);
    }
    let bytes =
        std::fs::read(&candidate).with_context(|| format!("read {}", candidate.display()))?;
    let text = String::from_utf8_lossy(&bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let body = crate::steward::split_frontmatter(&text).map_or(text, |(_, body)| body);
    Ok(Some(head_chars(strip(&body), EXCERPT_CHARS)))
}

/// One chat completion with JSON forced. Any failure is one stderr line and no verdict.
async fn call_judge(client: &Client, prompt: &str, model: &str) -> Option<Value> {
    let payload = J::obj([
        ("model", J::str(model)),
        (
            "messages",
            J::Arr(vec![
                J::obj([
                    ("role", J::str("system")),
                    (
                        "content",
                        J::str("You emit only compact, valid JSON. No prose."),
                    ),
                ]),
                J::obj([("role", J::str("user")), ("content", J::str(prompt))]),
            ]),
        ),
        ("temperature", J::Int(0)),
        ("stream", J::Bool(false)),
        ("response_format", J::obj([("type", J::str("json_object"))])),
        ("reasoning_effort", J::str("none")),
    ]);
    let answer = async {
        let reply = client
            .post("/chat/completions", &payload)
            .await
            .map_err(|e| e.to_string())?;
        let content = reply
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .ok_or_else(|| "reply has no choices[0].message.content text".to_owned())?;
        serde_json::from_str::<Value>(content).map_err(|e| e.to_string())
    };
    match answer.await {
        Ok(v) => Some(v),
        Err(why) => {
            eprintln!("[label-recall] judge call failed: {why}");
            None
        }
    }
}

fn record_body(sample: &Sample, verdict: &str, model: &str) -> J {
    J::obj([
        ("query_log_id", J::from_value(&sample.query_log_id)),
        (
            "hit_index",
            J::Int(i64::try_from(sample.hit_index).unwrap_or(i64::MAX)),
        ),
        ("judge", J::str(JUDGE)),
        ("verdict", J::str(verdict)),
        ("model", J::str(model)),
        ("note", J::str("")),
    ])
}

/// Run the judge pass. `Ok(code)` is the process exit code; `Err` is a reply shape Python would
/// have crashed on (exit 1 with a traceback).
pub async fn run(args: Args, cfg: &BoringConfig, env: &Env) -> Result<i32> {
    let door = Client::new(&env.door_url(), DOOR_TIMEOUT, 1)
        .map_err(|e| anyhow::anyhow!("door client: {e}"))?;
    let entries = door.get(&format!("/query-log?limit={}", args.scan)).await;
    let labels = door
        .get(&format!("/recall-labels?limit={LABELS_SCANNED}"))
        .await;
    let (entries, labels) = match (entries, labels) {
        (Ok(e), Ok(l)) => (entries_of(&e)?, entries_of(&l)?),
        (Err(failure), _) | (Ok(_), Err(failure)) => {
            eprintln!("[label-recall] engine unreachable: {failure}");
            return Ok(1);
        }
    };
    let samples = select_samples(&entries, &labels, args.queries, args.hits)?;
    if samples.is_empty() {
        println!("[label-recall] nothing unlabelled in the scanned window");
        return Ok(0);
    }
    let llm = LlmSettings::resolve(cfg, env);
    let judge = Client::new(&llm.base_url, JUDGE_TIMEOUT, 0)
        .map_err(|e| anyhow::anyhow!("judge client: {e}"))?
        .with_bearer(Some(llm.api_key.clone()).filter(|k| !k.is_empty()));
    let vault = vault_dir(env);
    let (mut stored, mut skipped) = (0, 0);
    for sample in &samples {
        let Some(excerpt) = read_excerpt(&vault, &sample.path)? else {
            println!(
                "[label-recall] skip (note missing): {}",
                py_str(&sample.path)
            );
            skipped += 1;
            continue;
        };
        let answer = call_judge(&judge, &judge_prompt(&sample.query, &excerpt), &llm.model).await;
        let id = py_str(&sample.query_log_id);
        let Some(verdict) = parse_verdict(answer.as_ref()) else {
            println!("[label-recall] skip (unparseable verdict): q{id}");
            skipped += 1;
            continue;
        };
        if args.dry_run {
            println!("  would label q{id}#{} -> {verdict}", sample.hit_index);
            continue;
        }
        match door
            .post("/recall-labels", &record_body(sample, verdict, &llm.model))
            .await
        {
            Ok(_) => stored += 1,
            Err(failure) => {
                eprintln!("[label-recall] engine unreachable: {failure}");
                return Ok(1);
            }
        }
    }
    println!(
        "[label-recall] judged {stored}, skipped {skipped}, sampled {} (cap {} queries x {} hits of {} scanned)",
        samples.len(),
        args.queries,
        args.hits,
        entries.len()
    );
    Ok(0)
}
