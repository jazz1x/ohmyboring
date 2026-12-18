//! C-SUR-SAFE1: which side of the cutover a Surreal store is on, read from the store itself, and
//! the two commands that depend on it.
//!
//! `vector.backend=surreal` does not tell: it is set before the first fill as well. What tells is
//! what the engine leaves behind when it writes Surreal directly, none of which `fill_from` makes:
//! `via: 'surreal'` on `document` and `claim_row`, rows in `claim_gone`, and a `dirty` count in
//! `vector_meta` (bumped by every note and claim write, deletions included; an index swap lowers
//! the count but keeps the row). Any of them = after the cutover: pg stands still, so refilling
//! from it loses data (`wipe_loss`) and comparing with it says nothing (`self_check`).
//!
//! Not marked: a change to `node`/`edge` alone (`graph_tx.rs`, `gc_orphans`). A new key is still
//! seen, as a row pg lacks; a raised `judge` or a deleted edge is not.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{
    CidStale, ClaimStales, Count, KEY_PAGE, SurrealClient, first_statement, pg_chunk_keys,
    pg_claim_row_keys, pg_graph_keys, stale_entries,
};
use crate::store::Store;

/// `vector_meta:fill` while `fill_from` runs; the same batch that empties the tables sets it, so
/// a fill that died leaves it behind. `FILL_DONE` is the fill's last statement.
pub(super) const FILL_RUNNING: &str = "UPSERT vector_meta:fill SET state = 'running';";
pub(super) const FILL_DONE: &str = "UPSERT vector_meta:fill SET state = 'done';";

/// What the engine left in Surreal by writing it directly, counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EngineMarks {
    pub documents: i64,
    pub claim_rows: i64,
    pub claims_gone: i64,
    pub tables_bumped: i64,
}

impl EngineMarks {
    /// The engine has written here: the store is past the cutover.
    #[must_use]
    pub fn any(&self) -> bool {
        *self != Self::default()
    }

    #[must_use]
    pub fn line(&self) -> String {
        format!(
            "엔진이 직접 쓴 흔적: document {} · claim_row {} · claim_gone {} · 쓰기 횟수가 남은 벡터 표 {}",
            self.documents, self.claim_rows, self.claims_gone, self.tables_bumped
        )
    }
}

/// What `vector-fill` would destroy: it empties the Surreal tables and refills them from pg.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WipeLoss {
    pub marks: EngineMarks,
    /// `(table, rows)` whose key pg lacks; tables with none are left out.
    pub only_surreal: Vec<(&'static str, usize)>,
    /// The last fill died: without engine marks, what is there is a part of a copy of pg, and a
    /// key pg lacks is a row pg has dropped since.
    pub unfinished_fill: bool,
}

impl WipeLoss {
    #[must_use]
    pub fn blocks(&self) -> bool {
        self.marks.any() || (!self.only_surreal.is_empty() && !self.unfinished_fill)
    }

    #[must_use]
    pub fn line(&self) -> String {
        let only = if self.only_surreal.is_empty() {
            "0".to_owned()
        } else {
            self.only_surreal
                .iter()
                .map(|(table, rows)| format!("{table} {rows}"))
                .collect::<Vec<_>>()
                .join(" · ")
        };
        let died = if self.unfinished_fill {
            " | 지난 채우기가 끝나지 않음"
        } else {
            ""
        };
        format!("pg 에 없는 행: {only} | {}{died}", self.marks.line())
    }
}

/// Surreal against itself, for when pg is no longer a yardstick. Each list holds the keys that
/// break a rule the searches rely on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelfCheck {
    pub documents: usize,
    pub chunks: usize,
    pub claim_rows: usize,
    /// The engine started writing on a copy whose fill died: rows of pg are missing.
    pub unfinished_fill: bool,
    /// In the vector `claim` table but not an open embedded `claim_row` (same `stale_us`), or the
    /// other way round.
    pub claims_off: Vec<String>,
    /// Chunks whose note has no `document` row.
    pub chunks_without_document: Vec<String>,
    /// Rows of a `chunk_p_*` table that the global `chunk` table lacks.
    pub project_chunks_off: Vec<String>,
}

impl SelfCheck {
    /// An empty base table is nothing to judge, not a pass.
    #[must_use]
    pub fn measured(&self) -> bool {
        self.documents > 0 && self.chunks > 0 && self.claim_rows > 0
    }

    #[must_use]
    pub fn sound(&self) -> bool {
        self.measured() && !self.unfinished_fill && !self.has_broken()
    }

    fn has_broken(&self) -> bool {
        !(self.claims_off.is_empty()
            && self.chunks_without_document.is_empty()
            && self.project_chunks_off.is_empty())
    }

