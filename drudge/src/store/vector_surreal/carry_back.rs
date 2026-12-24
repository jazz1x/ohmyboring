use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use pgvector::Vector;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_postgres::Transaction;

use super::graph_tx::judge_rank;
use super::{
    PROJECT_TABLE_PREFIX, SurrealClient, claim_key, edge_key, epoch_us, micros_to_time, text, texts,
};
use crate::store::Store;

const MARKER: &str = "surreal_carry_back";
const BATCH: usize = 200;
const UNSURE_NAMED: usize = 20;

const CARRIED: [&str; 7] = [
    "document",
    "chunk",
    "node",
    "edge",
    "claim_row",
    "claim_gone",
    "subject_alias",
];
const NOT_CARRIED: [&str; 13] = [
    "claim",
    "claim_slot",
    "doc_guard",
    "vector_meta",
    "fill",
    "event_log",
    "query_log",
    "recall_label",
    "sync_state",
    "code_repository",
    "code_file",
    "code_symbol",
    "code_relation",
];

fn known_table(name: &str) -> bool {
    CARRIED.contains(&name) || NOT_CARRIED.contains(&name) || name.starts_with(PROJECT_TABLE_PREFIX)
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Document {
    cid: String,
    source_path: String,
    origin: String,
    project: String,
    kind: String,
    title: Option<String>,
    tags: Vec<String>,
    sha: String,
    extracted_sha: String,
    updated_us: i64,
    author: String,
    via: Option<String>,
    ingested_us: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Node {
    cid: String,
    kind: String,
    label: String,
    outcome: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Edge {
    cid: String,
    src: String,
    dst: String,
    kind: String,
    judge: Option<String>,
    first_seen_us: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ClaimRow {
    cid: String,
    subject: String,
    predicate: String,
    value: String,
    source_path: String,
    valid_from_us: i64,
    superseded_us: Option<i64>,
    kind: String,
    confidence: String,
    anchor: Option<String>,
    stale_us: Option<i64>,
    stale_reason: Option<String>,
    era: String,
    anchor_hash: Option<String>,
    anchor_symbol: Option<String>,
    said_by: Option<String>,
    origin: Option<String>,
    project: Option<String>,
    via: Option<String>,
    embedding: Option<Vec<f32>>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Gone {
    cid: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct Alias {
    group_key: String,
    representative: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Chunk {
    cid: String,
    source_path: String,
    project: String,
    #[serde(rename = "doc_updated_us")]
    _doc_updated_us: i64,
    content: String,
    origin: String,
    embedding: Vec<f32>,
}

struct SurrealSide {
    documents: Vec<Document>,
    chunk_ids: Vec<String>,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    claims: Vec<ClaimRow>,
    gone: Vec<Gone>,
    aliases: Vec<Alias>,
}

impl SurrealSide {
    fn latest_write_us(&self) -> i64 {
        let documents = self.documents.iter().filter_map(|d| d.ingested_us);
        let edges = self.edges.iter().filter_map(|e| e.first_seen_us);
        documents.chain(edges).max().unwrap_or(0)
    }

    fn fingerprint(&self) -> Result<String> {
        fn lines<T: Serialize>(rows: &[T]) -> Result<Vec<String>> {
            let mut out = rows
                .iter()
                .map(serde_json::to_string)
                .collect::<Result<Vec<_>, _>>()?;
            out.sort_unstable();
            Ok(out)
        }
        let mut hash = Sha256::new();
        let mut chunk_ids = self.chunk_ids.clone();
        chunk_ids.sort_unstable();
        for table in [
            lines(&self.documents)?,
            chunk_ids,
            lines(&self.nodes)?,
            lines(&self.edges)?,
            lines(&self.claims)?,
            lines(&self.gone)?,
            lines(&self.aliases)?,
        ] {
            for line in table {
                hash.update(line.as_bytes());
                hash.update(b"\n");
            }
            hash.update(b"\x1e");
        }
        Ok(hex::encode(hash.finalize()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClaimState {
    value: String,
    source_path: String,
    superseded_us: Option<i64>,
    kind: String,
    confidence: String,
    anchor: Option<String>,
    stale_us: Option<i64>,
    stale_reason: Option<String>,
    era: String,
    anchor_hash: Option<String>,
    anchor_symbol: Option<String>,
    said_by: Option<String>,
}

impl ClaimState {
    fn of(row: &ClaimRow) -> Self {
        Self {
            value: row.value.clone(),
            source_path: row.source_path.clone(),
            superseded_us: row.superseded_us,
            kind: row.kind.clone(),
            confidence: row.confidence.clone(),
            anchor: row.anchor.clone(),
            stale_us: row.stale_us,
            stale_reason: row.stale_reason.clone(),
            era: row.era.clone(),
            anchor_hash: row.anchor_hash.clone(),
            anchor_symbol: row.anchor_symbol.clone(),
            said_by: row.said_by.clone(),
        }
    }
}

#[derive(Debug)]
struct PgClaim {
    subject: String,
    predicate: String,
    valid_from_us: i64,
    state: ClaimState,
}

struct PgDocument {
    sha: String,
    ingested_us: i64,
    updated_us: i64,
}

#[derive(Default)]
struct PgSide {
    documents: HashMap<String, PgDocument>,
    chunks: HashSet<String>,
    nodes: HashMap<String, (String, Option<String>)>,
    edges: HashMap<String, (Option<String>, Option<i64>)>,
    rebuilt: HashMap<String, i64>,
    claims: HashMap<String, PgClaim>,
    aliases: HashMap<String, String>,
    marker: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tally {
    pub carry: usize,
    pub update: usize,
    pub delete: usize,
    pub already: usize,
    pub kept: BTreeMap<&'static str, usize>,
}

impl Tally {
    fn keep(&mut self, why: &'static str) {
        *self.kept.entry(why).or_default() += 1;
    }
}

#[derive(Default)]
struct Plan {
    tally: BTreeMap<String, Tally>,
    documents: Vec<Document>,
    blank_sha: Vec<String>,
    chunks: Vec<String>,
    new_nodes: Vec<Node>,
    changed_nodes: Vec<Node>,
    new_edges: Vec<Edge>,
    changed_edges: Vec<Edge>,
    new_claims: Vec<ClaimRow>,
    changed_claims: Vec<ClaimRow>,
    gone_claims: Vec<(String, String, i64)>,
    new_aliases: Vec<Alias>,
    changed_aliases: Vec<Alias>,
    notes: Vec<String>,
}

const NOT_ENGINE_WRITTEN: &str = "엔진이 쓰지 않은 행이 pg 와 다름: pg 것을 둠";
const PG_WROTE: &str = "pg 가 되돌린 뒤 다시 씀";
const PG_DROPPED: &str = "pg 가 되돌린 뒤 다시 읽었거나 없앤 문서에서 나온 것";
const SAME_OPEN: &str = "pg 에 같은 노트·주제·술어·값의 열린 행이 있음";
const PG_REMOVED: &str = "엔진이 쓰지 않은 행이 pg 에 없음: pg 가 없앤 것";
const UPDATED_AT_ONLY: &str = "내용은 같고 updated_at 만 다름: pg 것을 둠";
const SEEN_ONLY_THERE: &str = "처음 본 시각이 Surreal 에만 있음: 옮기지 않음";
const STOP_ENGINE: &str = "엔진(boring-drudge)을 끝날 때까지 멈춰야 함: 쓰기 직전에 다시 읽지만 그 읽기가 지나간 자리에 쓴 것은 안 가져옴";
const NO_END: &str = "한쪽 끝 노드·문서가 없음";
const SYNC_REREADS: &str = "pg 에 있는 문서의 내용이 다름: 볼트 sync 가 파일에서 다시 읽음";
const CARRIED_BEFORE: &str = "이미 한 번 가져온 상태: 남은 차이는 pg 가 그 뒤 바꾼 것";

const REBUILT_KINDS: [&str; 3] = ["about", "tagged", "uses"];
const RECORD_KINDS: [&str; 6] = [
    "used",
    "contested",
    "handed",
    "gap",
    "gap_handed",
    "supersedes",
];
const DERIVED_KINDS: [&str; 10] = [
    "about",
    "claim_of_project",
    "claims",
    "in_project",
    "is_a",
    "mentions",
    "said",
    "similar",
    "tagged",
    "uses",
];

struct Lineage<'a> {
    settled: HashSet<&'a str>,
    claimers: HashMap<String, Vec<&'a str>>,
    touched: usize,
    unsure: Vec<&'a str>,
}

impl<'a> Lineage<'a> {
    fn of(surreal: &'a SurrealSide, pg: &'a PgSide, since: i64) -> Self {
        let theirs: HashMap<&str, &Document> = surreal
            .documents
            .iter()
            .map(|d| (d.source_path.as_str(), d))
            .collect();
        let (mut reread, mut unsure, mut touched) = (Vec::new(), Vec::new(), 0);
        for (path, held) in pg.documents.iter().filter(|(_, h)| h.ingested_us > since) {
            let path = path.as_str();
            let Some(doc) = theirs.get(path) else {
                reread.push(path);
                continue;
            };
            let read_again = match pg.rebuilt.get(path) {
                Some(newest) => *newest > since,
                None => {
                    held.updated_us > doc.updated_us || (!doc.sha.is_empty() && doc.sha != held.sha)
                }
            };
            if read_again {
                reread.push(path);
            } else if !pg.rebuilt.contains_key(path)
                && doc.sha.is_empty()
                && held.updated_us < doc.updated_us
            {
                unsure.push(path);
            } else {
                touched += 1;
            }
        }
        unsure.sort_unstable();
        let gone = surreal
            .documents
            .iter()
            .filter(|d| d.via.is_none() && !pg.documents.contains_key(&d.source_path))
            .map(|d| d.source_path.as_str());
        let mut claimers: HashMap<String, Vec<&str>> = HashMap::new();
        for edge in surreal.edges.iter().filter(|e| e.kind == "claims") {
            if let Some(path) = edge.src.strip_prefix("doc:") {
                claimers.entry(edge.dst.clone()).or_default().push(path);
            }
        }
        for row in &surreal.claims {
            claimers
                .entry(format!("claim:{}:{}", row.subject, row.predicate))
                .or_default()
                .push(&row.source_path);
        }
        Self {
            settled: reread
                .into_iter()
                .chain(unsure.iter().copied())
                .chain(gone)
                .collect(),
            claimers,
            touched,
            unsure,
        }
    }

    fn claim_is_settled(&self, id: &str) -> bool {
        self.claimers
            .get(id)
            .is_some_and(|of| of.iter().all(|path| self.settled.contains(path)))
    }

    fn drops(&self, edge: &Edge) -> bool {
        if !DERIVED_KINDS.contains(&edge.kind.as_str()) {
            return false;
        }
        if edge.kind == "similar" {
            return !self.settled.is_empty();
        }
        let ends = [edge.src.as_str(), edge.dst.as_str()];
        match ends.iter().find_map(|id| id.strip_prefix("doc:")) {
            Some(path) => self.settled.contains(path),
            None => ends.iter().any(|id| self.claim_is_settled(id)),
        }
    }
}

impl Plan {
    fn at(&mut self, kind: &str) -> &mut Tally {
        self.tally.entry(kind.to_owned()).or_default()
    }

    fn writes(&self) -> usize {
        self.tally
            .values()
            .map(|t| t.carry + t.update + t.delete)
            .sum()
    }

    fn carried_before(self) -> Self {
        let tally = self
            .tally
            .into_iter()
            .map(|(kind, mut t)| {
                let dropped = t.carry + t.update + t.delete;
                if dropped > 0 {
                    *t.kept.entry(CARRIED_BEFORE).or_default() += dropped;
                }
                (
                    kind,
                    Tally {
                        carry: 0,
                        update: 0,
                        delete: 0,
                        ..t
                    },
                )
            })
            .collect();
        Self {
            tally,
            ..Self::default()
        }
    }

    fn documents_of(&mut self, surreal: &SurrealSide, pg: &PgSide, lineage: &Lineage<'_>) {
        for doc in &surreal.documents {
            match pg.documents.get(&doc.source_path) {
                None if doc.via.is_none() => self.at("document").keep(PG_REMOVED),
                None => {
                    self.at("document").carry += 1;
                    self.documents.push(doc.clone());
                }
                Some(held) if held.sha == doc.sha && held.updated_us == doc.updated_us => {
                    self.at("document").already += 1;
                }
                Some(held) if held.sha == doc.sha => self.at("document").keep(UPDATED_AT_ONLY),
                Some(_)
                    if doc.sha.is_empty()
                        && (!lineage.settled.contains(doc.source_path.as_str())
                            || lineage.unsure.contains(&doc.source_path.as_str())) =>
                {
                    self.at("document").update += 1;
                    self.blank_sha.push(doc.source_path.clone());
                }
                Some(_) if doc.sha.is_empty() => self.at("document").keep(PG_WROTE),
                Some(_) => self.at("document").keep(SYNC_REREADS),
            }
        }
        let carried: HashSet<&str> = self
            .documents
            .iter()
            .map(|d| d.source_path.as_str())
            .collect();
        let mut chunks = Vec::new();
        let mut tally = Tally::default();
        for id in &surreal.chunk_ids {
            let of = id.rsplit_once('#').map_or(id.as_str(), |(path, _)| path);
            if pg.chunks.contains(id) {
                tally.already += 1;
            } else if carried.contains(of) {
                tally.carry += 1;
                chunks.push(id.clone());
            } else if pg.documents.contains_key(of) {
                tally.keep(SYNC_REREADS);
            } else {
                tally.keep(NO_END);
            }
        }
        self.chunks = chunks;
        *self.at("chunk") = tally;
    }

    fn graph_of(
        &mut self,
        surreal: &SurrealSide,
        pg: &PgSide,
        lineage: &Lineage<'_>,
        pg_wrote: bool,
    ) {
        let mut only_dropped: HashMap<&str, bool> = HashMap::new();
        for edge in &surreal.edges {
            let dropped = !pg.edges.contains_key(&edge.cid) && lineage.drops(edge);
            for end in [&edge.src, &edge.dst] {
                *only_dropped.entry(end).or_insert(true) &= dropped;
            }
        }
        for node in &surreal.nodes {
            let kind = format!("node {}", node.kind);
            let dropped = only_dropped
                .get(node.cid.as_str())
                .copied()
                .unwrap_or_else(|| lineage.claim_is_settled(&node.cid));
            match pg.nodes.get(&node.cid) {
                None if dropped => self.at(&kind).keep(PG_DROPPED),
                None => {
                    self.at(&kind).carry += 1;
                    self.new_nodes.push(node.clone());
                }
                Some((label, outcome)) if *label == node.label && *outcome == node.outcome => {
                    self.at(&kind).already += 1;
                }
                Some(_) if pg_wrote => self.at(&kind).keep(PG_WROTE),
                Some(_) => {
                    self.at(&kind).update += 1;
                    self.changed_nodes.push(node.clone());
                }
            }
        }
        let nodes: HashSet<&str> = surreal.nodes.iter().map(|n| n.cid.as_str()).collect();
        let documents: HashSet<&str> = surreal
            .documents
            .iter()
            .map(|d| d.source_path.as_str())
            .collect();
        let there = |id: &str| match id.strip_prefix("doc:") {
            Some(path) => pg.documents.contains_key(path) || documents.contains(path),
            None => pg.nodes.contains_key(id) || nodes.contains(id),
        };
        let mut unknown: BTreeMap<&str, usize> = BTreeMap::new();
        for edge in &surreal.edges {
            let kind = format!("edge {}", edge.kind);
            match pg.edges.get(&edge.cid) {
                None if lineage.drops(edge) => self.at(&kind).keep(PG_DROPPED),
                None if there(&edge.src) && there(&edge.dst) => {
                    let name = edge.kind.as_str();
                    if !RECORD_KINDS.contains(&name) && !DERIVED_KINDS.contains(&name) {
                        *unknown.entry(name).or_default() += 1;
                    }
                    self.at(&kind).carry += 1;
                    self.new_edges.push(edge.clone());
                }
                None => self.at(&kind).keep(NO_END),
                Some((judge, first_seen)) => {
                    let raised = judge_rank(edge.judge.as_deref()) > judge_rank(judge.as_deref());
                    let earlier = matches!(
                        (edge.first_seen_us, *first_seen),
                        (Some(ours), Some(theirs)) if ours < theirs
                    );
                    if raised || earlier {
                        self.at(&kind).update += 1;
                        self.changed_edges.push(edge.clone());
                    } else if first_seen.is_none() && edge.first_seen_us.is_some() {
                        self.at(&kind).keep(SEEN_ONLY_THERE);
                    } else {
                        self.at(&kind).already += 1;
                    }
                }
            }
        }
        for (name, n) in unknown {
            self.notes.push(format!(
                "모르는 간선 종류 {name} {n}건은 기록으로 보고 가져옴: 빼면 다시 만들 곳이 있는지 모름"
            ));
        }
    }

    fn claims_of(&mut self, surreal: &SurrealSide, pg: &PgSide, lineage: &Lineage<'_>, since: i64) {
        let rewritten = |c: &PgClaim| {
            lineage.settled.contains(c.state.source_path.as_str())
                || [
                    Some(c.valid_from_us),
                    c.state.superseded_us,
                    c.state.stale_us,
                ]
                .into_iter()
                .flatten()
                .any(|us| us > since)
        };
        let slots: HashSet<(&str, &str)> = pg
            .claims
            .values()
            .filter(|c| rewritten(c))
            .map(|c| (c.subject.as_str(), c.predicate.as_str()))
            .collect();
        let back: HashSet<&str> = surreal.claims.iter().map(|c| c.cid.as_str()).collect();
        let sealed = surreal
            .claims
            .iter()
            .filter(|row| row.via.is_some() && row.superseded_us.is_some())
            .map(|row| row.cid.as_str());
        let deleted = surreal
            .gone
            .iter()
            .map(|gone| gone.cid.as_str())
            .filter(|cid| !back.contains(cid));
        let closing: HashSet<&str> = sealed
            .chain(deleted)
            .filter(|cid| pg.claims.get(*cid).is_some_and(|held| !rewritten(held)))
            .collect();
        let open: HashSet<(&str, &str, &str, &str)> = pg
            .claims
            .iter()
            .filter(|(cid, c)| c.state.superseded_us.is_none() && !closing.contains(cid.as_str()))
            .map(|(_, c)| {
                (
                    c.state.source_path.as_str(),
                    c.subject.as_str(),
                    c.predicate.as_str(),
                    c.state.value.as_str(),
                )
            })
            .collect();
        for row in &surreal.claims {
            match pg.claims.get(&row.cid) {
                None if lineage.settled.contains(row.source_path.as_str()) => {
                    self.at("claim_row").keep(PG_DROPPED);
                }
                None if row.superseded_us.is_none()
                    && open.contains(&(
                        row.source_path.as_str(),
                        row.subject.as_str(),
                        row.predicate.as_str(),
                        row.value.as_str(),
                    )) =>
                {
                    self.at("claim_row").keep(SAME_OPEN);
                }
                None if row.via.is_none() => self.at("claim_row").keep(PG_REMOVED),
                None if slots.contains(&(row.subject.as_str(), row.predicate.as_str())) => {
                    self.at("claim_row").keep(PG_WROTE);
                }
                None => {
                    self.at("claim_row").carry += 1;
                    self.new_claims.push(row.clone());
                }
                Some(held) if held.state == ClaimState::of(row) => {
                    self.at("claim_row").already += 1;
                }
                Some(_) if row.via.is_none() => self.at("claim_row").keep(NOT_ENGINE_WRITTEN),
                Some(held) if rewritten(held) => self.at("claim_row").keep(PG_WROTE),
                Some(_) => {
                    self.at("claim_row").update += 1;
                    self.changed_claims.push(row.clone());
                }
            }
        }
        for gone in &surreal.gone {
            match pg.claims.get(&gone.cid) {
                _ if back.contains(gone.cid.as_str()) => {
                    self.at("claim_gone")
                        .keep("지운 뒤 Surreal 에 다시 생김: claim_row 로 셈");
                }
                None => self.at("claim_gone").already += 1,
                Some(held) if rewritten(held) => self.at("claim_gone").keep(PG_WROTE),
                Some(held) => {
                    self.at("claim_gone").delete += 1;
                    self.gone_claims.push((
                        held.subject.clone(),
                        held.predicate.clone(),
                        held.valid_from_us,
                    ));
                }
            }
        }
    }

    fn aliases_of(&mut self, surreal: &SurrealSide, pg: &PgSide, pg_wrote: bool) {
        for alias in &surreal.aliases {
            let copy = || Alias {
                group_key: alias.group_key.clone(),
                representative: alias.representative.clone(),
            };
            match pg.aliases.get(&alias.group_key) {
                None => {
                    self.at("subject_alias").carry += 1;
                    self.new_aliases.push(copy());
                }
                Some(held) if *held == alias.representative => {
                    self.at("subject_alias").already += 1;
                }
                Some(_) if pg_wrote => self.at("subject_alias").keep(PG_WROTE),
                Some(_) => {
                    self.at("subject_alias").update += 1;
                    self.changed_aliases.push(copy());
                }
            }
        }
    }

    fn of(surreal: &SurrealSide, pg: &PgSide, since: i64, pg_wrote: bool) -> Self {
        let mut plan = Self::default();
        let lineage = Lineage::of(surreal, pg, since);
        plan.documents_of(surreal, pg, &lineage);
        if lineage.touched > 0 {
            plan.notes.push(format!(
                "pg 가 다시 읽지 않고 손본 노트 {}건(가를 수 없는 것 포함): 그 노트의 claim·파생 간선은 가져옴",
                lineage.touched
            ));
        }
        if !lineage.unsure.is_empty() {
            let named: Vec<&str> = lineage.unsure.iter().take(UNSURE_NAMED).copied().collect();
            plan.notes.push(format!(
                "pg 가 다시 읽었는지 가를 수 없는 노트 {}건: 그 노트의 claim·파생 간선은 가져오지 않고 pg 것을 둠. pg 의 sha 를 비우므로 다음 sync 가 파일에서 다시 읽음. 그 뒤 claim 을 확인할 것: {}",
                lineage.unsure.len(),
                named.join(", ")
            ));
        }
        plan.graph_of(surreal, pg, &lineage, pg_wrote);
        plan.claims_of(surreal, pg, &lineage, since);
        plan.aliases_of(surreal, pg, pg_wrote);
        plan
    }
}

#[derive(Debug, Clone, Default)]
pub struct CarryBack {
    pub tally: BTreeMap<String, Tally>,
    pub notes: Vec<String>,
    pub refused: Option<String>,
    pub applied: bool,
}

impl CarryBack {
    #[must_use]
    pub fn writes(&self) -> usize {
        self.tally
            .values()
            .map(|t| t.carry + t.update + t.delete)
            .sum()
    }

    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut out = self.notes.clone();
        for (kind, t) in &self.tally {
            let kept = if t.kept.is_empty() {
                "0".to_owned()
            } else {
                let whys: Vec<String> = t
                    .kept
                    .iter()
                    .map(|(why, n)| format!("{n} ({why})"))
                    .collect();
                whys.join(", ")
            };
            out.push(format!(
                "{kind}: 가져옴 {} · 고침 {} · 지움 {} · 이미 같음 {} · 안 가져옴 {kept}",
                t.carry, t.update, t.delete, t.already
            ));
        }
        let done = if self.applied {
            "썼음"
        } else if self.refused.is_some() {
            "아무것도 안 씀"
        } else {
            "미리 보기: 아무것도 안 씀 (--apply 로 씀)"
        };
        out.push(format!("carry-back: 쓸 것 {} — {done}", self.writes()));
        out
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CarryAsk {
    pub apply: bool,
    pub over_pg_writes: bool,
}

impl SurrealClient {
    async fn read_table<T: DeserializeOwned>(
        &self,
        have: &[String],
        table: &str,
        select: &str,
    ) -> Result<Vec<T>> {
        if !have.iter().any(|t| t == table) {
            return Ok(Vec::new());
        }
        self.paged(select)
            .await
            .with_context(|| format!("carry-back: Surreal {table} 을 못 읽음"))
    }

    async fn carry_side(&self, have: &[String]) -> Result<SurrealSide> {
        for needed in ["document", "chunk", "node", "edge", "claim_row"] {
            if !have.iter().any(|t| t == needed) {
                bail!("carry-back: Surreal 에 {needed} 표가 없음 — 못 읽은 것이라 0건으로 안 봄");
            }
        }
        Ok(SurrealSide {
            documents: self
                .read_table(have, "document", "SELECT * OMIT id FROM document")
                .await?,
            chunk_ids: self.table_keys("chunk").await?,
            claims: self
                .read_table(
                    have,
                    "claim_row",
                    "SELECT * OMIT id, embedding FROM claim_row",
                )
                .await?,
            gone: self
                .read_table(have, "claim_gone", "SELECT cid FROM claim_gone")
                .await?,
            aliases: self
                .read_table(
                    have,
                    "subject_alias",
                    "SELECT group_key, representative FROM subject_alias",
                )
                .await?,
            nodes: self
                .read_table(have, "node", "SELECT * OMIT id FROM node")
                .await?,
            edges: self
                .read_table(have, "edge", "SELECT * OMIT id FROM edge")
                .await?,
        })
    }

    async fn by_keys<T: DeserializeOwned>(&self, table: &str, keys: &[String]) -> Result<Vec<T>> {
        let records: Vec<String> = keys
            .iter()
            .map(|k| format!("type::record('{table}', {})", text(k)))
            .collect();
        let query = format!("SELECT * OMIT id FROM [{}];", records.join(","));
        let rows = super::first_statement(&query, self.rows::<T>(&query).await?)?;
        if rows.len() != keys.len() {
            bail!(
                "carry-back: Surreal {table} {} 행 중 {} 만 읽힘",
                keys.len(),
                rows.len()
            );
        }
        Ok(rows)
    }

    pub async fn carry_back(&self, store: &Store, ask: CarryAsk) -> Result<CarryBack> {
        let have = self.table_names().await?;
        let unknown: Vec<&String> = have.iter().filter(|t| !known_table(t)).collect();
        if !unknown.is_empty() {
            bail!(
                "carry-back 거절: 이 명령이 모르는 Surreal 표 {} — 옮길지 정하기 전에는 아무것도 안 씀",
                texts(&unknown.into_iter().cloned().collect::<Vec<_>>())
            );
        }
        let marks = self.engine_marks().await?;
        let mut done = CarryBack {
            notes: vec![marks.line(), STOP_ENGINE.to_owned()],
            ..CarryBack::default()
        };
        if !marks.any() {
            done.notes
                .push("엔진이 Surreal 에 쓴 적이 없음 — 가져올 것 없음".to_owned());
            done.applied = ask.apply;
            return Ok(done);
        }
        let surreal = self.carry_side(&have).await?;
        let fingerprint = surreal.fingerprint()?;
        let since = surreal.latest_write_us();

        let mut conn = store.db().await?;
        let tx = conn
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
            .start()
            .await
            .context("carry-back: pg 트랜잭션을 못 엶")?;
        if ask.apply {
            tx.batch_execute(
                "SET LOCAL lock_timeout = '10s';
                 LOCK TABLE document, chunk, node, edge, claim, claim_subject_alias, sync_state
                   IN EXCLUSIVE MODE;",
            )
            .await
            .context(
                "carry-back: pg 표를 못 잠금 — 엔진이나 sync 가 쓰는 중. 멈추고 다시 돌릴 것",
            )?;
        }
        let pg = pg_side(&tx).await?;
        let pg_wrote = pg.documents.values().any(|d| d.ingested_us > since)
            || pg
                .edges
                .values()
                .any(|(_, us)| us.is_some_and(|us| us > since));
        let mut plan = Plan::of(&surreal, &pg, since, pg_wrote);
        if pg.marker.as_deref() == Some(fingerprint.as_str()) {
            plan = plan.carried_before();
            done.notes.push(CARRIED_BEFORE.to_owned());
        }
        done.notes.append(&mut plan.notes);
        if pg_wrote {
            done.notes.push(
                "pg 가 Surreal 의 마지막 쓰기보다 뒤에 쓰였음 (되돌린 뒤 sync 나 엔진이 돈 것)"
                    .to_owned(),
            );
            if plan.writes() > 0 && !ask.over_pg_writes {
                done.refused = Some(
                    "순서는 carry-back 이 먼저, 엔진·sync 가 나중. 뒤에 돌리면 sync 가 새 시각으로 다시 쓴 claim 을 \
                     Surreal 의 것으로 되돌릴 수 없어 결과가 달라짐. 되돌리기 전의 pg 백업이 있으면 그 위에서 돌리고, \
                     없으면 --over-pg-writes: pg 가 다시 쓴 행과, pg 가 다시 읽었거나 없앤 문서에서 나온 claim·파생 간선은 \
                     빼고 가져옴. 판정·넘김·gap·supersedes 기록은 가져옴"
                        .to_owned(),
                );
            }
        }
        done.tally.clone_from(&plan.tally);
        if !ask.apply || done.refused.is_some() {
            return Ok(done);
        }
        if pg.marker.as_deref() != Some(fingerprint.as_str()) {
            self.write_plan(&tx, &plan, since).await?;
            tx.execute(
                "INSERT INTO sync_state (key, value, value_subject) VALUES ($1, now(), $2)
                 ON CONFLICT (key) DO UPDATE SET value = now(), value_subject = EXCLUDED.value_subject;",
                &[&MARKER, &fingerprint],
            )
            .await
            .context("carry-back: 가져온 표시를 못 씀")?;
        }
        if self.carry_side(&have).await?.fingerprint()? != fingerprint {
            bail!(
                "carry-back 거절: 읽은 뒤 Surreal 이 바뀜 — 엔진을 멈추고 다시 돌릴 것. 아무것도 안 씀"
            );
        }
        tx.commit().await.context("carry-back: pg commit")?;
        done.applied = true;
        Ok(done)
    }

    async fn write_plan(&self, tx: &Transaction<'_>, plan: &Plan, since: i64) -> Result<()> {
        write_documents(tx, plan, since).await?;
        self.write_chunks(tx, plan).await?;
        write_graph(tx, plan).await?;
        self.write_claims(tx, plan).await?;
        write_aliases(tx, plan).await
    }

    async fn write_chunks(&self, tx: &Transaction<'_>, plan: &Plan) -> Result<()> {
        let kinds: HashMap<&str, &str> = plan
            .documents
            .iter()
            .map(|d| (d.source_path.as_str(), d.kind.as_str()))
            .collect();
        for keys in plan.chunks.chunks(BATCH) {
            for c in self.by_keys::<Chunk>("chunk", keys).await? {
                let index: i32 = c
                    .cid
                    .rsplit_once('#')
                    .and_then(|(_, i)| i.parse().ok())
                    .with_context(|| format!("carry-back: chunk id 에 순번이 없음: {}", c.cid))?;
                let kind = kinds.get(c.source_path.as_str()).copied().unwrap_or("");
                tx.execute(
                    "INSERT INTO chunk (id, source_path, content, embedding, origin, project, kind, chunk_idx)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (id) DO NOTHING;",
                    &[
                        &c.cid,
                        &c.source_path,
                        &c.content,
                        &Vector::from(c.embedding),
                        &c.origin,
                        &c.project,
                        &kind,
                        &index,
                    ],
                )
                .await
                .context("carry-back: chunk")?;
            }
        }
        Ok(())
    }

    async fn write_claims(&self, tx: &Transaction<'_>, plan: &Plan) -> Result<()> {
        for (subject, predicate, valid_from_us) in &plan.gone_claims {
            tx.execute(
                "DELETE FROM claim WHERE subject = $1 AND predicate = $2 AND valid_from = $3;",
                &[subject, predicate, &at(*valid_from_us)?],
            )
            .await
            .context("carry-back: 지운 claim")?;
        }
        for rows in [&plan.new_claims, &plan.changed_claims] {
            for batch in rows.chunks(BATCH) {
                let keys: Vec<String> = batch.iter().map(|c| c.cid.clone()).collect();
                for row in self.by_keys::<ClaimRow>("claim_row", &keys).await? {
                    upsert_claim(tx, row).await?;
                }
            }
        }
        Ok(())
    }
}

fn at(us: i64) -> Result<SystemTime> {
    micros_to_time(us, "carry-back")
}

fn at_opt(us: Option<i64>) -> Result<Option<SystemTime>> {
    us.map(at).transpose()
}

async fn pg_side(tx: &Transaction<'_>) -> Result<PgSide> {
    let read = async |sql: String| {
        tx.query(&sql, &[])
            .await
            .with_context(|| format!("carry-back: pg 를 못 읽음: {sql}"))
    };
    let mut pg = PgSide::default();
    let ingested = epoch_us("ingested_at");
    let updated = epoch_us("updated_at");
    for r in read(format!(
        "SELECT source_path, sha, {ingested}, {updated} FROM document"
    ))
    .await?
    {
        let held = PgDocument {
            sha: r.get(1),
            ingested_us: r.get(2),
            updated_us: r.get(3),
        };
        pg.documents.insert(r.get(0), held);
    }
    for r in read("SELECT id FROM chunk".to_owned()).await? {
        pg.chunks.insert(r.get(0));
    }
    for r in read("SELECT id, label, outcome FROM node".to_owned()).await? {
        pg.nodes.insert(r.get(0), (r.get(1), r.get(2)));
    }
    let first_seen = epoch_us("first_seen_at");
    for r in read(format!(
        "SELECT src, dst, kind, judge, {first_seen} FROM edge"
    ))
    .await?
    {
        let (src, dst, kind): (&str, &str, &str) = (r.get(0), r.get(1), r.get(2));
        let first_seen: Option<i64> = r.get(4);
        if let Some(path) = src.strip_prefix("doc:")
            && REBUILT_KINDS.contains(&kind)
        {
            let newest = pg.rebuilt.entry(path.to_owned()).or_default();
            *newest = first_seen.unwrap_or(0).max(*newest);
        }
        pg.edges
            .insert(edge_key(src, dst, kind), (r.get(3), first_seen));
    }
    let claims = format!(
        "SELECT subject, predicate, {valid}, value, source_path, {sealed}, kind, confidence, anchor,
                {stale}, stale_reason, era, anchor_hash, anchor_symbol, said_by FROM claim",
        valid = epoch_us("valid_from"),
        sealed = epoch_us("superseded_at"),
        stale = epoch_us("stale_at"),
    );
    for r in read(claims).await? {
        let claim = PgClaim {
            subject: r.get(0),
            predicate: r.get(1),
            valid_from_us: r.get(2),
            state: ClaimState {
                value: r.get(3),
                source_path: r.get(4),
                superseded_us: r.get(5),
                kind: r.get(6),
                confidence: r.get(7),
                anchor: r.get(8),
                stale_us: r.get(9),
                stale_reason: r.get(10),
                era: r.get(11),
                anchor_hash: r.get(12),
                anchor_symbol: r.get(13),
                said_by: r.get(14),
            },
        };
        let key = claim_key(&claim.subject, &claim.predicate, claim.valid_from_us);
        pg.claims.insert(key, claim);
    }
    for r in read("SELECT group_key, representative FROM claim_subject_alias".to_owned()).await? {
        pg.aliases.insert(r.get(0), r.get(1));
    }
    pg.marker = tx
        .query_opt(
            "SELECT value_subject FROM sync_state WHERE key = $1;",
            &[&MARKER],
        )
        .await
        .context("carry-back: pg sync_state 를 못 읽음")?
        .map(|r| r.get(0));
    Ok(pg)
}

async fn write_documents(tx: &Transaction<'_>, plan: &Plan, since: i64) -> Result<()> {
    for d in &plan.documents {
        let ingested = d.ingested_us.unwrap_or_else(|| d.updated_us.min(since));
        tx.execute(
            "INSERT INTO document (source_path, origin, project, kind, title, tags, sha, extracted_sha, updated_at, author, ingested_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) ON CONFLICT (source_path) DO NOTHING;",
            &[
                &d.source_path,
                &d.origin,
                &d.project,
                &d.kind,
                &d.title,
                &d.tags,
                &d.sha,
                &d.extracted_sha,
                &at(d.updated_us)?,
                &d.author,
                &at(ingested)?,
            ],
        )
        .await
        .context("carry-back: document")?;
    }
    for path in &plan.blank_sha {
        tx.execute(
            "UPDATE document SET sha = '' WHERE source_path = $1;",
            &[path],
        )
        .await
        .context("carry-back: document sha")?;
    }
    Ok(())
}

async fn write_graph(tx: &Transaction<'_>, plan: &Plan) -> Result<()> {
    for n in plan.new_nodes.iter().chain(&plan.changed_nodes) {
        tx.execute(
            "INSERT INTO node (id, kind, label, outcome) VALUES ($1, $2, $3, $4)
             ON CONFLICT (id) DO UPDATE SET label = EXCLUDED.label, outcome = EXCLUDED.outcome;",
            &[&n.cid, &n.kind, &n.label, &n.outcome],
        )
        .await
        .context("carry-back: node")?;
    }
    for e in &plan.new_edges {
        tx.execute(
            "INSERT INTO edge (src, dst, kind, judge, first_seen_at) VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (src, dst, kind) DO NOTHING;",
            &[&e.src, &e.dst, &e.kind, &e.judge, &at_opt(e.first_seen_us)?],
        )
        .await
        .context("carry-back: edge")?;
    }
    for e in &plan.changed_edges {
        let rank = i32::from(judge_rank(e.judge.as_deref()));
        tx.execute(
            "UPDATE edge SET
               judge = CASE WHEN $6 > (CASE WHEN judge = 'owner' THEN 3 WHEN judge LIKE 'agent:%' THEN 2
                                            WHEN judge = 'inferred' THEN 1 ELSE 0 END)
                            THEN $4 ELSE judge END,
               first_seen_at = CASE WHEN first_seen_at > $5 THEN $5 ELSE first_seen_at END
             WHERE src = $1 AND dst = $2 AND kind = $3;",
            &[
                &e.src,
                &e.dst,
                &e.kind,
                &e.judge,
                &at_opt(e.first_seen_us)?,
                &rank,
            ],
        )
        .await
        .context("carry-back: edge 판정")?;
    }
    Ok(())
}

async fn upsert_claim(tx: &Transaction<'_>, c: ClaimRow) -> Result<()> {
    let embedding = c.embedding.map(Vector::from);
    tx.execute(
        "INSERT INTO claim (subject, predicate, value, source_path, valid_from, superseded_at, embedding,
             kind, confidence, anchor, stale_at, stale_reason, era, anchor_hash, anchor_symbol, said_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
         ON CONFLICT (subject, predicate, valid_from) DO UPDATE SET
             value = EXCLUDED.value, source_path = EXCLUDED.source_path,
             superseded_at = EXCLUDED.superseded_at,
             embedding = COALESCE(EXCLUDED.embedding, claim.embedding), kind = EXCLUDED.kind,
             confidence = EXCLUDED.confidence, anchor = EXCLUDED.anchor, stale_at = EXCLUDED.stale_at,
             stale_reason = EXCLUDED.stale_reason, era = EXCLUDED.era,
             anchor_hash = EXCLUDED.anchor_hash, anchor_symbol = EXCLUDED.anchor_symbol,
             said_by = EXCLUDED.said_by;",
        &[
            &c.subject,
            &c.predicate,
            &c.value,
            &c.source_path,
            &at(c.valid_from_us)?,
            &at_opt(c.superseded_us)?,
            &embedding,
            &c.kind,
            &c.confidence,
            &c.anchor,
            &at_opt(c.stale_us)?,
            &c.stale_reason,
            &c.era,
            &c.anchor_hash,
            &c.anchor_symbol,
            &c.said_by,
        ],
    )
    .await
    .context("carry-back: claim")?;
    Ok(())
}

async fn write_aliases(tx: &Transaction<'_>, plan: &Plan) -> Result<()> {
    for a in plan.new_aliases.iter().chain(&plan.changed_aliases) {
        tx.execute(
            crate::split_subjects::ALIAS_UPSERT_SQL,
            &[&a.group_key, &a.representative],
        )
        .await
        .context("carry-back: subject alias")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::known_table;

    #[test]
    fn every_surreal_table_of_the_engine_is_classified_for_carry_back() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/store");
        let mut files = vec![dir.clone()];
        let mut names = std::collections::BTreeSet::new();
        while let Some(path) = files.pop() {
            if path.is_dir() {
                files.extend(
                    std::fs::read_dir(&path)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|e| e.path()),
                );
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap_or_default();
            for rest in source.split("DEFINE TABLE ").skip(1) {
                let rest = rest
                    .trim_start_matches("IF NOT EXISTS ")
                    .trim_start_matches("OVERWRITE ");
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_lowercase() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    names.insert(name);
                }
            }
        }
        assert!(names.contains("claim_gone"), "the scan read the sources");
        let unknown: Vec<&String> = names.iter().filter(|n| !known_table(n)).collect();
        assert!(unknown.is_empty(), "carry-back does not know: {unknown:?}");
    }
}
