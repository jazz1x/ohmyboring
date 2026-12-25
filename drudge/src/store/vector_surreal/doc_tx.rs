//! C-SURALL2 C0b1 bundle 1: a note's `document` and `chunk` rows are written by the engine straight
//! into Surreal on `backend=surreal`. pg no longer receives them, and `mirror` / `catch_up` no
//! longer copy these two tables (they would delete a row pg lacks).
//!
//! One note is one `BEGIN ... COMMIT` request, the Z1 shape (`claim_tx.rs`): a guard row per note
//! is bumped first, so two writers of one note meet in a write-write conflict and the loser's
//! whole script is sent again (`TX_RETRIES`, same cap as the claim writes). The reads that decide
//! inside the script (`$old` extracted_sha, the chunk ids that are no longer wanted, the dirty
//! count) are `LET`s over Surreal's own rows, so they see a value changed only in Surreal.
//!
//! Chunks of the note go to the global `chunk` table and to the table of the note's project
//! (`chunk_p_<slug>`); every other project table loses this note's chunks (the note changed
//! project). The stale tail of a re-ingested note is deleted by cid, not by a `chunk_idx`: the
//! Surreal chunk row has no such column. `vector_meta:<table>.dirty` is bumped inside the same
//! transaction, so the HNSW swap sees what the write changed.
//!
//! Z4: after B, pg does not receive Surreal writes. The Z4 rehearsal "all-table diff 0/N" is
//! measured after `fill_from` aligns pg and Surreal right before the switch-over; no
//! `backend=surreal` live, Z4 rehearsal or live-copy measurement until every table bundle is
//! closed. Bundle 3 closed them: a note's ingest is Surreal commits only (document+chunk here, the
//! graph in `graph_tx.rs`, each claim in `claim_tx.rs`), and pg's request transaction holds no row.

use std::time::SystemTime;

use anyhow::Result;

use super::claim_tx::{Attempt, TABLES_STALE, TxPlace, delete_claims_sql};
use super::{
    PROJECT_TABLE_PREFIX, ProjectTable, SurrealClient, chunk_ddl, first_statement, floats,
    micros_to_time, quote_ident, text, texts,
};

/// One chunk of a note, in the terms `Store::upsert_chunk_on` takes.
#[derive(Debug, Clone, Copy)]
pub struct NoteChunk<'a> {
    pub id: &'a str,
    pub content: &'a str,
    pub embedding: &'a [f32],
}

/// A note's document row and the whole set of its chunks.
#[derive(Debug, Clone, Copy)]
pub struct NoteWrite<'a> {
    pub path: &'a str,
    pub origin: &'a str,
    pub project: &'a str,
    pub kind: &'a str,
    pub title: Option<&'a str>,
    pub tags: &'a [String],
    pub sha: &'a str,
    pub author: &'a str,
    pub updated_us: i64,
    pub chunks: &'a [NoteChunk<'a>],
    pub dim: usize,
}

fn chunk_row(w: &NoteWrite<'_>, c: &NoteChunk<'_>) -> String {
    format!(
        "{{cid: {}, source_path: {}, project: {}, doc_updated_us: {}, content: {}, origin: {}, \
         embedding: {}}}",
        text(c.id),
        text(w.path),
        text(w.project),
        w.updated_us,
        text(c.content),
        text(w.origin),
        floats(c.embedding)
    )
}

/// The dirty bump of one table: its stale rows (`$gone<i>`) plus the rows written now.
fn dirty_bump(table: &str, i: usize, written: &str) -> String {
    format!(
        "UPSERT type::record('vector_meta', {t}) SET dirty = (dirty ?? 0) + {written} + array::len($gone{i});",
        t = text(table)
    )
}

/// The statements that bring one chunk table level with the note: keep `$keep`, delete the rest
/// of this note's rows, bump the dirty count. The rows go by their keys (a chunk row is keyed by
/// its `cid`): `DELETE .. WHERE source_path = .. AND !(cid INSIDE ..)` is a scan of the whole table
/// on v3.3.5 (4.3 seconds on the 71,533-row `chunk` for a note that has nothing to delete), while
/// the `SELECT` beside it reads the `source_path` index.
fn table_sql(table: &str, i: usize, path: &str, written: &str) -> String {
    let q = quote_ident(table);
    format!(
        "LET $gone{i} = (SELECT VALUE cid FROM {q} WHERE source_path = {path} AND !(cid INSIDE $keep));
         DELETE array::map($gone{i}, |$c| type::record({name}, $c));
         {bump}",
        name = text(table),
        bump = dirty_bump(table, i, written)
    )
}

