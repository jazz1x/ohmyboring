//! C-SUR-SAFE1: which side of the cutover a Surreal store is on, read from the store itself, and
//! the two commands that depend on it.
//!
//! `vector.backend=surreal` does not tell: it is set before the first fill as well. What tells is
//! what the engine leaves behind when it writes Surreal directly, none of which `fill_from` makes:
//! `via: 'surreal'` on `document` and `claim_row`, rows in `claim_gone`, and a `dirty` count in
//! `vector_meta` (bumped by every note and claim write, deletions included, and set once by any
//! `node`/`edge` change, `GRAPH_MARK`; an index swap lowers the count but keeps the row). Any of
//! them = after the cutover: pg stands still, so refilling from it loses data (`wipe_loss`) and
//! comparing with it says nothing (`self_check`).
//!
//! A new kind of engine write must leave one of these: `every_graph_write_of_the_engine_is_marked`
//! (tests/vector_fill_guard.rs) lists the graph ones.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use super::claim_tx::{Attempt, TxPlace};
use super::{
    CLAIM_ROW_DDL, CidStale, ClaimStales, Count, DOCUMENT_DDL, FillTable, KEY_PAGE, ProjectTable,
    SurrealClient, first_statement, pg_chunk_keys, pg_claim_row_keys, pg_graph_keys, stale_entries,
};
use crate::store::Store;

/// `vector_meta:fill` while `fill_from` runs; the transaction that starts emptying the store sets
/// it, so a fill that died leaves it behind, and one refused or killed before that leaves nothing.
/// `FILL_DONE` is the fill's last statement.
const FILL_RUNNING: &str = "UPSERT vector_meta:fill SET state = 'running';";
pub(super) const FILL_DONE: &str = "UPSERT vector_meta:fill SET state = 'done';";

/// What a wipe does about engine marks that `wipe_loss` did not see yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wipe {
    /// Any mark calls the wipe off.
    Unwritten,
    /// `--discard-surreal-writes`, and the tests that lay down their tables.
    Anyway,
}

const WRITTEN: &str = "engine wrote before the wipe";

/// No mark, or the whole transaction is dropped. The same four places as `engine_marks`; the
/// tables are defined because counting a missing one is an error.
fn refuse_if_written() -> String {
    let count = |table: &str, condition: &str| {
        format!("((SELECT count() AS n FROM {table} WHERE {condition} GROUP ALL)[0].n ?? 0)")
    };
    format!(
        "DEFINE TABLE IF NOT EXISTS document SCHEMALESS;
         DEFINE TABLE IF NOT EXISTS claim_row SCHEMALESS;
         DEFINE TABLE IF NOT EXISTS claim_gone SCHEMALESS;
         DEFINE TABLE IF NOT EXISTS vector_meta SCHEMALESS;
         IF {} + {} + {} + {} > 0 {{ THROW '{WRITTEN}' }};",
        count("document", "via = 'surreal'"),
        count("claim_row", "via = 'surreal'"),
        count("claim_gone", "true"),
        count("vector_meta", "dirty != NONE"),
    )
}

/// Empties the four tables that carry the marks and sets `running`: the body of `begin_wipe`.
pub(super) fn marked_tables() -> String {
    format!(
        "REMOVE TABLE IF EXISTS vector_meta;
         DEFINE TABLE vector_meta SCHEMALESS;
         {FILL_RUNNING}
         REMOVE TABLE IF EXISTS document;
         {DOCUMENT_DDL}
         REMOVE TABLE IF EXISTS claim_row;
         {CLAIM_ROW_DDL}
         REMOVE TABLE IF EXISTS claim_gone;
         DEFINE TABLE claim_gone SCHEMALESS;"
    )
}

/// The one safe way out of a copy that died or was raced while the engine wrote on it. No command
/// just lifts the `running` mark: rows of pg may be missing, and nothing says which.
pub const WAY_OUT: &str = "푸는 순서: ① 엔진을 멈춤(docker compose stop boring-drudge) ② make backup-db 뒤 make backup-surreal PAIR=<그 .dump> \
     ③ carry-back 으로 미리 보고 carry-back --apply (Surreal 에만 있는 것을 pg 로) \
     ④ vector-fill --discard-surreal-writes ⑤ 엔진을 띄움. ③이 안 가져왔다고 센 것은 ②의 백업에만 남음";

