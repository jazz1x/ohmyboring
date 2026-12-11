//! `drudge hook rules` — `agents/claude-code/rules.py` + `agents/shared/rules_core.py`.
//!
//! Asks the door which standing rules fire on the prompt (`POST /rules/match`), prints them as
//! `additionalContext`, and records one `rule_fired` event per rule. A dead door is one stderr
//! line and an empty stdout.
//!
//! `BORING_RULES_MATCHER=python` (the old rollback that matched triggers client-side from
//! `GET /rules`) is not carried over: the engine has matched since the switch defaulted, and a
//! second matcher here would be a path nothing calls.

use super::engine::Client;
use super::pyfmt::{J, dumps, py_str, strip};
use super::recall::Knobs;
use super::{Crash, Env, Outcome, events, is_injection, parse_stdin, str_or_empty};
use serde_json::Value;
use std::time::Duration;

const HEADER: &str = "지켜야 할 규칙 (소유자가 바로잡은 것):";
const TIMEOUT: Duration = Duration::from_secs(2);

fn source_name(path: &str) -> &str {
    let base = path.rsplit('/').next().unwrap_or(path);
    base.strip_suffix(".md").unwrap_or(base)
}

/// Run the hook on one stdin payload.
pub async fn run(stdin: &str, env: &Env) -> Outcome {
    let mut out = Outcome::default();
    match run_inner(stdin, env, &mut out).await {
        Ok(()) => out,
        Err(crash) => Outcome::crashed(&crash),
    }
}

async fn run_inner(stdin: &str, env: &Env, out: &mut Outcome) -> Result<(), Crash> {
    // The Python rules hook imports recall, so a malformed RECALL_* knob kills it too.
    Knobs::from_env(env)?;
    let Some(data) = parse_stdin(stdin, "omb-rules", out)? else {
        return Ok(());
    };
    let prompt = str_or_empty(&data, "prompt")?;
    if is_injection(strip(prompt)) {
        return Ok(());
    }
    let Ok(client) = Client::new(&env.door_url(), TIMEOUT, 0) else {
        return Ok(());
    };
    let reply = match client
        .post("/rules/match", &J::obj([("prompt", J::str(prompt))]))
        .await
    {
        Ok(v) => v,
        Err(failure) => {
            out.warn(&format!("[omb-rules] rules fetch failed: {failure}"));
            return Ok(());
        }
    };
    let Some(payload) = reply.as_object() else {
        return Err(Crash("rules reply is not an object".to_owned()));
    };
    let hits: Vec<&Value> = payload
        .get("rules")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    if hits.is_empty() {
        return Ok(());
    }
    let mut lines = vec![HEADER.to_owned()];
    for r in &hits {
        let rule = r.get("rule").map_or_else(|| "None".to_owned(), py_str);
        let source = r.get("source_path").and_then(Value::as_str).unwrap_or("");
        lines.push(format!("- {rule} (출처 {})", source_name(source)));
    }
    let printed = J::obj([(
        "hookSpecificOutput",
        J::obj([
            ("hookEventName", J::str("UserPromptSubmit")),
            ("additionalContext", J::Str(lines.join("\n"))),
        ]),
    )]);
    out.stdout.push_str(&dumps(&printed, true, false));
    out.stdout.push('\n');
    let session = data
        .get("session_id")
        .filter(|v| super::pyfmt::truthy(v))
        .cloned()
        .unwrap_or(Value::Null);
    for r in hits {
        let fields = [
            ("subject", r.get("subject").cloned().unwrap_or(Value::Null)),
            ("session_id", session.clone()),
        ];
        events::try_append(env, "rules", "rule_fired", "ok", &fields, out).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::source_name;

    #[test]
    fn source_name_is_the_basename_without_md() {
        assert_eq!(source_name("/vault/wiki/wiki-1603.md"), "wiki-1603");
        assert_eq!(source_name(""), "");
    }
}