/// The row that the maker of a project table and a note leaving that project both write, so that
/// the two conflict when they overlap: the maker would copy the leaving chunks from its snapshot,
/// and the note cannot delete them from a table it does not see yet.
fn table_guard(table: &str) -> String {
    format!("UPSERT type::record('doc_guard', {table}) SET n = (n ?? 0) + 1;")
}

fn make_table_sql(table: &ProjectTable, dim: usize) -> String {
    format!(
        "{guard}
         {ddl}
         FOR $r IN (SELECT cid, source_path, project, doc_updated_us, content, origin, embedding \
         FROM chunk WHERE project = {slug}) {{ UPSERT type::record({name}, $r.cid) CONTENT $r; }};",
        guard = table_guard(&text(table.name())),
        ddl = chunk_ddl(table.name(), dim),
        slug = text(table.slug()),
        name = text(table.name())
    )
}

/// For a transaction that takes chunks of `path` out of every project table but `stays`' (`tables`
/// was listed before it began): conflict with a maker of such a table, and throw when one was made
/// since the listing, so that the caller lists again.
fn leaving_sql(path: &str, stays: Option<&str>, tables: &[String]) -> String {
    format!(
        "FOR $was IN array::distinct(SELECT VALUE project FROM chunk WHERE source_path = {path} AND project != {stays}) {{ {guard} }};
         LET $made = array::filter(object::keys((INFO FOR DB).tables), |$t| string::starts_with($t, '{PROJECT_TABLE_PREFIX}'));
         IF array::len(array::complement($made, {known})) > 0 {{ THROW '{TABLES_STALE}' }};",
        stays = stays.map_or_else(|| "NONE".to_owned(), text),
        guard = table_guard(&format!("string::concat('{PROJECT_TABLE_PREFIX}', $was)")),
        known = texts(tables),
    )
}

fn note_sql(w: &NoteWrite<'_>, own: Option<&ProjectTable>, tables: &[String]) -> String {
    let p = text(w.path);
    let keep: Vec<String> = w.chunks.iter().map(|c| c.id.to_owned()).collect();
    let rows: Vec<String> = w.chunks.iter().map(|c| chunk_row(w, c)).collect();
    let written = "array::len($new)";
    let title = w
        .title
        .map_or_else(String::new, |t| format!("title: {},", text(t)));
    let own_upsert = own.map_or_else(String::new, |t| {
        format!(
            "UPSERT type::record({}, $r.cid) CONTENT $r;",
            text(t.name())
        )
    });
    let mut sql = format!(
        "UPSERT type::record('doc_guard', {p}) SET n = (n ?? 0) + 1;
         {leaving}
         LET $keep = {keep};
         LET $old = (SELECT VALUE extracted_sha FROM document WHERE source_path = {p})[0];
         UPSERT type::record('document', {p}) CONTENT {{cid: {p}, source_path: {p}, origin: {o}, \
         project: {pr}, kind: {k}, {title} tags: {tags}, sha: {sha}, extracted_sha: ($old ?? ''), \
         updated_us: {us}, author: {au}, via: 'surreal', ingested_us: time::micros(time::now())}};
         LET $new = array::complement([{rows}], (SELECT cid, source_path, project, doc_updated_us, \
         content, origin, embedding FROM array::map($keep, |$c| type::record('chunk', $c))));
         FOR $r IN $new {{ UPSERT type::record('chunk', $r.cid) CONTENT $r; {own_upsert} }};
         {chunk_level}",
        leaving = leaving_sql(&p, Some(w.project), tables),
        keep = texts(&keep),
        o = text(w.origin),
        pr = text(w.project),
        k = text(w.kind),
        tags = texts(w.tags),
        sha = text(w.sha),
        us = w.updated_us,
        au = text(w.author),
        rows = rows.join(","),
        chunk_level = table_sql("chunk", 0, &p, written),
    );
    for (i, table) in tables.iter().enumerate() {
        sql.push('\n');
        if own.is_some_and(|t| t.name() == table) {
            sql.push_str(&table_sql(table, i + 1, &p, written));
        } else {
            let q = quote_ident(table);
            sql = format!(
                "{sql}LET $gone{n} = (SELECT VALUE cid FROM {q} WHERE source_path = {p});
                 DELETE {q} WHERE source_path = {p};
                 {bump}",
                n = i + 1,
                bump = dirty_bump(table, i + 1, "0")
            );
        }
    }
    sql
}