/// What the engine left in Surreal by writing it directly, counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EngineMarks {
    pub documents: i64,
    pub claim_rows: i64,
    pub claims_gone: i64,
    /// `vector_meta` rows with a `dirty` count: one per vector table written, one for the graph.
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
            "엔진이 직접 쓴 흔적: document {} · claim_row {} · claim_gone {} · 쓰기 표식(벡터 표·그래프) {}",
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
            " | 지난 채우기가 끝나지 않은 채임"
        } else {
            ""
        };
        format!("pg 에 없는 행: {only} | {}{died}", self.marks.line())
    }

    /// What to tell the operator when `blocks`: three situations, three ways on.
    #[must_use]
    pub fn advice(&self) -> String {
        if self.marks.any() && self.unfinished_fill {
            format!("엔진이 끝나지 않은 사본 위에 씀. {WAY_OUT}")
        } else if self.marks.any() {
            "엔진이 Surreal 에 직접 쓴 뒤임(전환 뒤). pg 로 돌아가려면 carry-back. 그래도 버릴 때만: 엔진을 멈추고 \
             make backup-db 뒤 make backup-surreal PAIR=<그 .dump> 로 떠 두고 vector-fill --discard-surreal-writes"
                .to_owned()
        } else {
            "엔진이 쓴 흔적은 없음: 위 행은 채운 뒤 pg 에서 지워졌을 수 있음. pg 가 지운 것이 맞으면 \
             vector-fill --discard-surreal-writes, pg 가 잃은 것이면 Surreal 이 마지막 사본이니 make backup-db 와 make backup-surreal PAIR=<그 .dump> 부터"
                .to_owned()
        }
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
    /// The other way round: a search in that project does not find these.
    pub short: Vec<ShortTable>,
}

/// A project table that lacks rows `chunk` has for its project. A project without a table is not
/// one: its searches read `chunk`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortTable {
    pub table: String,
    /// Chunks of the project.
    pub chunks: usize,
    pub missing: Vec<String>,
}

impl ShortTable {
    #[must_use]
    pub fn line(&self) -> String {
        format!("{} {}/{}", self.table, self.missing.len(), self.chunks)
    }

