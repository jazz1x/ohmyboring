//! `drudge doctor-probe ingest-queue` — what the distill worker landed in the last hours, for
//! doctor's (d7d) line. Reads the engine's `/events` once per status and prints one line:
//! `COUNT\t<ok>\t<failed>\t<dead>`, or `UNREADABLE\t<status>\t<why>` when any of the three could not
//! be read. A failed read is never a count of 0. Exit 0 either way; doctor reads the line.

use crate::hook::Outcome;
use serde_json::Value;
use std::time::Duration;

const STATUSES: [&str; 3] = ["ok", "failed", "dead"];
const EVENT_LIMIT: u32 = 1000;
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// How many rows the reply holds; a reply without an `entries` list is not an empty one.
fn entry_count(body: &Value) -> Result<usize, String> {
    body.get("entries")
        .and_then(Value::as_array)
        .map(Vec::len)
        .ok_or_else(|| "the reply has no entries list".to_owned())
}

async fn count(
    client: &reqwest::Client,
    base: &str,
    status: &str,
    hours: u32,
) -> Result<usize, String> {
    let url = format!(
        "{}/events?component=hermes-ingest-worker&event=ingest_queue&status={status}\
         &since_hours={hours}&limit={EVENT_LIMIT}",
        base.trim_end_matches('/')
    );
    let resp = client.get(&url).send().await.map_err(|e| {
        if e.is_timeout() {
            "timed out".to_owned()
        } else {
            "unreachable".to_owned()
        }
    })?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let body: Value = resp.json().await.map_err(|_| "not JSON".to_owned())?;
    entry_count(&body)
}

async fn counts(base: &str, hours: u32) -> Result<[usize; 3], (&'static str, String)> {
    let client = reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .build()
        .map_err(|e| ("client", e.to_string()))?;
    let mut found = [0; 3];
    for (slot, status) in found.iter_mut().zip(STATUSES) {
        *slot = count(&client, base, status, hours)
            .await
            .map_err(|why| (status, why))?;
    }
    Ok(found)
}

pub async fn ingest_queue(base: &str, hours: u32) -> Outcome {
    let line = match counts(base, hours).await {
        Ok([ok, failed, dead]) => format!("COUNT\t{ok}\t{failed}\t{dead}\n"),
        Err((status, why)) => format!("UNREADABLE\t{status}\t{why}\n"),
    };
    Outcome {
        stdout: line,
        stderr: String::new(),
        exit: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::entry_count;
    use serde_json::json;

    #[test]
    fn a_reply_without_an_entries_list_is_not_zero() {
        assert_eq!(entry_count(&json!({"entries": []})), Ok(0));
        assert_eq!(entry_count(&json!({"entries": [{}, {}]})), Ok(2));
        for body in [json!({}), json!({"entries": null}), json!([])] {
            assert!(entry_count(&body).is_err(), "{body} read as a count");
        }
    }
}
