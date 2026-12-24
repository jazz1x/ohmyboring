//! C-SURALL2 Z2 reads: what `backend=surreal` answers out of Surreal for the four `code_index`
//! tables. pg is not asked. The code rows are written to Surreal directly by `code-sync`.
//!
//! Each reader is the SurrealQL of one pg query in `code_index/store.rs`, condition for condition.
//! Where pg orders by the column collation (`qualified_name`, paths) Surreal orders with
//! `COLLATE`; rows tied on every sort key have no defined order on either side.

use std::cmp::Ordering;
use std::collections::HashMap;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::{SurrealClient, first_statement, micros_to_time, text};
use crate::code_index::{CodeRelation, CodeSearchHit, CodeSymbolDetail, RepositoryStatus};

/// Rows the code search returns, the pg query's `LIMIT`.
const CODE_SEARCH_LIMIT: usize = 20;

#[derive(Deserialize)]
struct RepoRow {
    cid: String,
    name: String,
    root_path: String,
    language: String,
    last_synced_us: i64,
}

#[derive(Deserialize)]
struct RepoCount {
    repository_id: String,
    n: i64,
}

#[derive(Deserialize)]
struct SymbolRow {
    cid: String,
    repository_id: String,
    kind: String,
    name: String,
    qualified_name: String,
    start_line: i64,
    end_line: i64,
    #[serde(default)]
    relative_path: Option<String>,
    #[serde(default)]
    rank: i32,
}

#[derive(Deserialize)]
struct RelationRow {
    kind: String,
    #[serde(default)]
    target_symbol_id: Option<String>,
    #[serde(default)]
    target_name: Option<String>,
    start_byte: i64,
    end_byte: i64,
}

fn line(value: i64, what: &str) -> Result<usize> {
    usize::try_from(value).with_context(|| format!("code index {what} {value} is negative"))
}