fn delete_sql(path: &str, tables: &[String]) -> String {
    let p = text(path);
    let mut sql = format!(
        "UPSERT type::record('doc_guard', {p}) SET n = (n ?? 0) + 1;
         {leaving}
         DELETE type::record('document', {p});
         LET $gone0 = (SELECT VALUE cid FROM chunk WHERE source_path = {p});
         DELETE chunk WHERE source_path = {p};
         {bump}",
        leaving = leaving_sql(&p, None, tables),
        bump = dirty_bump("chunk", 0, "0")
    );
    for (i, table) in tables.iter().enumerate() {
        let q = quote_ident(table);
        let n = i + 1;
        sql = format!(
            "{sql}\nLET $gone{n} = (SELECT VALUE cid FROM {q} WHERE source_path = {p});
             DELETE {q} WHERE source_path = {p};
             {bump}",
            bump = dirty_bump(table, n, "0")
        );
    }
    format!("{sql}\n{}", delete_claims_sql(path))
}

impl SurrealClient {
    /// The project's table when its slug can name one. A slug that cannot (empty, a character
    /// outside `[a-z0-9_-]`) keeps the note's chunks in the global table only, and says so.
    fn own_project_table(project: &str) -> Option<ProjectTable> {
        match ProjectTable::parse(project) {
            Ok(table) => Some(table),
            Err(e) => {
                eprintln!("[vector] surreal: {e} — chunk 는 global 테이블에만 씀");
                None
            }
        }
    }

    /// A project table that does not exist yet is made from the chunks Surreal already holds for
    /// that project (the global table is the source), then written like any other.
    ///
    /// Definition and copy are one transaction: every later write takes a table that exists as
    /// whole and copies nothing into it, so one left behind by a failed copy would hide the
    /// project's older chunks for good.
    async fn create_project_table_from_chunks(
        &self,
        table: &ProjectTable,
        dim: usize,
    ) -> Result<()> {
        let sql = make_table_sql(table, dim);
        self.retrying(TxPlace::Doc, || async {
            let sent = self.tx_once(&sql).await;
            if matches!(sent, Ok(Attempt::Done(_))) {
                return Ok(Attempt::Done(()));
            }
            // Another writer of the project may have made it first, and then it is whole.
            if self
                .project_tables()
                .await?
                .iter()
                .any(|t| t == table.name())
            {
                return Ok(Attempt::Done(()));
            }
            Ok(match sent? {
                Attempt::Done(_) => Attempt::Done(()),
                Attempt::Conflict(m) => Attempt::Conflict(m),
            })
        })
        .await
    }

    /// Write a note's `document` row and its whole chunk set in one Surreal transaction.
    ///
    /// # Errors
    /// A statement failed, or the note stayed in conflict for more than `tx_retries` resends.
    pub async fn write_note(&self, w: &NoteWrite<'_>) -> Result<()> {
        self.ensure_via_field().await?;
        let own = Self::own_project_table(w.project);
        self.retrying(TxPlace::Doc, || async {
            let mut tables = self.project_tables().await?;
            if let Some(t) = &own
                && !tables.iter().any(|n| n == t.name())
            {
                self.create_project_table_from_chunks(t, w.dim).await?;
                tables.push(t.name().to_owned());
            }
            let sql = note_sql(w, own.as_ref(), &tables);
            Ok(match self.tx_once(&sql).await? {
                Attempt::Done(_) => Attempt::Done(()),
                Attempt::Conflict(m) => Attempt::Conflict(m),
            })
        })
        .await
    }