    fn seen_twice(mut self, again: &[Self]) -> Option<Self> {
        let now = again.iter().find(|s| s.table == self.table)?;
        self.missing.retain(|k| now.missing.contains(k));
        (!self.missing.is_empty()).then_some(self)
    }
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
            && self.project_chunks_off.is_empty()
            && self.short.is_empty())
    }

    /// Keep only what `again` also reports: the tables are read one after the other while the
    /// engine writes, so one reading can catch a write halfway between two of them.
    fn seen_twice(mut self, again: &Self) -> Self {
        self.claims_off.retain(|k| again.claims_off.contains(k));
        self.chunks_without_document
            .retain(|k| again.chunks_without_document.contains(k));
        self.project_chunks_off
            .retain(|k| again.project_chunks_off.contains(k));
        let short = std::mem::take(&mut self.short);
        self.short = (short.into_iter())
            .filter_map(|s| s.seen_twice(&again.short))
            .collect();
        self
    }

    #[must_use]
    pub fn line(&self) -> String {
        // First: a half copy explains its own empty tables.
        let verdict = if self.unfinished_fill {
            "어긋남: 채우기가 끝나지 않은 채 엔진이 씀"
        } else if !self.measured() {
            "못 잼: 빈 표가 있음"
        } else if self.has_broken() {
            "어긋남"
        } else {
            "맞음"
        };
        let short = if self.short.is_empty() {
            "0".to_owned()
        } else {
            let lines: Vec<String> = self.short.iter().map(ShortTable::line).collect();
            lines.join(", ")
        };
        format!(
            "전환 뒤 — pg 는 더 안 쓰이므로 대조하지 않고 Surreal 안에서 봄: document {} · chunk {} · \
             claim_row {} | claim(open) 어긋남 {} · chunk 의 문서 없음 {} · 프로젝트 표의 chunk 없음 {} · \
             프로젝트 표에 빠진 chunk {short} | {verdict}",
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
    project: String,
}

/// Keys of `have` that `known` lacks.
fn lacking(have: &[String], known: &HashSet<&String>) -> Vec<String> {
    have.iter()
        .filter(|k| !known.contains(k))
        .cloned()
        .collect()
}

fn short_tables(notes: &[ChunkNote], held: &BTreeMap<String, Vec<String>>) -> Vec<ShortTable> {
    let mut wanted: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for note in notes {
        if let Ok(table) = ProjectTable::parse(&note.project) {
            let keys = wanted.entry(table.name().to_owned()).or_default();
            keys.push(note.cid.clone());
        }
    }
    held.iter()
        .filter_map(|(table, keys)| {
            let chunks = wanted.get(table)?;
            let missing = lacking(chunks, &keys.iter().collect());
            (!missing.is_empty()).then(|| ShortTable {
                table: table.clone(),
                chunks: chunks.len(),
                missing,
            })
        })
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

    pub async fn require_filled(&self, store: &Store) -> Result<()> {
        self.define_database().await?;
        let state = if self.table_names().await?.iter().any(|t| t == "vector_meta") {
            let sql = "SELECT VALUE state FROM vector_meta:fill;";
            first_statement(sql, self.rows::<String>(sql).await?)?.pop()
        } else {
            None
        };
        let found = match state.as_deref() {
            Some("done") => return Ok(()),
            Some(_) => "running(채우는 중이거나 채우다 죽음)",
            None => {
                let has_notes: bool = store
                    .db()
                    .await?
                    .query_one("SELECT EXISTS (SELECT 1 FROM document);", &[])
                    .await
                    .context("look for notes in pgvector")?
                    .get(0);
                if !has_notes && !self.wipe_loss(store).await?.blocks() {
                    let tables = self.fill_with(store, Wipe::Unwritten).await?;
                    ensure!(
                        tables.iter().all(FillTable::same),
                        "backend=surreal 의 첫 빈 채우기가 pg 와 다름. vector-check 로 볼 것"
                    );
                    return Ok(());
                }
                "없음"
            }
        };
        bail!(
            "backend=surreal 인데 SurrealDB 의 채움 표시가 {found} 이라 시작하지 않음. \
             docker compose stop boring-drudge 뒤 docker compose run --rm boring-drudge drudge vector-fill 이 \
             성공하면 docker compose up -d boring-drudge. vector-fill 이 엔진이 쓴 흔적으로 거절하면: {WAY_OUT}"
        )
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
        let merges = self.name_merges_only_here(&db).await?;
        if merges > 0 {
            only_surreal.push(("subject_alias", merges));
        }
        Ok(WipeLoss {
            marks: self.engine_marks().await?,
            only_surreal,
            unfinished_fill: self.unfinished_fill().await?,
        })
    }

    /// The point of no return: `ddl` empties the tables that carry the marks, in one transaction
    /// with the look at them. An overlapping engine write that changes a deleted row conflicts; one
    /// that only adds rows does not, but they outlive this with their mark. A graph write's first
    /// mark is such a row, and its edge goes later, so `TOUCH` makes the two meet.
    ///
    /// Only those tables: the chunks' indexes in the same transaction got the server OOM-killed
    /// (100,000 chunks, 8 GiB).
    pub(super) async fn begin_wipe(&self, ddl: &str, wipe: Wipe) -> Result<()> {
        const TOUCH: &str = "UPSERT vector_meta:graph SET dirty = 1; DELETE vector_meta:graph;";
        let sql = match wipe {
            Wipe::Unwritten => format!("{}\n{TOUCH}\n{ddl}", refuse_if_written()),
            Wipe::Anyway => format!("{TOUCH}\n{ddl}"),
        };
        let wiped = self
            .retrying(TxPlace::Doc, || async {
                Ok(match self.tx_once(&sql).await? {
                    Attempt::Done(_) => Attempt::Done(()),
                    Attempt::Conflict(m) => Attempt::Conflict(m),
                })
            })
            .await;
        match wiped {
            Err(e) if e.to_string().contains(WRITTEN) => {
                let now = WipeLoss {
                    marks: self.engine_marks().await?,
                    only_surreal: Vec::new(),
                    unfinished_fill: self.unfinished_fill().await?,
                };
                bail!(
                    "vector-fill 거절: 잃을 것이 없다고 본 뒤 비우기 전에 엔진이 Surreal 에 씀 — 아무것도 안 지움. {}. {}",
                    now.marks.line(),
                    now.advice()
                )
            }
            // A lost answer (timeout) does not say whether the server committed.
            other => other.context(
                "vector-fill: 비우기를 확인 못 함 — 저장소는 그대로이거나 비우기 시작했음(vector-check 로 볼 것)",
            ),
        }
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
        let notes = self.chunk_notes().await?;
        let known: HashSet<&String> = documents.iter().collect();
        let chunks_without_document = notes
            .iter()
            .filter(|c| !known.contains(&c.source_path))
            .map(|c| c.cid.clone())
            .collect();
        let in_chunk: HashSet<&String> = notes.iter().map(|c| &c.cid).collect();
        let held = self.project_rows().await?;
        let project_chunks_off = held
            .values()
            .flat_map(|keys| lacking(keys, &in_chunk))
            .collect();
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
            short: short_tables(&notes, &held),
        })
    }

    async fn chunk_notes(&self) -> Result<Vec<ChunkNote>> {
        self.paged("SELECT cid, source_path, project FROM chunk")
            .await
    }

    /// Keys of each project table, by table name.
    async fn project_rows(&self) -> Result<BTreeMap<String, Vec<String>>> {
        let mut held = BTreeMap::new();
        for table in self.project_tables().await? {
            let keys = self.table_keys(&super::quote_ident(&table)).await?;
            held.insert(table, keys);
        }
        Ok(held)
    }

    /// `SelfCheck::short` for a store the engine has not written: pg has no project tables, so
    /// comparing with it does not see them.
    ///
    /// # Errors
    /// A read failed.
    pub async fn short_project_tables(&self) -> Result<Vec<ShortTable>> {
        Ok(short_tables(
            &self.chunk_notes().await?,
            &self.project_rows().await?,
        ))
    }

    /// Every row of a `SELECT` without its own `LIMIT`, a page at a time like `table_keys`.
    pub(super) async fn paged<T: serde::de::DeserializeOwned>(
        &self,
        select: &str,
    ) -> Result<Vec<T>> {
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
    use super::{EngineMarks, SelfCheck, SurrealClient, Wipe, WipeLoss, marked_tables};
    use crate::store::GraphOp;

    /// The wipe is held open after its look at the marks and its deletes; an owner's verdict, a
    /// claim's speaker, a note's sha commits in that moment.
    #[tokio::test]
    #[ignore = "needs a throwaway surreal: BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
    #[allow(clippy::expect_used)]
    async fn a_write_committed_inside_the_wipe_calls_it_off() {
        let name = format!("wipe_open_{}", std::process::id());
        let url = std::env::var("BORING_TEST_SURREAL_URL").expect("BORING_TEST_SURREAL_URL");
        let config: crate::config::SurrealConfig = serde_json::from_value(
            serde_json::json!({"url": url, "namespace": name, "database": name}),
        )
        .expect("config");
        let settings = config.settings(&|k| std::env::var(k).ok()).expect("set");
        let client = SurrealClient::new(settings).expect("client");
        client.define_database().await.expect("database");
        let verdict = |judge| GraphOp::edge("session:s", "doc:/w/a.md", "used", Some(judge));
        for (what, kept) in [
            ("verdict", "SELECT VALUE judge FROM edge;"),
            ("owner", "SELECT VALUE said_by FROM claim_row;"),
            ("sha2", "SELECT VALUE sha FROM document;"),
        ] {
            client.run(&marked_tables()).await.expect("tables");
            client.graph_write(&[verdict("inferred")]).await.expect("a");
            let as_a_fill_leaves_it = "DELETE vector_meta;
                 UPSERT claim_row:c SET cid = 'c', subject = 's', predicate = 'p', value = 'v',
                   source_path = '/w/a.md', valid_from_us = 1, kind = 'fact',
                   confidence = 'certain', era = 'unanchored';
                 UPSERT document:d SET cid = 'd', source_path = '/w/a.md', origin = 'personal',
                   project = 'p', kind = 'note', tags = [], sha = 'sha1', extracted_sha = '',
                   updated_us = 1, author = 'agent';";
            client.run(as_a_fill_leaves_it).await.expect("rows");

            let wiper = client.clone();
            let held = format!("{} SLEEP 1500ms;", marked_tables());
            let wiping =
                tokio::spawn(async move { wiper.begin_wipe(&held, Wipe::Unwritten).await });
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let wrote = match what {
                "owner" => client.claim_said_by("s", "p", "/w/a.md", Some(what)).await,
                "sha2" => client.set_doc_sha("/w/a.md", what).await,
                _ => client.graph_write(&[verdict("owner")]).await,
            };
            wrote.expect(what);
            assert!(!wiping.is_finished(), "{what} landed inside the wipe");
            let said = wiping.await.expect("join").expect_err(what);
            assert!(said.to_string().contains("비우기 전에 엔진이"), "{said:#}");
            let left = client.run(kept).await.expect("read");
            let value = if what == "verdict" { "owner" } else { what };
            assert_eq!(left[0], serde_json::json!([value]), "{what}");
        }
        let drop = format!("REMOVE NAMESPACE {name};");
        client.run(&drop).await.expect("drop");
    }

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