/// The order pg's `ORDER BY text` gives identifiers and paths under the database's `en_US.utf8`
/// collation (glibc): letters and digits first, case ignored and punctuation skipped; a tie goes
/// to the lowercase spelling, then to the punctuation. Measured on the pgvector image
/// (`parseGamma < Parse_Other < parse_token`, `a::b < a_b < ab < aB`); a non-ASCII text is only
/// as good as `char::is_alphanumeric` and `to_lowercase`.
pub(super) fn en_us_order(a: &str, b: &str) -> Ordering {
    let letters = |s: &str| -> Vec<char> {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let upper_flags = |s: &str| -> Vec<bool> {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .map(char::is_uppercase)
            .collect()
    };
    letters(a)
        .cmp(&letters(b))
        .then_with(|| upper_flags(a).cmp(&upper_flags(b)))
        .then_with(|| a.cmp(b))
}

/// pg's ascending sort puts NULL last.
fn none_last(a: Option<&str>, b: Option<&str>) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => x.cmp(y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

impl SurrealClient {
    /// `CodeIndexStore::status`.
    ///
    /// # Errors
    /// The request failed.
    pub async fn code_status(&self, repository_id: Option<&str>) -> Result<Vec<RepositoryStatus>> {
        let scope = |column: &str| {
            repository_id.map_or_else(String::new, |r| format!(" AND {column} = {}", text(r)))
        };
        let repos_sql = format!(
            "SELECT cid, name, root_path, language, last_synced_us FROM code_repository \
             WHERE true{};",
            scope("cid")
        );
        let counts = |table: &str, extra: &str, agg: &str| {
            format!(
                "SELECT repository_id, {agg} AS n FROM {table} WHERE true{extra}{} \
                 GROUP BY repository_id;",
                scope("repository_id")
            )
        };
        let statements = [
            repos_sql,
            counts("code_file", "", "count()"),
            counts("code_symbol", "", "count()"),
            counts("code_relation", "", "count()"),
            counts("code_file", " AND error_count > 0", "count()"),
            counts("code_file", "", "math::sum(error_count)"),
        ];
        let sql = statements.concat();
        let answered = self.run(&sql).await?;
        ensure!(
            answered.len() == statements.len(),
            "surreal answered {} statements to {}",
            answered.len(),
            statements.len()
        );
        let mut parts = answered.into_iter();
        let mut next = || parts.next().context("a code_status statement is missing");
        let repos: Vec<RepoRow> =
            serde_json::from_value(next()?).context("surreal code_repository rows")?;
        let mut tallies: Vec<HashMap<String, i64>> = Vec::with_capacity(5);
        for _ in 0..5 {
            let rows: Vec<RepoCount> =
                serde_json::from_value(next()?).context("surreal code_status counts")?;
            tallies.push(rows.into_iter().map(|c| (c.repository_id, c.n)).collect());
        }
        let mut out = repos
            .into_iter()
            .map(|r| {
                let n = |i: usize| tallies[i].get(&r.cid).copied().unwrap_or(0);
                Ok(RepositoryStatus {
                    last_synced_at: micros_to_time(r.last_synced_us, "code_repository")?,
                    files: line(n(0), "files")?,
                    symbols: line(n(1), "symbols")?,
                    relations: line(n(2), "relations")?,
                    files_with_errors: line(n(3), "files_with_errors")?,
                    parse_errors: line(n(4), "parse_errors")?,
                    repository_id: r.cid,
                    name: r.name,
                    root_path: r.root_path,
                    language: r.language,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        out.sort_by(|a, b| a.repository_id.cmp(&b.repository_id));
        Ok(out)
    }

    /// `CodeIndexStore::search`: symbols whose name, qualified name or file path contains the
    /// query (case-insensitive), best match first, the first 20.
    ///
    /// # Errors
    /// The request failed.
    pub async fn code_search(
        &self,
        query: &str,
        repository_id: Option<&str>,
    ) -> Result<Vec<CodeSearchHit>> {
        let needle = text(&query.to_lowercase());
        let path =
            "(SELECT VALUE relative_path FROM ONLY type::record('code_file', $parent.file_id))";
        let repo =
            repository_id.map_or_else(String::new, |r| format!(" AND repository_id = {}", text(r)));
        let sql = format!(
            "SELECT cid, repository_id, kind, name, qualified_name, start_line, end_line,
                    {path} AS relative_path,
                    (IF string::lowercase(name) = {needle} {{ 0 }}
                     ELSE IF string::starts_with(string::lowercase(name), {needle}) {{ 1 }}
                     ELSE IF string::starts_with(string::lowercase(qualified_name), {needle}) {{ 2 }}
                     ELSE {{ 3 }}) AS rank
               FROM code_symbol
              WHERE {path} != NONE{repo}
                AND (string::contains(string::lowercase(name), {needle})
                     OR string::contains(string::lowercase(qualified_name), {needle})
                     OR string::contains(string::lowercase({path}), {needle}))
              ORDER BY rank ASC;"
        );
        let mut rows: Vec<SymbolRow> = first_statement(&sql, self.rows(&sql).await?)?;
        rows.sort_by(|a, b| {
            a.rank
                .cmp(&b.rank)
                .then_with(|| en_us_order(&a.qualified_name, &b.qualified_name))
                .then_with(|| {
                    en_us_order(
                        a.relative_path.as_deref().unwrap_or(""),
                        b.relative_path.as_deref().unwrap_or(""),
                    )
                })
                .then_with(|| a.repository_id.cmp(&b.repository_id))
                .then_with(|| a.cid.cmp(&b.cid))
        });
        rows.into_iter()
            .take(CODE_SEARCH_LIMIT)
            .map(symbol_hit)
            .collect()
    }

    #[must_use]
    pub fn code_relations_query(repository: &str, symbol: &str) -> String {
        format!(
            "SELECT kind, target_symbol_id, target_name, start_byte, end_byte FROM code_relation \
             WITH INDEX code_relation_source WHERE repository_id = {} AND source_symbol_id = {};",
            text(repository),
            text(symbol)
        )
    }

    /// `CodeIndexStore::symbol`.
    ///
    /// # Errors
    /// The request failed.
    pub async fn code_symbol(&self, id: &str) -> Result<Option<CodeSymbolDetail>> {
        let sql = format!(
            "SELECT cid, repository_id, kind, name, qualified_name, start_line, end_line,
                    (SELECT VALUE relative_path FROM ONLY type::record('code_file', $parent.file_id))
                        AS relative_path
               FROM [type::record('code_symbol', {})];",
            text(id)
        );
        let rows: Vec<SymbolRow> = first_statement(&sql, self.rows(&sql).await?)?;
        let Some(row) = rows.into_iter().find(|r| r.relative_path.is_some()) else {
            return Ok(None);
        };
        let symbol = symbol_hit(row)?;
        let sql = Self::code_relations_query(&symbol.repository_id, &symbol.id);
        let mut found: Vec<RelationRow> = first_statement(&sql, self.rows(&sql).await?)?;
        found.sort_by(|a, b| {
            a.start_byte
                .cmp(&b.start_byte)
                .then_with(|| a.kind.cmp(&b.kind))
                .then_with(|| none_last(a.target_name.as_deref(), b.target_name.as_deref()))
        });
        let relations = found
            .into_iter()
            .map(|r| {
                Ok(CodeRelation {
                    kind: r.kind,
                    target_symbol_id: r.target_symbol_id,
                    target_name: r.target_name,
                    start_byte: line(r.start_byte, "start_byte")?,
                    end_byte: line(r.end_byte, "end_byte")?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(CodeSymbolDetail { symbol, relations }))
    }
}

fn symbol_hit(r: SymbolRow) -> Result<CodeSearchHit> {
    Ok(CodeSearchHit {
        start_line: line(r.start_line, "start_line")?,
        end_line: line(r.end_line, "end_line")?,
        relative_path: r.relative_path.context("a symbol without a file row")?,
        id: r.cid,
        repository_id: r.repository_id,
        kind: r.kind,
        name: r.name,
        qualified_name: r.qualified_name,
    })
}