    /// Remove a note's `document` row, every chunk of it and every claim row it owns, sealed
    /// history included, in one transaction (`Store::delete_document`'s document, chunk and claim
    /// half; its edges go in `graph_tx.rs`).
    ///
    /// # Errors
    /// A statement failed, or the note stayed in conflict for more than `tx_retries` resends.
    pub async fn delete_note(&self, path: &str) -> Result<()> {
        self.retrying(TxPlace::Doc, || async {
            let sql = delete_sql(path, &self.project_tables().await?);
            Ok(match self.tx_once(&sql).await? {
                Attempt::Done(_) => Attempt::Done(()),
                Attempt::Conflict(m) => Attempt::Conflict(m),
            })
        })
        .await
    }

    /// Move only the stored change-detection sha of an existing note (`Store::set_doc_sha`).
    ///
    /// # Errors
    /// A statement failed, or the note stayed in conflict for more than `tx_retries` resends.
    pub async fn set_doc_sha(&self, path: &str, sha: &str) -> Result<()> {
        self.ensure_via_field().await?;
        let p = text(path);
        let sql = format!(
            "UPSERT type::record('doc_guard', {p}) SET n = (n ?? 0) + 1;
             UPDATE document SET sha = {sha}, via = 'surreal' WHERE source_path = {p};",
            sha = text(sha)
        );
        self.retrying(TxPlace::Doc, || async {
            Ok(match self.tx_once(&sql).await? {
                Attempt::Done(_) => Attempt::Done(()),
                Attempt::Conflict(m) => Attempt::Conflict(m),
            })
        })
        .await
    }

