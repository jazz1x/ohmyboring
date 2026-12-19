//! C-SUR-REFILL1: whether an index answers, not only whether it is defined.
//!
//! A server killed while it built an index comes back with the definition in place and the build
//! standing at `status: indexing`; every search on it fails. The server takes it up again a minute
//! after it started (v3.3.5, measured); until then nothing it says tells that build from one at
//! work, except that one at work moves on (`Build`).
//!
//! Who looks, and what each does with an index that is not `ready`:
//! - `fill_with` removes it unseen (the store is the fill's alone) and ends only when all are ready;
//! - `catch_up` and `swap_if_changed` (the engine's sync, `drudge vector-swap`) may meet a build at
//!   work, so they remove only a dead one (`settle`);
//! - `vector-check` only reports (`index_faults`).

use anyhow::{Result, anyhow};
use serde_json::Value;

use super::{Duration, INDEX_BUILD_POLL, SurrealClient, quote_ident};

/// A build that did not move for this long is dead (`Build::judge`): longer than the minute a
/// restarted server takes to resume one. One at work reports every 250
/// rows (a second at 1,024 dimensions).
const INDEX_STALL: Duration = Duration::from_secs(90);

pub(super) const HNSW: &str = " HNSW ";
pub(super) const FULLTEXT: &str = " FULLTEXT ";

#[derive(Debug, Clone, PartialEq)]
enum Build {
    Ready,
    /// Moved on since the first look.
    AtWork(Value),
    Dead(Value),
}

impl Build {
    /// `now` against the `first` look; `None` = not known yet, look again.
    fn judge(first: &Value, now: &Value) -> Option<Self> {
        // Only these move with the build. `pending` grows with the writes on a dead one, and a
        // killed server comes back with `compacting: true`.
        let moved = ["status", "initial", "updated"]
            .iter()
            .any(|k| now[*k] != first[*k]);
        match now["status"].as_str() {
            Some("ready") => Some(Self::Ready),
            Some("error" | "failed" | "aborted") => Some(Self::Dead(now.clone())),
            _ if moved => Some(Self::AtWork(now.clone())),
            _ => None,
        }
    }
}

impl SurrealClient {
    /// The server's `building` object of one index.
    pub(super) async fn building(&self, table: &str, index: &str) -> Result<Value> {
        let info = format!(
            "INFO FOR INDEX {} ON {};",
            quote_ident(index),
            quote_ident(table)
        );
        self.run(&info)
            .await?
            .into_iter()
            .next()
            .and_then(|v| v.get("building").cloned())
            .ok_or_else(|| anyhow!("{info} 에 building 이 없음"))
    }

    pub(super) async fn is_ready(&self, table: &str, index: &str) -> Result<bool> {
        Ok(self.building(table, index).await?["status"] == "ready")
    }

    /// Watches an index until it is known to be ready, at work or dead.
    async fn watch(&self, table: &str, index: &str) -> Result<Build> {
        let first = self.building(table, index).await?;
        let mut now = first.clone();
        for _ in 0..INDEX_STALL.as_millis() / INDEX_BUILD_POLL.as_millis() {
            if let Some(build) = Build::judge(&first, &now) {
                return Ok(build);
            }
            tokio::time::sleep(INDEX_BUILD_POLL).await;
            now = self.building(table, index).await?;
        }
        Ok(Build::judge(&first, &now).unwrap_or(Build::Dead(now)))
    }

    /// Removes the table's dead indexes of one kind and says whether a ready one is left; waits for
    /// a build at work only when there is no other.
    pub(super) async fn settle(&self, table: &str, kind: &str) -> Result<bool> {
        let mut ready = false;
        let mut unready = Vec::new();
        for (index, def) in self.index_defs(table).await? {
            if def.contains(kind) {
                if self.is_ready(table, &index).await? {
                    ready = true;
                } else {
                    unready.push(index);
                }
            }
        }
        for index in unready {
            let (q_table, q_index) = (quote_ident(table), quote_ident(&index));
            match self.watch(table, &index).await? {
                Build::Ready => ready = true,
                Build::AtWork(_) if ready => {}
                Build::AtWork(_) => {
                    self.await_ready(&q_index, &q_table).await?;
                    ready = true;
                }
                Build::Dead(at) => {
                    eprintln!("[vector] {table}: 짓다 죽은 인덱스 {index} 를 지움 ({at})");
                    self.run_retrying(&format!("REMOVE INDEX IF EXISTS {q_index} ON {q_table};"))
                        .await?;
                }
            }
        }
        Ok(ready)
    }

    /// One line per index a search would fail on: a dead build, a build at work with no ready one
    /// beside it, or a vector table without its index. Tables that do not exist are left out.
    ///
    /// # Errors
    /// A read failed.
    pub async fn index_faults(&self) -> Result<Vec<String>> {
        let projects = self.project_tables().await?;
        let mut faults = Vec::new();
        for table in self.table_names().await? {
            let vectors = table == "chunk" || table == "claim" || projects.contains(&table);
            if !vectors && !matches!(table.as_str(), "claim_row" | "document" | "node" | "edge") {
                continue;
            }
            let defs = self.index_defs(&table).await?;
            for (kind, needed) in [(HNSW, vectors), (FULLTEXT, table == "chunk")] {
                if needed && !defs.iter().any(|(_, def)| def.contains(kind)) {
                    faults.push(format!("{table}:{kind}인덱스 없음"));
                }
            }
            let mut ready = Vec::new();
            let mut unready = Vec::new();
            for (index, def) in defs {
                if self.is_ready(&table, &index).await? {
                    ready.push(def);
                } else {
                    unready.push((index, def));
                }
            }
            for (index, def) in unready {
                let beside = |kind| def.contains(kind) && ready.iter().any(|d| d.contains(kind));
                match self.watch(&table, &index).await? {
                    Build::Ready => {}
                    // `swap_table` builds the next one while the old one answers.
                    Build::AtWork(_) if beside(HNSW) => {}
                    Build::AtWork(at) => faults.push(format!("{table}.{index}: 아직 짓는 중 {at}")),
                    Build::Dead(at) => faults.push(format!("{table}.{index}: 짓다 멈춤 {at}")),
                }
            }
        }
        Ok(faults)
    }
}

#[cfg(test)]
mod tests {
    use super::Build;
    use serde_json::json;

    #[test]
    fn only_a_build_that_moves_is_at_work() {
        let at = |n: u32| json!({"status": "indexing", "initial": n, "compacting": false});
        assert_eq!(Build::judge(&at(266), &at(266)), None);
        assert_eq!(
            Build::judge(&at(266), &at(516)),
            Some(Build::AtWork(at(516)))
        );
        let written_on =
            json!({"status": "indexing", "initial": 266, "compacting": true, "pending": 7});
        assert_eq!(Build::judge(&at(266), &written_on), None);
        let ready = json!({"status": "ready"});
        assert_eq!(Build::judge(&at(266), &ready), Some(Build::Ready));
        let error = json!({"status": "error"});
        assert_eq!(
            Build::judge(&error, &error),
            Some(Build::Dead(error.clone()))
        );
    }
}