    /// Keep only what `again` also reports: the tables are read one after the other while the
    /// engine writes, so one reading can catch a write halfway between two of them.
    fn seen_twice(mut self, again: &Self) -> Self {
        self.claims_off.retain(|k| again.claims_off.contains(k));
        self.chunks_without_document
            .retain(|k| again.chunks_without_document.contains(k));
        self.project_chunks_off
            .retain(|k| again.project_chunks_off.contains(k));
        self
    }

    #[must_use]
    pub fn line(&self) -> String {
        let verdict = if !self.measured() {
            "못 잼: 빈 표가 있음"
        } else if self.unfinished_fill {
            "어긋남: 채우기가 끝나지 않은 채 엔진이 쓰기 시작함"
        } else if self.has_broken() {
            "어긋남"
        } else {
            "맞음"
        };
        format!(
            "전환 뒤 — pg 는 더 안 쓰이므로 대조하지 않고 Surreal 안에서 봄: document {} · chunk {} · \
             claim_row {} | claim(open) 어긋남 {} · chunk 의 문서 없음 {} · 프로젝트 표의 chunk 없음 {} | {verdict}",
            self.documents,
            self.chunks,
            self.claim_rows,
            self.claims_off.len(),
            self.chunks_without_document.len(),
            self.project_chunks_off.len(),
        )
    }
}

#[derive(Deserialize)]
struct ChunkNote {
    cid: String,
    source_path: String,
}

/// Keys of `have` that `known` lacks.
fn lacking(have: &[String], known: &HashSet<&String>) -> Vec<String> {
    have.iter()
        .filter(|k| !known.contains(k))
        .cloned()
        .collect()
}

impl SurrealClient {
    async fn count_where(&self, table: &str, condition: &str) -> Result<i64> {
        let query = format!("SELECT count() AS n FROM {table} WHERE {condition} GROUP ALL;");
        let counted: Vec<Count> = first_statement(&query, self.rows::<Count>(&query).await?)?;
        Ok(counted.first().map_or(0, |c| c.n))
    }

    /// What the engine left here; all zero on a store only `fill_from` has written, or nobody.
    ///
    /// # Errors
    /// A read failed (the database does not exist, for one).
    pub async fn engine_marks(&self) -> Result<EngineMarks> {
        let have = self.table_names().await?;
        let count = async |table: &str, condition: &str| {
            if have.iter().any(|t| t == table) {
                self.count_where(table, condition).await
            } else {
                Ok(0)
            }
        };
        Ok(EngineMarks {
            documents: count("document", "via = 'surreal'").await?,
            claim_rows: count("claim_row", "via = 'surreal'").await?,
            claims_gone: count("claim_gone", "true").await?,
            tables_bumped: count("vector_meta", "dirty != NONE").await?,
        })
    }

    async fn unfinished_fill(&self) -> Result<bool> {
        if !self.table_names().await?.iter().any(|t| t == "vector_meta") {
            return Ok(false);
        }
        let running = self.count_where("vector_meta", "state = 'running'").await?;
        Ok(running > 0)
    }

    /// What a `fill_from` would destroy now. Read-only, except that the namespace and database
    /// are created when missing (the fill needs them anyway).
    ///
    /// # Errors
    /// A read failed on either side: then nothing is known, and the caller must not wipe.
    pub async fn wipe_loss(&self, store: &Store) -> Result<WipeLoss> {
        self.define_database().await?;
        let have = self.table_names().await?;
        let db = store.db().await?;
        let (documents, nodes, edges) = pg_graph_keys(&db).await?;
        let mut only_surreal = Vec::new();
        for (table, pg) in [
            ("document", documents),
            ("node", nodes),
            ("edge", edges),
            ("chunk", pg_chunk_keys(&db).await?),
            ("claim_row", pg_claim_row_keys(&db).await?),
        ] {
            if have.iter().any(|t| t == table) {
                let keys = self.table_keys(table).await?;
                let extra = lacking(&keys, &pg.iter().collect()).len();
                if extra > 0 {
                    only_surreal.push((table, extra));
                }
            }
        }
        Ok(WipeLoss {
            marks: self.engine_marks().await?,
            only_surreal,
            unfinished_fill: self.unfinished_fill().await?,
        })
    }

    /// Surreal against itself (`SelfCheck`); a break is reported when two readings show it.
    ///
    /// # Errors
    /// A read failed.
    pub async fn self_check(&self) -> Result<SelfCheck> {
        let first = self.self_check_once().await?;
        if first.has_broken() {
            let again = self.self_check_once().await?;
            Ok(first.seen_twice(&again))
        } else {
            Ok(first)
        }
    }