    /// `Store::doc_updated_at`: the note's mtime as Surreal holds it, `now()` when it has no row
    /// (the same graceful answer pg gives).
    ///
    /// # Errors
    /// The read failed, or the stored time is before 1970.
    pub async fn doc_updated_at(&self, path: &str) -> Result<SystemTime> {
        let sql = format!(
            "SELECT VALUE updated_us FROM document WHERE source_path = {};",
            text(path)
        );
        let found = first_statement(&sql, self.rows::<i64>(&sql).await?)?;
        match found.first() {
            Some(us) => micros_to_time(*us, "document.updated_us"),
            None => Ok(SystemTime::now()),
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use std::time::Duration;

    use super::{
        Attempt, NoteChunk, NoteWrite, ProjectTable, SurrealClient, TABLES_STALE, TxPlace,
        chunk_ddl, delete_sql, make_table_sql, note_sql,
    };

    const DIM: usize = 4;
    const OLD: &str = "/w/old.md";
    const STAYING: &str = "/w/staying.md";

    /// How `OLD` leaves project `alpha`.
    #[derive(Debug, Clone, Copy)]
    enum Leave {
        Delete,
        Move,
    }

    fn note<'a>(path: &'a str, project: &'a str, chunks: &'a [NoteChunk<'a>]) -> NoteWrite<'a> {
        NoteWrite {
            path,
            origin: "personal",
            project,
            kind: "note",
            title: None,
            tags: &[],
            sha: "sha",
            author: "unknown",
            updated_us: 1,
            chunks,
            dim: DIM,
        }
    }

    impl Leave {
        async fn run(self, client: &SurrealClient) -> anyhow::Result<()> {
            match self {
                Self::Delete => client.delete_note(OLD).await,
                Self::Move => write(client, OLD, "beta").await,
            }
        }

        fn sql(self, tables: &[String]) -> String {
            match self {
                Self::Delete => delete_sql(OLD, tables),
                Self::Move => {
                    let beta = ProjectTable::parse("beta").expect("slug");
                    note_sql(&note(OLD, "beta", &[]), Some(&beta), tables)
                }
            }
        }
    }

    async fn write(client: &SurrealClient, path: &str, project: &str) -> anyhow::Result<()> {
        let id = format!("{path}#0");
        let chunks = [NoteChunk {
            id: &id,
            content: "c",
            embedding: &[1.0, 0.0, 0.0, 0.0],
        }];
        client.write_note(&note(path, project, &chunks)).await
    }

    /// A store where `beta` has a table, and `alpha` has two notes and none.
    async fn store(name: &str) -> SurrealClient {
        let url = std::env::var("BORING_TEST_SURREAL_URL").expect("BORING_TEST_SURREAL_URL");
        let name = format!("leaving_{name}_{}", std::process::id()).to_lowercase();
        let config: crate::config::SurrealConfig = serde_json::from_value(
            serde_json::json!({"url": url, "namespace": name, "database": name}),
        )
        .expect("config");
        let settings = config.settings(&|k| std::env::var(k).ok()).expect("set");
        let client = SurrealClient::new(settings).expect("client");
        client.define_database().await.expect("database");
        let tables = "DEFINE TABLE document; DEFINE TABLE claim; DEFINE TABLE claim_row;
                      DEFINE TABLE vector_meta; DEFINE TABLE doc_guard;";
        let ddl = format!("{}{tables}", chunk_ddl("chunk", DIM));
        client.run(&ddl).await.expect("tables");
        for (path, project) in [("/w/b.md", "beta"), (OLD, "alpha"), (STAYING, "alpha")] {
            write(&client, path, project).await.expect("note");
        }
        client
            .write_retrying(TxPlace::Doc, "REMOVE TABLE chunk_p_alpha;")
            .await
            .expect("alpha loses its table");
        client
    }

    async fn alpha_is_level(client: &SurrealClient, case: &str) {
        let sql = "SELECT VALUE cid FROM chunk WHERE project = 'alpha' ORDER BY cid;
                   SELECT VALUE cid FROM chunk_p_alpha ORDER BY cid;";
        let rows = client.run(sql).await.expect("read");
        assert_eq!(
            rows[0],
            serde_json::json!([format!("{STAYING}#0")]),
            "{case}"
        );
        assert_eq!(
            rows[1], rows[0],
            "{case}: the table holds what the project holds"
        );
    }

    /// `sql`, held open after its last statement while `meanwhile` runs to its end.
    async fn held(
        client: &SurrealClient,
        sql: String,
        meanwhile: impl Future<Output = anyhow::Result<()>>,
    ) -> Attempt<Vec<serde_json::Value>> {
        let holder = client.clone();
        let sql = format!("{sql} SLEEP 1500ms;");
        let holding = tokio::spawn(async move { holder.tx_once(&sql).await });
        tokio::time::sleep(Duration::from_millis(500)).await;
        meanwhile.await.expect("the other side commits");
        assert!(!holding.is_finished(), "it committed inside the held one");
        holding.await.expect("join").expect("an answer")
    }

    #[tokio::test]
    #[ignore = "needs a throwaway surreal: BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
    async fn a_note_leaving_a_project_and_the_maker_of_its_table_conflict() {
        let alpha = ProjectTable::parse("alpha").expect("slug");
        for leave in [Leave::Delete, Leave::Move] {
            let client = store(&format!("maker_{leave:?}")).await;
            let making = make_table_sql(&alpha, DIM);
            let made = held(&client, making, leave.run(&client)).await;
            assert!(matches!(made, Attempt::Conflict(_)), "{leave:?}: maker");
            let again = client.create_project_table_from_chunks(&alpha, DIM).await;
            again.expect("the maker again");
            alpha_is_level(&client, &format!("{leave:?} inside the copy")).await;

            let client = store(&format!("leaver_{leave:?}")).await;
            let leaving = leave.sql(&client.project_tables().await.expect("tables"));
            let making = client.create_project_table_from_chunks(&alpha, DIM);
            let left = held(&client, leaving, making).await;
            assert!(matches!(left, Attempt::Conflict(_)), "{leave:?}: leaver");
            leave.run(&client).await.expect("the leaver again");
            alpha_is_level(&client, &format!("copy inside the {leave:?}")).await;
        }
    }

    #[tokio::test]
    #[ignore = "needs a throwaway surreal: BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
    async fn a_table_made_after_the_listing_sends_the_leaving_note_back_to_list_again() {
        let alpha = ProjectTable::parse("alpha").expect("slug");
        for leave in [Leave::Delete, Leave::Move] {
            let client = store(&format!("listing_{leave:?}")).await;
            let stale = leave.sql(&client.project_tables().await.expect("tables"));
            let made = client.create_project_table_from_chunks(&alpha, DIM).await;
            made.expect("made");
            let left = client.tx_once(&stale).await.expect("an answer");
            assert!(matches!(left, Attempt::Conflict(_)), "{leave:?}");
            leave.run(&client).await.expect("listed again");
            alpha_is_level(&client, &format!("{leave:?}")).await;
        }
    }

    /// The whole call, not its transaction alone: the table is made after `leave` has listed the
    /// tables and before its transaction is sent (held there, so no clock decides), so `leave`
    /// loses once and must list the tables again.
    async fn leaves_the_table_made_meanwhile(leave: Leave) {
        let client = store(&format!("whole_{leave:?}")).await;
        let alpha = ProjectTable::parse("alpha").expect("slug");
        let before = client.tx_count(TxPlace::Doc);
        let gate = client.hold_next_tx();
        let leaver = client.clone();
        let leaving = tokio::spawn(async move { leave.run(&leaver).await });
        gate.reached.notified().await;
        let made = client.create_project_table_from_chunks(&alpha, DIM).await;
        made.expect("made");
        gate.go.notify_one();
        leaving.await.expect("join").expect("left");
        let after = client.tx_count(TxPlace::Doc);
        // Once for the stale listing; an engine conflict on top of it is possible, so not `== 1`.
        assert!(
            after.conflicts > before.conflicts,
            "the call never lost, so never listed again"
        );
        alpha_is_level(&client, &format!("{leave:?}")).await;
    }

    #[tokio::test]
    #[ignore = "needs a throwaway surreal: BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
    async fn a_note_deleted_while_the_table_is_made_leaves_the_table_too() {
        leaves_the_table_made_meanwhile(Leave::Delete).await;
    }

    #[tokio::test]
    #[ignore = "needs a throwaway surreal: BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
    async fn a_note_moved_while_the_table_is_made_leaves_the_table_too() {
        leaves_the_table_made_meanwhile(Leave::Move).await;
    }

    /// The control: the guard statements throw nothing when no table was made since the listing.
    #[tokio::test]
    #[ignore = "needs a throwaway surreal: BORING_TEST_SURREAL_URL, BORING_SURREAL_PASSWORD"]
    async fn a_leaving_note_with_a_fresh_listing_is_not_sent_back() {
        let alpha = ProjectTable::parse("alpha").expect("slug");
        for leave in [Leave::Delete, Leave::Move] {
            let client = store(&format!("fresh_{leave:?}")).await;
            let made = client.create_project_table_from_chunks(&alpha, DIM).await;
            made.expect("made");
            let sql = leave.sql(&client.project_tables().await.expect("tables"));
            // A plain engine conflict is not what this is about: seen once in some 60 runs.
            let left = client.retrying(TxPlace::Doc, || async {
                let sent = client.tx_once(&sql).await?;
                if let Attempt::Conflict(m) = &sent {
                    assert!(!m.contains(TABLES_STALE), "{leave:?}: {m}");
                }
                Ok(sent)
            });
            left.await.expect("left");
            alpha_is_level(&client, &format!("{leave:?}")).await;
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod save1_forms {
    use super::*;

    /// C-SUR-SAVE1: `DELETE <table> WHERE source_path = .. AND !(cid INSIDE ..)` scans the whole
    /// table on v3.3.5 (4.3 seconds on `chunk`); the stale rows go by their keys.
    #[test]
    fn a_note_write_deletes_stale_chunks_by_key_not_by_a_condition() {
        let tables = vec!["chunk_p_alpha".to_owned(), "chunk_p_beta".to_owned()];
        let own = ProjectTable::parse("alpha").expect("a table name");
        let w = NoteWrite {
            path: "/w/a.md",
            origin: "personal",
            project: "alpha",
            kind: "note",
            title: None,
            tags: &[],
            sha: "s",
            author: "agent",
            updated_us: 1,
            chunks: &[],
            dim: 1,
        };
        let sql = note_sql(&w, Some(&own), &tables);
        for line in sql.split(';').map(str::trim) {
            if line.starts_with("DELETE ") {
                assert!(
                    !line.contains("INSIDE"),
                    "a DELETE with INSIDE scans the table: {line}"
                );
            }
        }
        assert!(sql.contains("DELETE array::map($gone0,"), "{sql}");
    }
}
