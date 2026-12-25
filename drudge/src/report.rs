use std::collections::HashMap;
use std::time::Duration;

use serde_json::Value;

use crate::hook::{Env, Outcome};

const DEFAULT_URL: &str = "http://127.0.0.1:7700";
const PAGE: u32 = 1000;
const CURSOR_TOP: i64 = 1 << 62;
const TIMEOUT: Duration = Duration::from_secs(60);
const NO_ROWS: &str = "아직 기록 없음";
const NOW_HEAD: &str = "지금 고른 것";

#[derive(Debug, thiserror::Error)]
enum ReportError {
    #[error("engine unreachable at {url}: {why}")]
    Unreachable { url: String, why: reqwest::Error },
    #[error(
        "/events for event={0} answered without a list `entries` and a bool `maybe_truncated`, or a row without an integer `id`"
    )]
    Shape(&'static str),
    #[error("/events returned the same page twice for event={name} (before_id={before})")]
    Stuck { name: &'static str, before: i64 },
    #[error("RECALL_MAX_RESULTS={0:?} is not a number")]
    Handed(String),
}

async fn events_all(
    client: &reqwest::Client,
    base: &str,
    name: &'static str,
    since_hours: Option<i64>,
) -> Result<Vec<Value>, ReportError> {
    let mut rows = Vec::new();
    let mut before = CURSOR_TOP;
    loop {
        let mut url = format!(
            "{}/events?limit={PAGE}&event={name}&before_id={before}",
            base.trim_end_matches('/')
        );
        if let Some(hours) = since_hours.filter(|h| *h != 0) {
            url = format!("{url}&since_hours={hours}");
        }
        let body: Value = async {
            let reply = client.get(&url).send().await?.error_for_status()?;
            reply.json().await
        }
        .await
        .map_err(|why| ReportError::Unreachable {
            url: url.clone(),
            why,
        })?;
        let (Some(page), Some(truncated)) = (
            body["entries"].as_array(),
            body["maybe_truncated"].as_bool(),
        ) else {
            return Err(ReportError::Shape(name));
        };
        rows.extend_from_slice(page);
        let Some(last) = page.last().filter(|_| truncated) else {
            return Ok(rows);
        };
        let next = last["id"].as_i64().ok_or(ReportError::Shape(name))?;
        if next >= before {
            return Err(ReportError::Stuck { name, before });
        }
        before = next;
    }
}

async fn rows(
    base: &str,
    since_hours: Option<i64>,
    component: &str,
    names: [&'static str; 3],
) -> Result<Vec<Value>, ReportError> {
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .build()
        .map_err(|why| ReportError::Unreachable {
            url: base.to_owned(),
            why,
        })?;
    let mut found = Vec::new();
    for name in names {
        for row in events_all(&client, base, name, since_hours).await? {
            if row["component"] == component {
                let id = row["id"].as_i64().ok_or(ReportError::Shape(name))?;
                found.push((id, row));
            }
        }
    }
    found.sort_by_key(|(id, _)| *id);
    Ok(found.into_iter().map(|(_, row)| row).collect())
}

fn strings(value: &Value) -> Option<Vec<&str>> {
    value.as_array()?.iter().map(Value::as_str).collect()
}

fn one_line(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn file_name(path: &str) -> &str {
    path.split('/')
        .rfind(|part| !part.is_empty() && *part != ".")
        .unwrap_or_default()
}

fn file_stem(path: &str) -> &str {
    let name = file_name(path);
    name.rsplit_once('.')
        .map(|(stem, _)| stem)
        .filter(|stem| !stem.trim_start_matches('.').is_empty())
        .unwrap_or(name)
}

enum Curated<'a> {
    Proposed {
        would: Vec<&'a str>,
        same: Vec<(&'a str, &'a str)>,
    },
    Failed(&'a str),
    Skipped,
}

fn curated(row: &Value) -> Option<(&str, Curated<'_>)> {
    let a = &row["attributes"];
    let path = a["source_path"].as_str()?;
    let outcome = match row["event"].as_str()? {
        "proposed" => Curated::Proposed {
            would: strings(&a["would_attach"])?,
            same: a["same"]
                .as_array()?
                .iter()
                .map(|p| Some((p["new"].as_str()?, p["existing"].as_str()?)))
                .collect::<Option<_>>()?,
        },
        "failed" => Curated::Failed(a["error"].as_str()?),
        "skipped" => Curated::Skipped,
        _ => return None,
    };
    Some((path, outcome))
}

fn listed(items: &[String]) -> String {
    if items.is_empty() {
        "없음".to_owned()
    } else {
        items.join(", ")
    }
}

fn render_curate(found: &[Value]) -> String {
    if found.is_empty() {
        return NO_ROWS.to_owned();
    }
    let mut latest: Vec<(&str, Curated<'_>)> = Vec::new();
    let mut at: HashMap<&str, usize> = HashMap::new();
    let mut unreadable = 0;
    for row in found {
        let Some((path, outcome)) = curated(row) else {
            unreadable += 1;
            continue;
        };
        let index = *at.entry(path).or_insert(latest.len());
        match latest.get_mut(index) {
            Some(slot) => slot.1 = outcome,
            None => latest.push((path, outcome)),
        }
    }
    let (mut notes, mut attached, mut names, mut pairs, mut failed, mut skipped) =
        (0, 0, 0, 0, 0, 0);
    let mut body = Vec::new();
    for (path, outcome) in &latest {
        let note = file_stem(path);
        body.push(match outcome {
            Curated::Failed(error) => {
                failed += 1;
                format!("{note}  실패: {}", one_line(error))
            }
            Curated::Skipped => {
                skipped += 1;
                format!("{note}  건너뜀: 엔진이 모르는 노트")
            }
            Curated::Proposed { would, same } => {
                notes += 1;
                attached += usize::from(!would.is_empty());
                names += would.len();
                pairs += same.len();
                let would: Vec<String> = would.iter().map(|s| (*s).to_owned()).collect();
                let same: Vec<String> = same.iter().map(|(n, e)| format!("{n}={e}")).collect();
                format!(
                    "{note}  붙였을 엔티티: {}  같은 뜻: {}",
                    listed(&would),
                    listed(&same)
                )
            }
        });
    }
    let mut lines = vec![format!(
        "본 노트 {notes}장 중 붙였을 노트 {attached}장(붙임 {names}개), 같은 뜻 짝 {pairs}개, 실패 {failed}, 건너뜀 {skipped}"
    )];
    if unreadable > 0 {
        lines.push(format!("읽지 못한 줄 {unreadable}개"));
    }
    lines.push(String::new());
    lines.extend(body);
    lines.join("\n")
}

enum Ranked<'a> {
    Compared {
        now: Vec<&'a str>,
        candidate: Vec<&'a str>,
        ms: f64,
    },
    Failed(&'a str),
    Skipped,
}

fn ranked(row: &Value) -> Option<(String, Ranked<'_>)> {
    let a = &row["attributes"];
    let head = format!(
        "{}  mode={} served={} repo={}  {}",
        row["observed_at"].as_str()?,
        a["mode"].as_str()?,
        a["served"].as_str()?,
        a["repo"].as_str()?,
        one_line(a["query"].as_str()?)
    );
    let outcome = match row["event"].as_str()? {
        "compared" => Ranked::Compared {
            now: strings(&a["now"])?,
            candidate: strings(&a["candidate"])?,
            ms: a["candidate_ms"].as_f64()?,
        },
        "failed" => Ranked::Failed(a["error"].as_str()?),
        "skipped" => Ranked::Skipped,
        _ => return None,
    };
    Some((head, outcome))
}

fn handed_of<'s, 'a>(list: &'s [&'a str], handed: i64) -> &'s [&'a str] {
    let size = usize::try_from(handed.unsigned_abs()).unwrap_or(usize::MAX);
    let end = if handed < 0 {
        list.len().saturating_sub(size)
    } else {
        list.len().min(size)
    };
    &list[..end]
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    let upper = *values.get(values.len() / 2)?;
    let lower = *values.get(values.len().saturating_sub(1) / 2)?;
    Some(f64::midpoint(lower, upper))
}

fn render_recall_ranking(found: &[Value], handed: i64) -> String {
    if found.is_empty() {
        return NO_ROWS.to_owned();
    }
    let good: Vec<(String, Ranked<'_>)> = found.iter().filter_map(ranked).collect();
    let (mut different, mut failed, mut skipped) = (0, 0, 0);
    let mut times = Vec::new();
    let mut body = Vec::new();
    for (head, outcome) in &good {
        body.push(String::new());
        body.push(head.clone());
        match outcome {
            Ranked::Failed(error) => {
                failed += 1;
                body.push(format!("  실패: {error}"));
            }
            Ranked::Skipped => {
                skipped += 1;
                body.push("  건너뜀: 앞 후보 계산이 도는 중".to_owned());
            }
            Ranked::Compared { now, candidate, ms } => {
                times.push(*ms);
                let now = handed_of(now, handed);
                let candidate = handed_of(candidate, handed);
                different += usize::from(now != candidate);
                let now: Vec<&str> = now.iter().map(|p| file_name(p)).collect();
                let candidate: Vec<&str> = candidate.iter().map(|p| file_name(p)).collect();
                let width = now
                    .iter()
                    .map(|n| n.chars().count())
                    .fold(NOW_HEAD.chars().count(), usize::max);
                body.push(format!("  {NOW_HEAD:<width$}  새 방식"));
                for i in 0..now.len().max(candidate.len()) {
                    let left = now.get(i).copied().unwrap_or_default();
                    let right = candidate.get(i).copied().unwrap_or_default();
                    body.push(format!("  {left:<width$}  {right}"));
                }
            }
        }
    }
    let compared = times.len();
    let median = median(times).map_or_else(|| "못 잼".to_owned(), |ms| format!("{ms:.0}ms"));
    let mut lines = vec![
        format!("{compared}개 중 목록이 다른 것 {different}개, 후보 시간 중앙값 {median}"),
        format!(
            "실패 {failed}건, 건너뜀 {skipped}건, 읽지 못한 줄 {}개",
            found.len() - good.len()
        ),
    ];
    lines.extend(body);
    lines.join("\n")
}

fn base_url<'a>(env: &'a Env, url: Option<&'a str>) -> &'a str {
    url.or_else(|| env.nonempty("BORING_URL"))
        .unwrap_or(DEFAULT_URL)
}

fn outcome(rendered: Result<String, ReportError>) -> Outcome {
    match rendered {
        Ok(text) => Outcome {
            stdout: format!("{text}\n"),
            stderr: String::new(),
            exit: 0,
        },
        Err(e) => Outcome {
            stdout: String::new(),
            stderr: format!("{e}\n"),
            exit: 1,
        },
    }
}

pub async fn curate(env: &Env, url: Option<&str>, since_hours: Option<i64>) -> Outcome {
    let found = rows(
        base_url(env, url),
        since_hours,
        "entity-curator",
        ["proposed", "failed", "skipped"],
    )
    .await;
    outcome(found.map(|found| render_curate(&found)))
}

pub async fn recall_ranking(env: &Env, url: Option<&str>, since_hours: Option<i64>) -> Outcome {
    let found = rows(
        base_url(env, url),
        since_hours,
        "recall-ranking",
        ["compared", "failed", "skipped"],
    )
    .await;
    outcome(found.and_then(|found| {
        let raw = env.nonempty("RECALL_MAX_RESULTS").unwrap_or("3");
        let handed = raw
            .trim()
            .parse()
            .map_err(|_| ReportError::Handed(raw.to_owned()))?;
        Ok(render_recall_ranking(&found, handed))
    }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::collections::HashMap;

    use axum::extract::Query;
    use serde_json::{Value, json};

    use super::{curate, recall_ranking, render_curate, render_recall_ranking};
    use crate::hook::Env;

    fn note(id: i64, event: &str, name: &str, extra: &Value) -> Value {
        let mut a = json!({"source_path": format!("/v/wiki/{name}.md")});
        a.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({"id": id, "component": "entity-curator", "event": event, "attributes": a})
    }

    fn prompt(id: i64, event: &str, extra: &Value) -> Value {
        let mut a = json!({"mode": "record", "served": "now", "repo": "r", "query": "q"});
        a.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({"id": id, "component": "recall-ranking", "observed_at": "t", "event": event,
               "attributes": a})
    }

    fn compared(now: &[&str], candidate: &[&str], ms: u32) -> Value {
        prompt(
            1,
            "compared",
            &json!({"now": now, "candidate": candidate, "candidate_ms": ms}),
        )
    }

    #[test]
    fn header_counts_notes_and_the_latest_row_of_a_note_wins() {
        let found = [
            note(1, "failed", "wiki-2", &json!({"error": "model down"})),
            note(
                2,
                "proposed",
                "wiki-3",
                &json!({"would_attach": [], "same": []}),
            ),
            note(
                3,
                "proposed",
                "wiki-2",
                &json!({"would_attach": ["a", "b"], "same": [{"new": "x", "existing": "y"}]}),
            ),
            note(4, "failed", "wiki-4", &json!({"error": "bad\nreply"})),
            note(5, "skipped", "wiki-5", &json!({"error": "no note"})),
            note(
                6,
                "proposed",
                "wiki-6",
                &json!({"would_attach": "a", "same": []}),
            ),
        ];
        assert_eq!(
            render_curate(&found).lines().collect::<Vec<_>>(),
            [
                "본 노트 2장 중 붙였을 노트 1장(붙임 2개), 같은 뜻 짝 1개, 실패 1, 건너뜀 1",
                "읽지 못한 줄 1개",
                "",
                "wiki-2  붙였을 엔티티: a, b  같은 뜻: x=y",
                "wiki-3  붙였을 엔티티: 없음  같은 뜻: 없음",
                "wiki-4  실패: bad reply",
                "wiki-5  건너뜀: 엔진이 모르는 노트",
            ]
        );
    }

    #[test]
    fn no_rows_say_so() {
        assert_eq!(render_curate(&[]), "아직 기록 없음");
        assert_eq!(render_recall_ranking(&[], 3), "아직 기록 없음");
    }

    #[test]
    fn only_the_handed_notes_are_compared_and_shown() {
        let now = ["/v/a.md", "/v/b.md", "/v/c.md", "/v/d.md", "/v/e.md"];
        let same_head = ["/v/a.md", "/v/b.md", "/v/c.md", "/v/x.md", "/v/y.md"];
        let text = render_recall_ranking(&[compared(&now, &same_head, 4)], 3);
        assert!(text.starts_with("1개 중 목록이 다른 것 0개"), "{text}");
        assert!(!text.contains("d.md") && !text.contains("x.md"), "{text}");
        let third = ["/v/a.md", "/v/b.md", "/v/z.md"];
        let text = render_recall_ranking(&[compared(&now, &third, 4)], 3);
        assert!(text.starts_with("1개 중 목록이 다른 것 1개"), "{text}");
    }

    #[test]
    fn the_median_of_an_even_count_is_between_the_middle_two() {
        let found: Vec<Value> = [40, 1, 10, 900]
            .into_iter()
            .map(|ms| compared(&[], &[], ms))
            .collect();
        let text = render_recall_ranking(&found, 3);
        assert!(
            text.starts_with("4개 중 목록이 다른 것 0개, 후보 시간 중앙값 25ms\n"),
            "{text}"
        );
    }

    #[test]
    fn failed_skipped_and_unreadable_rows_are_counted() {
        let found = [
            prompt(1, "failed", &json!({"error": "boom"})),
            prompt(2, "skipped", &json!({})),
            prompt(3, "skipped", &json!({})),
            prompt(4, "compared", &json!({"now": ["/v/a.md"]})),
            json!({"id": 5, "event": "compared"}),
        ];
        let text = render_recall_ranking(&found, 3);
        let lines: Vec<&str> = text.lines().take(2).collect();
        assert_eq!(
            lines,
            [
                "0개 중 목록이 다른 것 0개, 후보 시간 중앙값 못 잼",
                "실패 1건, 건너뜀 2건, 읽지 못한 줄 2개",
            ]
        );
    }

    async fn serve(answer: fn(&HashMap<String, String>) -> Value) -> String {
        let app = axum::Router::new().route(
            "/events",
            axum::routing::get(move |Query(q): Query<HashMap<String, String>>| async move {
                axum::Json(answer(&q))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        url
    }

    fn page(entries: &[Value], truncated: bool) -> Value {
        json!({"entries": entries, "maybe_truncated": truncated})
    }

    #[tokio::test]
    async fn two_pages_are_walked_and_other_components_are_dropped() {
        let url = serve(|q| {
            if q["event"] != "failed" {
                return page(&[], false);
            }
            assert_eq!(q["since_hours"], "5");
            let mine = |id, name| note(id, "failed", name, &json!({"error": "e"}));
            if q["before_id"] == (1_i64 << 62).to_string() {
                let mut other = mine(8, "wiki-8");
                other["component"] = json!("recall-ranking");
                page(&[other, mine(7, "wiki-7")], true)
            } else {
                assert_eq!(q["before_id"], "7");
                page(&[mine(3, "wiki-3")], false)
            }
        })
        .await;
        let out = curate(&Env::from_pairs(&[]), Some(&url), Some(5)).await;
        assert_eq!(out.exit, 0, "{}", out.stderr);
        assert_eq!(
            out.stdout,
            "본 노트 0장 중 붙였을 노트 0장(붙임 0개), 같은 뜻 짝 0개, 실패 2, 건너뜀 0\n\n\
             wiki-3  실패: e\nwiki-7  실패: e\n"
        );
    }

    async fn refused(url: &str, why: &str) {
        let env = Env::from_pairs(&[("BORING_URL", url)]);
        for out in [
            curate(&env, None, None).await,
            recall_ranking(&env, None, None).await,
        ] {
            assert_eq!((out.exit, out.stdout.as_str()), (1, ""), "{}", out.stderr);
            assert!(out.stderr.contains(why), "{}", out.stderr);
            assert_eq!(out.stderr.lines().count(), 1, "{}", out.stderr);
        }
    }

    #[tokio::test]
    async fn a_stuck_cursor_a_wrong_shape_and_no_engine_are_errors() {
        let stuck = serve(|_| page(&[json!({"id": 7})], true)).await;
        refused(&stuck, "same page twice").await;
        let shapeless = serve(|_| json!({"entries": []})).await;
        refused(&shapeless, "answered without").await;
        let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", gone.local_addr().unwrap());
        drop(gone);
        refused(&url, "engine unreachable").await;
    }
}