    async fn self_check_once(&self) -> Result<SelfCheck> {
        let documents = self.table_keys("document").await?;
        let claim_rows = self.table_keys("claim_row").await?;
        let notes: HashMap<String, String> = self
            .paged::<ChunkNote>("SELECT cid, source_path FROM chunk")
            .await?
            .into_iter()
            .map(|c| (c.cid, c.source_path))
            .collect();
        let known: HashSet<&String> = documents.iter().collect();
        let chunks_without_document = notes
            .iter()
            .filter(|(_, path)| !known.contains(path))
            .map(|(cid, _)| cid.clone())
            .collect();
        let in_chunk: HashSet<&String> = notes.keys().collect();
        let mut project_chunks_off = Vec::new();
        for table in self.project_tables().await? {
            let keys = self.table_keys(&super::quote_ident(&table)).await?;
            project_chunks_off.extend(lacking(&keys, &in_chunk));
        }
        let searched = stale_entries(&self.surreal_claim_stales().await?);
        let open: ClaimStales = self
            .paged::<CidStale>(
                "SELECT cid, stale_us FROM claim_row WHERE superseded_us = NONE \
                 AND embedding != NONE AND origin != NONE AND project != NONE",
            )
            .await?
            .into_iter()
            .map(|r| (r.cid, r.stale_us))
            .collect();
        let open = stale_entries(&open);
        let mut claims_off = lacking(&searched, &open.iter().collect());
        claims_off.extend(lacking(&open, &searched.iter().collect()));
        Ok(SelfCheck {
            documents: documents.len(),
            chunks: notes.len(),
            claim_rows: claim_rows.len(),
            unfinished_fill: self.unfinished_fill().await?,
            claims_off,
            chunks_without_document,
            project_chunks_off,
        })
    }

    /// Every row of a `SELECT` without its own `LIMIT`, a page at a time like `table_keys`.
    async fn paged<T: serde::de::DeserializeOwned>(&self, select: &str) -> Result<Vec<T>> {
        let mut out = Vec::new();
        loop {
            let query = format!("{select} LIMIT {KEY_PAGE} START {};", out.len());
            let page: Vec<T> = first_statement(&query, self.rows::<T>(&query).await?)
                .with_context(|| format!("read a page of: {select}"))?;
            let done = page.len() < KEY_PAGE;
            out.extend(page);
            if done {
                return Ok(out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{EngineMarks, SelfCheck, WipeLoss};

    fn marked() -> EngineMarks {
        EngineMarks {
            tables_bumped: 1,
            ..EngineMarks::default()
        }
    }

    #[test]
    fn a_wipe_is_blocked_by_engine_marks_or_by_rows_pg_lacks() {
        let empty = WipeLoss::default();
        assert!(!empty.blocks(), "first fill, or a copy level with pg");
        let marks = WipeLoss {
            marks: marked(),
            ..WipeLoss::default()
        };
        assert!(marks.blocks(), "a deletion leaves no extra key, only marks");
        let rows = WipeLoss {
            only_surreal: vec![("document", 3), ("edge", 7)],
            ..WipeLoss::default()
        };
        assert!(rows.blocks());
        assert!(
            rows.line()
                .starts_with("pg 에 없는 행: document 3 · edge 7 |")
        );
    }

    #[test]
    fn a_dead_fill_excuses_rows_pg_dropped_but_never_engine_marks() {
        let died = WipeLoss {
            only_surreal: vec![("chunk", 2)],
            unfinished_fill: true,
            ..WipeLoss::default()
        };
        assert!(!died.blocks());
        assert!(
            WipeLoss {
                marks: marked(),
                ..died
            }
            .blocks()
        );
    }

    #[test]
    fn the_self_check_calls_an_empty_table_not_measured_and_a_break_broken() {
        let sound = SelfCheck {
            documents: 1,
            chunks: 1,
            claim_rows: 1,
            ..SelfCheck::default()
        };
        assert!(sound.sound() && sound.line().ends_with("| 맞음"));
        let empty = SelfCheck {
            documents: 0,
            ..sound.clone()
        };
        assert!(!empty.sound() && empty.line().contains("못 잼"));
        let broken = SelfCheck {
            claims_off: vec!["k".to_owned()],
            ..sound.clone()
        };
        assert!(!broken.sound() && broken.line().ends_with("| 어긋남"));
        assert!(!broken.clone().seen_twice(&broken).sound());
        assert!(broken.seen_twice(&sound).sound(), "seen once: a write");
        assert!(
            !SelfCheck {
                unfinished_fill: true,
                ..sound
            }
            .sound()
        );
    }
}
