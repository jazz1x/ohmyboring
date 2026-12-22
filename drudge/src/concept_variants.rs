//! `/repairs/concept-variants` (C-ENTITY3-RS) — concept names that differ only by a trailing
//! English suffix (`handoff` / `handoffs`), offered to the owner as merge candidates through the
//! same repairs lane as `split_subjects`. The claim-subject path folds spellings by
//! `ingest::canon`; concept nodes are `slugify`'d (separators gone), so `canon` never sees this
//! class and is left alone.
//!
//! The rule is literal concatenation: slug `b` is a variant of slug `a` when `b == a + suffix`,
//! the suffix is one of [`SUFFIXES`] and the stem `a` is at least [`MIN_STEM`] characters and is
//! itself a concept. `-ing` and `-ed` join, as the owner listed them:
//!   joins:   test / tests / testing / tested · deploy / deploys / deploying / deployed
//!   joins (false friends, the owner's button decides): build / building · meet / meeting
//!   does not join (no literal stem): handle / handling · plan / planning · run / running
//!   does not join (stem < 4): log / logs / logging · bug / bugs
//! A chain (`tests` → `test` ← `testing`) is one group. The merge itself never happens here: the
//! write rewrites each note's frontmatter `concepts:` and leaves the graph to the next sync.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::ingest::slugify;

pub const SUFFIXES: [&str; 4] = ["ing", "ed", "es", "s"];
/// A stem shorter than this is a different word (`bug` / `bugs` stays out only because of this
/// bound; so do `log` / `logging`, `new` / `news`).
pub const MIN_STEM: usize = 4;
pub const CONCEPT_PREFIX: &str = "concept:";
pub const PROVENANCE_KEY: &str = "concepts_merged";
pub const DEFAULT_LIMIT: usize = 3;
pub const LIMIT_ERROR: &str = "limit must be an integer 1..50";

fn find(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

/// Slugs that share a stem relation, each cluster sorted, clusters sorted. Only clusters of two
/// or more are returned.
pub fn variant_clusters(slugs: &[String]) -> Vec<Vec<String>> {
    let unique: BTreeSet<&str> = slugs.iter().map(String::as_str).collect();
    let order: Vec<&str> = unique.iter().copied().collect();
    let index: HashMap<&str, usize> = order.iter().enumerate().map(|(i, s)| (*s, i)).collect();
    let mut parent: Vec<usize> = (0..order.len()).collect();
    for (i, slug) in order.iter().enumerate() {
        for suffix in SUFFIXES {
            let Some(stem) = slug.strip_suffix(suffix) else {
                continue;
            };
            if stem.chars().count() < MIN_STEM {
                continue;
            }
            if let Some(&j) = index.get(stem) {
                let (a, b) = (find(&mut parent, i), find(&mut parent, j));
                if a != b {
                    parent[a.max(b)] = a.min(b);
                }
            }
        }
    }
    let mut clusters: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for (i, slug) in order.iter().enumerate() {
        let root = find(&mut parent, i);
        clusters.entry(root).or_default().push((*slug).to_owned());
    }
    let mut out: Vec<Vec<String>> = clusters.into_values().filter(|c| c.len() >= 2).collect();
    out.sort();
    out
}

/// Which member of `members` is the singular every other member is a plural of (`-s` / `-es`),
/// or `None` when the group is not plural-only: another suffix (`-ing`, `-ed`) takes part, a
/// member is a [`NOT_PLURAL`](crate::concept_name::NOT_PLURAL) name (`windows` is not several
/// `window`), or no one member is the stem of all the others. C-MERGE-BATCH1: those are the
/// bundles the owner's one batch button approves, with the singular as the surviving name.
fn singular_index(members: &[String]) -> Option<usize> {
    let is_plural_of = |plural: &str, singular: &str| {
        crate::concept_name::PLURAL_SUFFIXES
            .iter()
            .any(|suffix| plural.strip_suffix(suffix) == Some(singular))
    };
    if members
        .iter()
        .any(|m| crate::concept_name::NOT_PLURAL.contains(&m.as_str()))
    {
        return None;
    }
    members.iter().position(|singular| {
        singular.chars().count() >= MIN_STEM
            && members
                .iter()
                .all(|m| m == singular || is_plural_of(m, singular))
    })
}

#[derive(Debug, Serialize, PartialEq, Eq, Clone)]
pub struct Group {
    /// Every other member is a plural of the singular (see [`Group::plural_form`]): the batch
    /// button's bundles. The card lists the groups where this is false one by one.
    pub plural_only: bool,
    /// The canonical's label as the notes wrote it — the card's name for the group.
    pub subject: String,
    /// Every member's label, canonical first, then by slug.
    pub variants: Vec<String>,
    /// Sum of the members' note counts.
    pub rows: usize,
    /// Distinct notes across all members.
    pub notes: usize,
    /// The canonical's slug: the key the merge is asked by.
    pub canonical: String,
    /// Every member's slug, canonical first.
    pub members: Vec<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Groups {
    pub groups: Vec<Group>,
    pub total_groups: usize,
}

/// Groups with a canonical: the member with the most distinct notes (a tie goes to the smaller
/// slug). `notes` maps a slug to the notes that carry it; `labels` a slug to its label.
pub fn build_groups(
    clusters: &[Vec<String>],
    labels: &HashMap<String, String>,
    notes: &HashMap<String, BTreeSet<String>>,
) -> Vec<Group> {
    let count = |slug: &String| notes.get(slug).map_or(0, BTreeSet::len);
    let mut groups: Vec<Group> = clusters
        .iter()
        .map(|cluster| {
            let canonical = cluster
                .iter()
                .max_by(|a, b| count(a).cmp(&count(b)).then_with(|| b.cmp(a)))
                .cloned()
                .unwrap_or_default();
            let mut members = vec![canonical.clone()];
            members.extend(cluster.iter().filter(|s| **s != canonical).cloned());
            let label = |slug: &String| labels.get(slug).cloned().unwrap_or_else(|| slug.clone());
            let distinct: BTreeSet<&String> = members
                .iter()
                .filter_map(|m| notes.get(m))
                .flatten()
                .collect();
            Group {
                plural_only: singular_index(&members).is_some(),
                subject: label(&canonical),
                variants: members.iter().map(label).collect(),
                rows: members.iter().map(count).sum(),
                notes: distinct.len(),
                canonical,
                members,
            }
        })
        .collect();
    groups.sort_by(|a, b| {
        b.notes
            .cmp(&a.notes)
            .then_with(|| a.canonical.cmp(&b.canonical))
    });
    groups
}

/// The groups the owner approves one by one: those the batch button does not take. The card asks
/// for this view (`?plural=exclude`) so its 50-group scan is not spent on the batch's bundles.
#[must_use]
pub fn without_plural_only(groups: Vec<Group>) -> Vec<Group> {
    groups.into_iter().filter(|g| !g.plural_only).collect()
}

impl Group {
    /// This group with its singular as the canonical, for a plural-only group; `None` otherwise.
    /// The per-bundle button keeps the most-used spelling as canonical; only the batch button
    /// (the owner's 12-22 decision) makes the singular the surviving name.
    #[must_use]
    pub fn plural_form(&self) -> Option<Self> {
        let at = singular_index(&self.members)?;
        let order = std::iter::once(at).chain((0..self.members.len()).filter(|i| *i != at));
        let (members, variants): (Vec<String>, Vec<String>) = order
            .filter_map(|i| Some((self.members.get(i)?.clone(), self.variants.get(i)?.clone())))
            .unzip();
        Some(Self {
            plural_only: true,
            subject: variants.first()?.clone(),
            canonical: members.first()?.clone(),
            variants,
            members,
            rows: self.rows,
            notes: self.notes,
        })
    }
}

/// What the batch button would do right now: the plural-only bundles and the distinct notes they
/// would rewrite, with a few examples for the card to show.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct PluralBatch {
    pub bundles: usize,
    pub notes: usize,
    pub examples: Vec<Example>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Example {
    pub to: String,
    pub from: Vec<String>,
}

const EXAMPLES: usize = 3;

/// The plural-only bundles of `groups`, each as the batch would merge it (singular first).
#[must_use]
pub fn plural_bundles(groups: &[Group]) -> Vec<Group> {
    groups.iter().filter_map(Group::plural_form).collect()
}

/// The batch's size on the store as it is now.
pub async fn plural_batch(store: &crate::store::Store, groups: &[Group]) -> Result<PluralBatch> {
    let bundles = plural_bundles(groups);
    let changing: Vec<String> = bundles
        .iter()
        .flat_map(|g| g.members.iter().skip(1).cloned())
        .collect();
    let notes: BTreeSet<String> = store
        .concept_variant_about(&changing)
        .await?
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    let examples = bundles
        .iter()
        .take(EXAMPLES)
        .map(|g| Example {
            to: g.subject.clone(),
            from: g.variants.iter().skip(1).cloned().collect(),
        })
        .collect();
    Ok(PluralBatch {
        bundles: bundles.len(),
        notes: notes.len(),
        examples,
    })
}

pub fn page(groups: Vec<Group>, limit: usize) -> Groups {
    let total_groups = groups.len();
    Groups {
        groups: groups.into_iter().take(limit).collect(),
        total_groups,
    }
}

/// The group whose canonical is `subject`'s slug (the label and the slug name the same group).
pub fn find_group<'a>(groups: &'a [Group], subject: &str) -> Option<&'a Group> {
    let slug = slugify(subject);
    groups.iter().find(|g| g.canonical == slug)
}

/// The slug of a `concept:<slug>` node id.
pub fn slug_of(node_id: &str) -> Option<&str> {
    node_id.strip_prefix(CONCEPT_PREFIX)
}

// ---------------------------------------------------------------------------------------------
// Note rewriting: text in, text out, so a round trip can be compared byte for byte.
// ---------------------------------------------------------------------------------------------

/// Why a note was left as it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Skipped {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoteFault {
    /// The note's `concepts:` or provenance is written in a shape this rewrite does not touch.
    Unsupported(String),
    /// An earlier merge's provenance is still on the note: revert it first.
    AlreadyMerged,
}

impl std::fmt::Display for NoteFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(why) => write!(f, "unsupported: {why}"),
            Self::AlreadyMerged => write!(f, "already carries {PROVENANCE_KEY}: revert it first"),
        }
    }
}

/// One rewritten entry, as it is written under `concepts_merged:`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Merged {
    pub from: String,
    pub to: String,
    /// Index of the entry in the note's original `concepts:` list.
    pub at: usize,
    /// The canonical was already in the list, so the entry was removed, not replaced.
    #[serde(default)]
    pub dropped: bool,
}

#[derive(Deserialize)]
struct ProvenanceBlock {
    concepts_merged: Vec<Merged>,
}

struct Split<'a> {
    /// `---\n` + yaml lines, each line keeping its newline.
    lines: Vec<&'a str>,
    /// Everything from the closing `---\n` on.
    tail: &'a str,
}

fn split_note(text: &str) -> Result<Split<'_>, NoteFault> {
    let unsupported = |why: &str| NoteFault::Unsupported(why.to_owned());
    let rest = text
        .strip_prefix("---\n")
        .ok_or_else(|| unsupported("no frontmatter"))?;
    let end = rest
        .find("\n---\n")
        .ok_or_else(|| unsupported("frontmatter is not closed"))?;
    let (yaml, tail) = rest.split_at(end + 1);
    Ok(Split {
        lines: yaml.split_inclusive('\n').collect(),
        tail,
    })
}

fn join_note(lines: &[String], tail: &str) -> String {
    format!("---\n{}{tail}", lines.concat())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Item {
    raw: String,
    value: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Style {
    /// `- x` lines at this indent.
    Block(String),
    /// `concepts: [a, b]` on one line.
    Flow,
}

struct Concepts {
    style: Style,
    /// Line range `start..end` of the key and its items.
    range: (usize, usize),
    items: Vec<Item>,
}

fn unquote(raw: &str) -> Result<String, NoteFault> {
    let unsupported = |why: String| NoteFault::Unsupported(why);
    let raw = raw.trim();
    if let Some(inner) = raw.strip_prefix('"') {
        let inner = inner
            .strip_suffix('"')
            .ok_or_else(|| unsupported(format!("unclosed quote: {raw}")))?;
        if inner.contains('\\') || inner.contains('"') {
            return Err(unsupported(format!("escaped string: {raw}")));
        }
        return Ok(inner.to_owned());
    }
    if let Some(inner) = raw.strip_prefix('\'') {
        let inner = inner
            .strip_suffix('\'')
            .ok_or_else(|| unsupported(format!("unclosed quote: {raw}")))?;
        return Ok(inner.replace("''", "'"));
    }
    let special = raw.starts_with(['|', '>', '&', '*', '!', '[', '{', '#', '%', '@', '`']);
    if raw.is_empty() || special || raw.contains(": ") || raw.contains(" #") || raw.ends_with(':') {
        return Err(unsupported(format!("not a plain scalar: {raw}")));
    }
    Ok(raw.to_owned())
}

fn scalar(value: &str) -> Result<String, NoteFault> {
    if value.contains('\n') {
        return Err(NoteFault::Unsupported("multi-line name".to_owned()));
    }
    serde_yaml::to_string(value)
        .map(|s| s.trim_end().to_owned())
        .map_err(|e| NoteFault::Unsupported(format!("cannot write {value:?}: {e}")))
}

fn is_item_line(line: &str) -> bool {
    let body = line.trim_start_matches(' ');
    body.starts_with("- ") || body.trim_end() == "-"
}

fn find_key(lines: &[&str], key: &str) -> Option<usize> {
    lines.iter().position(|l| {
        l.strip_prefix(key)
            .is_some_and(|rest| rest.starts_with(':'))
    })
}

fn read_concepts(lines: &[&str]) -> Result<Option<Concepts>, NoteFault> {
    let Some(at) = find_key(lines, "concepts") else {
        return Ok(None);
    };
    let after = lines[at]["concepts:".len()..].trim();
    if after.is_empty() {
        let mut end = at + 1;
        let mut items = Vec::new();
        let mut indent: Option<String> = None;
        while end < lines.len() && is_item_line(lines[end]) {
            let line = lines[end].trim_end_matches('\n');
            let this = line.len() - line.trim_start_matches(' ').len();
            let this = line[..this].to_owned();
            if indent.get_or_insert_with(|| this.clone()) != &this {
                return Err(NoteFault::Unsupported("uneven list indent".to_owned()));
            }
            let raw = line.trim_start_matches(' ')[1..].trim().to_owned();
            items.push(Item {
                value: unquote(&raw)?,
                raw,
            });
            end += 1;
        }
        return Ok(Some(Concepts {
            style: Style::Block(indent.unwrap_or_default()),
            range: (at, end),
            items,
        }));
    }
    let inner = after
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| NoteFault::Unsupported(format!("concepts: {after}")))?;
    if inner.contains(['"', '\'', '#']) {
        return Err(NoteFault::Unsupported("quoted flow list".to_owned()));
    }
    let items = inner
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| {
            Ok(Item {
                raw: raw.to_owned(),
                value: unquote(raw)?,
            })
        })
        .collect::<Result<Vec<_>, NoteFault>>()?;
    Ok(Some(Concepts {
        style: Style::Flow,
        range: (at, at + 1),
        items,
    }))
}

fn write_concepts(concepts: &Concepts, items: &[Item]) -> Vec<String> {
    match &concepts.style {
        Style::Flow => {
            let raws: Vec<&str> = items.iter().map(|i| i.raw.as_str()).collect();
            vec![format!("concepts: [{}]\n", raws.join(", "))]
        }
        Style::Block(indent) => std::iter::once("concepts:\n".to_owned())
            .chain(items.iter().map(|i| format!("{indent}- {}\n", i.raw)))
            .collect(),
    }
}

fn provenance_lines(indent: &str, entries: &[Merged]) -> Result<Vec<String>, NoteFault> {
    let mut out = vec![format!("{PROVENANCE_KEY}:\n")];
    for e in entries {
        out.push(format!("{indent}- from: {}\n", scalar(&e.from)?));
        out.push(format!("{indent}  to: {}\n", scalar(&e.to)?));
        out.push(format!("{indent}  at: {}\n", e.at));
        if e.dropped {
            out.push(format!("{indent}  dropped: true\n"));
        }
    }
    Ok(out)
}

/// One bundle's part of a rewrite: the slugs that become `canonical_label` (the group's members
/// but its canonical).
pub struct Target {
    pub members: HashSet<String>,
    pub canonical_slug: String,
    pub canonical_label: String,
}

impl Target {
    #[must_use]
    pub fn of(group: &Group, canonical_label: &str) -> Self {
        Self {
            members: group.members.iter().skip(1).cloned().collect(),
            canonical_slug: group.canonical.clone(),
            canonical_label: canonical_label.to_owned(),
        }
    }
}

/// Rewrite the note's `concepts:` so every name whose slug is in `members` becomes
/// `canonical_label` (once; a repeat is dropped) and append `concepts_merged:`. `Ok(None)`: the
/// note names none of the members.
pub fn merge_note(
    text: &str,
    members: &HashSet<String>,
    canonical_slug: &str,
    canonical_label: &str,
) -> Result<Option<String>, NoteFault> {
    let target = Target {
        members: members.clone(),
        canonical_slug: canonical_slug.to_owned(),
        canonical_label: canonical_label.to_owned(),
    };
    merge_note_targets(text, &[target])
}

/// [`merge_note`] for several bundles at once: a note that names members of two bundles is
/// rewritten once, with one `concepts_merged:` block that holds both. (A second rewrite would
/// refuse the note: it already carries provenance.)
pub fn merge_note_targets(text: &str, targets: &[Target]) -> Result<Option<String>, NoteFault> {
    let split = split_note(text)?;
    let Some(concepts) = read_concepts(&split.lines)? else {
        return Ok(None);
    };
    let target_of = |value: &str| {
        let slug = slugify(value);
        targets.iter().find(|t| t.members.contains(&slug))
    };
    if !concepts.items.iter().any(|i| target_of(&i.value).is_some()) {
        return Ok(None);
    }
    if find_key(&split.lines, PROVENANCE_KEY).is_some() {
        return Err(NoteFault::AlreadyMerged);
    }
    let mut placed: HashSet<&str> = targets
        .iter()
        .filter(|t| {
            concepts
                .items
                .iter()
                .any(|i| slugify(&i.value) == t.canonical_slug)
        })
        .map(|t| t.canonical_slug.as_str())
        .collect();
    let mut items = Vec::new();
    let mut entries = Vec::new();
    for (at, item) in concepts.items.iter().enumerate() {
        let Some(target) = target_of(&item.value) else {
            items.push(item.clone());
            continue;
        };
        let already = !placed.insert(target.canonical_slug.as_str());
        entries.push(Merged {
            from: item.value.clone(),
            to: target.canonical_label.clone(),
            at,
            dropped: already,
        });
        if !already {
            items.push(Item {
                raw: scalar(&target.canonical_label)?,
                value: target.canonical_label.clone(),
            });
        }
    }
    let indent = match &concepts.style {
        Style::Block(indent) => indent.clone(),
        Style::Flow => String::new(),
    };
    let mut out: Vec<String> = split.lines[..concepts.range.0]
        .iter()
        .map(|l| (*l).to_owned())
        .collect();
    out.extend(write_concepts(&concepts, &items));
    out.extend(provenance_lines(&indent, &entries)?);
    out.extend(
        split.lines[concepts.range.1..]
            .iter()
            .map(|l| (*l).to_owned()),
    );
    Ok(Some(join_note(&out, split.tail)))
}

/// Undo [`merge_note`]: put every recorded name back at its original place and drop the
/// provenance. `Ok(None)`: the note carries no provenance that names `canonical_slug`.
pub fn revert_note(text: &str, canonical_slug: &str) -> Result<Option<String>, NoteFault> {
    let split = split_note(text)?;
    let Some(key) = find_key(&split.lines, PROVENANCE_KEY) else {
        return Ok(None);
    };
    let mut end = key + 1;
    while end < split.lines.len()
        && (split.lines[end].starts_with(' ') || is_item_line(split.lines[end]))
    {
        end += 1;
    }
    let block: String = split.lines[key..end].concat();
    let parsed: ProvenanceBlock = serde_yaml::from_str(&block)
        .map_err(|e| NoteFault::Unsupported(format!("{PROVENANCE_KEY}: {e}")))?;
    let mut entries = parsed.concepts_merged;
    if !entries.iter().any(|e| slugify(&e.to) == canonical_slug) {
        return Ok(None);
    }
    entries.sort_by_key(|e| e.at);
    let Some(concepts) = read_concepts(&split.lines)? else {
        return Err(NoteFault::Unsupported(
            "provenance without concepts".to_owned(),
        ));
    };
    let mut items = concepts.items.clone();
    for e in &entries {
        let restored = Item {
            raw: scalar(&e.from)?,
            value: e.from.clone(),
        };
        if e.dropped || e.at >= items.len() {
            items.insert(e.at.min(items.len()), restored);
        } else {
            items[e.at] = restored;
        }
    }
    let mut out: Vec<String> = Vec::new();
    for (i, line) in split.lines.iter().enumerate() {
        if i == concepts.range.0 {
            out.extend(write_concepts(&concepts, &items));
        }
        let inside_concepts = (concepts.range.0..concepts.range.1).contains(&i);
        let inside_provenance = (key..end).contains(&i);
        if !inside_concepts && !inside_provenance {
            out.push((*line).to_owned());
        }
    }
    Ok(Some(join_note(&out, split.tail)))
}

/// `author: owner` in the note's frontmatter.
pub fn is_owner_authored(text: &str) -> bool {
    split_note(text).is_ok_and(|s| {
        s.lines
            .iter()
            .any(|l| l.trim_end() == "author: owner" || l.trim_end() == "author: 'owner'")
    })
}

// ---------------------------------------------------------------------------------------------
// The vault: the only place a note is written.
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct FileReport {
    pub rewritten: Vec<String>,
    pub owner_held: Vec<String>,
    pub skipped: Vec<Skipped>,
}

fn inside(vault: &Path, path: &str) -> Result<std::path::PathBuf> {
    let vault = vault.canonicalize().context("vault directory")?;
    let real = Path::new(path)
        .canonicalize()
        .with_context(|| format!("note {path}"))?;
    anyhow::ensure!(real.starts_with(&vault), "outside the vault");
    Ok(real)
}

fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("note file name")?;
    let tmp = path.with_file_name(format!(".{name}.concept-variants.tmp"));
    // O_EXCL: a file or symlink already at the temp path is never followed or overwritten.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .with_context(|| format!("create {} (it must not exist)", tmp.display()))?;
    let written = std::io::Write::write_all(&mut file, text.as_bytes()).context("write note");
    drop(file);
    let done = written.and_then(|()| std::fs::rename(&tmp, path).context("replace note"));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

fn one_note(
    vault: &Path,
    path: &str,
    owner: bool,
    edit: impl Fn(&str) -> Result<Option<String>, NoteFault>,
    report: &mut FileReport,
) {
    let skip = |report: &mut FileReport, reason: String| {
        report.skipped.push(Skipped {
            path: path.to_owned(),
            reason,
        });
    };
    let real = match inside(vault, path) {
        Ok(real) => real,
        Err(e) => return skip(report, format!("{e:#}")),
    };
    let text = match std::fs::read_to_string(&real) {
        Ok(text) => text,
        Err(e) => return skip(report, format!("read: {e}")),
    };
    match edit(&text) {
        Ok(None) => {}
        Err(fault) => skip(report, fault.to_string()),
        Ok(Some(_)) if !owner && is_owner_authored(&text) => {
            report.owner_held.push(path.to_owned());
        }
        Ok(Some(new)) => match write_atomic(&real, &new) {
            Ok(()) => report.rewritten.push(path.to_owned()),
            Err(e) => skip(report, format!("{e:#}")),
        },
    }
}

/// Rewrite the given notes (paths as the store knows them) for one group's merge.
pub fn merge_files(
    vault: &Path,
    paths: &[String],
    group: &Group,
    canonical_label: &str,
    owner: bool,
) -> FileReport {
    let members: HashSet<String> = group.members.iter().skip(1).cloned().collect();
    let mut report = FileReport::default();
    for path in paths {
        one_note(
            vault,
            path,
            owner,
            |text| merge_note(text, &members, &group.canonical, canonical_label),
            &mut report,
        );
    }
    report
}

/// What one batch press did, bundle by bundle.
#[derive(Debug, Default)]
pub struct BatchReport {
    pub files: FileReport,
    /// Each bundle with how many of the rewritten notes carried one of its plurals; the handler
    /// writes one `concept_merged` event for every bundle whose count is above zero.
    pub per_bundle: Vec<(Group, usize)>,
    /// Notes whose sha was blanked, so the next sync reads them again.
    pub reread: u64,
}

/// The batch button: every plural-only bundle of `groups`, singular as the survivor, in one pass
/// over the notes (a note in two bundles is rewritten once). The bundles are worked out from the
/// store here, never taken from the caller, so the press cannot name a bundle of its own.
pub async fn merge_plural_batch(
    store: &crate::store::Store,
    vault: &Path,
    groups: &[Group],
    owner: bool,
) -> Result<BatchReport> {
    let bundles = plural_bundles(groups);
    let changing: Vec<String> = bundles
        .iter()
        .flat_map(|g| g.members.iter().skip(1).cloned())
        .collect();
    let mut carried: HashMap<String, BTreeSet<String>> = HashMap::new();
    for (slug, path) in store.concept_variant_about(&changing).await? {
        carried.entry(path).or_default().insert(slug);
    }
    let paths: Vec<String> = carried
        .keys()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let targets: Vec<Target> = bundles.iter().map(|g| Target::of(g, &g.subject)).collect();
    let mut files = FileReport::default();
    for path in &paths {
        one_note(
            vault,
            path,
            owner,
            |text| merge_note_targets(text, &targets),
            &mut files,
        );
    }
    let rewritten: HashSet<&String> = files.rewritten.iter().collect();
    let per_bundle = bundles
        .into_iter()
        .map(|g| {
            let members: HashSet<&String> = g.members.iter().skip(1).collect();
            let n = carried
                .iter()
                .filter(|(path, slugs)| {
                    rewritten.contains(path) && slugs.iter().any(|s| members.contains(s))
                })
                .count();
            (g, n)
        })
        .collect();
    let reread = store.concept_variant_blank_sha(&files.rewritten).await?;
    Ok(BatchReport {
        files,
        per_bundle,
        reread,
    })
}

/// Every note under `vault` that still carries provenance naming `canonical_slug`, reverted.
pub fn revert_files(vault: &Path, canonical_slug: &str, owner: bool) -> FileReport {
    let mut report = FileReport::default();
    for entry in walkdir::WalkDir::new(vault)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file() && e.path().extension().is_some_and(|x| x == "md"))
    {
        let Some(path) = entry.path().to_str() else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        if !text.contains(PROVENANCE_KEY) {
            continue;
        }
        one_note(
            vault,
            path,
            owner,
            |text| revert_note(text, canonical_slug),
            &mut report,
        );
    }
    report.rewritten.sort();
    report
}

/// Every group in the store, read through whichever route the store is on.
pub async fn read_groups(store: &crate::store::Store) -> Result<Vec<Group>> {
    let labels: HashMap<String, String> =
        store.concept_variant_nodes().await?.into_iter().collect();
    let slugs: Vec<String> = labels.keys().cloned().collect();
    let clusters = variant_clusters(&slugs);
    let flat: Vec<String> = clusters.iter().flatten().cloned().collect();
    let mut notes: HashMap<String, BTreeSet<String>> = HashMap::new();
    for (slug, path) in store.concept_variant_about(&flat).await? {
        notes.entry(slug).or_default().insert(path);
    }
    Ok(build_groups(&clusters, &labels, &notes))
}

/// The notes that carry any non-canonical member of `group`, sorted.
pub async fn notes_to_rewrite(store: &crate::store::Store, group: &Group) -> Result<Vec<String>> {
    let members: Vec<String> = group.members.iter().skip(1).cloned().collect();
    let paths: BTreeSet<String> = store
        .concept_variant_about(&members)
        .await?
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    Ok(paths.into_iter().collect())
}

pub fn parse_limit(raw_query: Option<&str>) -> Result<usize, &'static str> {
    crate::split_subjects::parse_limit(raw_query)
}

/// Name of the event one owner-approved concept merge leaves. doctor's graph quality line
/// (`scripts/lib/graph-onto.sql`) counts it as the numerator of the merge approval rate; the
/// denominator adds the card's `repair_reviewed` drops with `kind=concept`.
pub const MERGED_EVENT: &str = "concept_merged";

/// The `concept_merged` event of a merge the OWNER asked for (`owner` = the owner token was
/// presented, as on the card's 합치기 button). A caller without the token leaves no event, so a
/// script's merge never counts as an approval. A merge that rewrote no note (`rewritten_notes` 0:
/// the group was pressed again before the sync read the first merge back) leaves no event either,
/// or one approval would be counted twice.
#[must_use]
pub fn merged_event(
    owner: bool,
    canonical: &str,
    members: &[String],
    rewritten_notes: usize,
    ts: &str,
) -> Option<serde_json::Value> {
    (owner && rewritten_notes > 0).then(|| {
        serde_json::json!({
            "ts": ts,
            "component": "door",
            "event": MERGED_EVENT,
            "status": "ok",
            "judge": "owner",
            "canonical": canonical,
            "members": members,
            "rewritten_notes": rewritten_notes,
        })
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    fn slugs(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn handoff_and_handoffs_are_one_group() {
        let c = variant_clusters(&slugs(&["handoff", "handoffs", "unrelated"]));
        assert_eq!(c, vec![vec!["handoff", "handoffs"]]);
    }

    #[test]
    fn a_chain_through_the_stem_is_one_group_ing_and_ed_join() {
        let c = variant_clusters(&slugs(&["test", "tests", "testing", "tested", "testimony"]));
        assert_eq!(c, vec![vec!["test", "tested", "testing", "tests"]]);
        let c = variant_clusters(&slugs(&["deploy", "deploying", "deployed"]));
        assert_eq!(c, vec![vec!["deploy", "deployed", "deploying"]]);
    }

    #[test]
    fn es_and_s_both_find_their_stem() {
        let c = variant_clusters(&slugs(&["class", "classes", "handle", "handles"]));
        assert_eq!(c, vec![vec!["class", "classes"], vec!["handle", "handles"]]);
    }

    #[test]
    fn no_literal_stem_no_group() {
        for pair in [
            ["handle", "handling"],
            ["plan", "planning"],
            ["run", "running"],
        ] {
            assert!(variant_clusters(&slugs(&pair)).is_empty(), "{pair:?}");
        }
    }

    #[test]
    fn a_stem_under_four_characters_is_a_different_word() {
        // `log` is 3 chars: out. `logs`/`logging` share no 4+ stem. `bug`, `new` likewise.
        for set in [
            &["log", "logs", "logging"][..],
            &["bug", "bugs"],
            &["new", "news"],
        ] {
            assert!(variant_clusters(&slugs(set)).is_empty(), "{set:?}");
        }
        // exactly four characters is enough
        assert_eq!(
            variant_clusters(&slugs(&["sync", "syncs"])),
            vec![vec!["sync", "syncs"]]
        );
    }

    fn notes(pairs: &[(&str, &[&str])]) -> HashMap<String, BTreeSet<String>> {
        pairs
            .iter()
            .map(|(k, v)| {
                (
                    (*k).to_owned(),
                    v.iter().map(|p| (*p).to_owned()).collect::<BTreeSet<_>>(),
                )
            })
            .collect()
    }

    #[test]
    fn the_member_with_most_notes_is_canonical_and_notes_are_distinct() {
        let clusters = vec![slugs(&["handoff", "handoffs"])];
        let labels: HashMap<String, String> = [
            ("handoff".to_owned(), "Handoff".to_owned()),
            ("handoffs".to_owned(), "handoffs".to_owned()),
        ]
        .into();
        let n = notes(&[("handoff", &["a"]), ("handoffs", &["a", "b", "c"])]);
        let g = build_groups(&clusters, &labels, &n);
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].canonical, "handoffs");
        assert_eq!(g[0].subject, "handoffs");
        assert_eq!(g[0].variants, ["handoffs", "Handoff"]);
        assert_eq!((g[0].rows, g[0].notes), (4, 3));
        // a tie goes to the smaller slug
        let n = notes(&[("handoff", &["a"]), ("handoffs", &["b"])]);
        assert_eq!(build_groups(&clusters, &labels, &n)[0].canonical, "handoff");
    }

    #[test]
    fn a_group_is_found_by_label_or_slug() {
        let clusters = vec![slugs(&["handoff", "handoffs"])];
        let labels = HashMap::new();
        let n = notes(&[("handoff", &["a", "b"]), ("handoffs", &["a"])]);
        let g = build_groups(&clusters, &labels, &n);
        assert!(find_group(&g, "Handoff").is_some());
        assert!(find_group(&g, "handoffs").is_none());
    }

    #[test]
    fn only_an_owner_merge_leaves_the_approval_event() {
        let names = vec!["handoffs".to_owned()];
        let ev = merged_event(true, "handoff", &names, 3, "2026-12-21T00:00:00Z").unwrap();
        assert_eq!(ev["event"], "concept_merged");
        assert_eq!(ev["judge"], "owner");
        assert_eq!(ev["rewritten_notes"], 3);
        assert!(merged_event(false, "handoff", &names, 3, "t").is_none());
        // pressed again before the sync read the first merge back: 202 with 0 notes, no 2nd approval
        assert!(merged_event(true, "handoff", &names, 0, "t").is_none());
    }

    fn members(of: &[&str]) -> HashSet<String> {
        of.iter().map(|s| (*s).to_owned()).collect()
    }

    const NOTE: &str =
        "---\ntitle: t\nconcepts:\n- Handoffs\n- rust\n- handoffing\ntags:\n- x\n---\nbody\n";

    #[test]
    fn merge_replaces_in_place_drops_the_repeat_and_records_provenance() {
        let out = merge_note(
            NOTE,
            &members(&["handoffs", "handoffing"]),
            "handoff",
            "Handoff",
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            out,
            "---\ntitle: t\nconcepts:\n- Handoff\n- rust\nconcepts_merged:\n- from: Handoffs\n  to: Handoff\n  at: 0\n- from: handoffing\n  to: Handoff\n  at: 2\n  dropped: true\ntags:\n- x\n---\nbody\n"
        );
        assert_eq!(revert_note(&out, "handoff").unwrap().unwrap(), NOTE);
    }

    #[test]
    fn a_note_that_already_has_the_canonical_only_loses_the_member() {
        let note = "---\nconcepts:\n  - handoffs\n  - handoff\n---\nb\n";
        let out = merge_note(note, &members(&["handoffs"]), "handoff", "handoff")
            .unwrap()
            .unwrap();
        assert!(out.starts_with("---\nconcepts:\n  - handoff\nconcepts_merged:\n  - from: handoffs\n    to: handoff\n    at: 0\n    dropped: true\n---\n"));
        assert_eq!(revert_note(&out, "handoff").unwrap().unwrap(), note);
    }

    #[test]
    fn flow_lists_round_trip_and_untouched_notes_are_left_alone() {
        let note = "---\nconcepts: [handoffs, rust]\n---\nb\n";
        let out = merge_note(note, &members(&["handoffs"]), "handoff", "handoff")
            .unwrap()
            .unwrap();
        assert!(out.starts_with("---\nconcepts: [handoff, rust]\nconcepts_merged:\n"));
        assert_eq!(revert_note(&out, "handoff").unwrap().unwrap(), note);
        assert_eq!(
            merge_note(
                "---\nconcepts: [rust]\n---\nb\n",
                &members(&["handoffs"]),
                "handoff",
                "handoff"
            ),
            Ok(None)
        );
        assert_eq!(
            merge_note("no frontmatter", &members(&["x"]), "y", "y").unwrap_err(),
            NoteFault::Unsupported("no frontmatter".to_owned())
        );
    }

    #[test]
    fn a_second_merge_waits_for_the_revert_and_a_revert_of_another_name_is_a_no_op() {
        let out = merge_note(NOTE, &members(&["handoffs"]), "handoff", "Handoff")
            .unwrap()
            .unwrap();
        assert_eq!(
            merge_note(&out, &members(&["handoffing"]), "handoff", "Handoff"),
            Err(NoteFault::AlreadyMerged)
        );
        assert_eq!(revert_note(&out, "other").unwrap(), None);
    }

    #[test]
    fn a_name_that_needs_quotes_survives_the_round_trip() {
        let note = "---\nconcepts:\n- 'yes: handoffs'\n- handoffs\n---\nb\n";
        let out = merge_note(note, &members(&["handoffs"]), "handoff", "handoff")
            .unwrap()
            .unwrap();
        assert_eq!(revert_note(&out, "handoff").unwrap().unwrap(), note);
    }

    #[test]
    fn a_planted_symlink_at_the_temp_path_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, "keep").unwrap();
        let note = dir.path().join("n.md");
        std::fs::write(&note, "old").unwrap();
        std::os::unix::fs::symlink(&victim, dir.path().join(".n.md.concept-variants.tmp")).unwrap();
        assert!(write_atomic(&note, "new").is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(&note).unwrap(), "old");
        // with the temp path free the write goes through and leaves no temp behind
        std::fs::remove_file(dir.path().join(".n.md.concept-variants.tmp")).unwrap();
        write_atomic(&note, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&note).unwrap(), "new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn owner_authorship_is_read_from_the_frontmatter() {
        assert!(is_owner_authored("---\nauthor: owner\n---\nb\n"));
        assert!(!is_owner_authored("---\nauthor: inferred\n---\nb\n"));
    }

    fn group_of(names: &[&str], notes_of: &[(&str, &[&str])]) -> Group {
        let clusters = variant_clusters(&slugs(names));
        let labels: HashMap<String, String> = names
            .iter()
            .map(|s| ((*s).to_owned(), (*s).to_owned()))
            .collect();
        build_groups(&clusters, &labels, &notes(notes_of)).remove(0)
    }

    #[test]
    fn a_plural_only_bundle_survives_as_its_singular_even_when_the_plural_is_used_more() {
        let group = group_of(
            &["handoff", "handoffs"],
            &[("handoffs", &["a", "b"]), ("handoff", &["c"])],
        );
        assert_eq!(
            group.canonical, "handoffs",
            "the per-bundle button keeps the most-used name"
        );
        assert!(group.plural_only);
        let batch = group.plural_form().unwrap();
        assert_eq!(
            (batch.canonical.as_str(), batch.members),
            ("handoff", slugs(&["handoff", "handoffs"]))
        );
        assert_eq!(batch.subject, "handoff");
    }

    #[test]
    fn es_plurals_and_two_plurals_of_one_singular_are_plural_only() {
        assert!(group_of(&["class", "classes"], &[]).plural_only);
        let both = group_of(&["handoff", "handoffs", "handoffes"], &[]);
        assert_eq!(
            both.plural_form().unwrap().members,
            slugs(&["handoff", "handoffes", "handoffs"])
        );
    }

    #[test]
    fn not_plural_names_and_ing_ed_bundles_are_not_plural_only() {
        for set in [
            &["window", "windows"][..],
            // a NOT_PLURAL word anywhere in the bundle, even as its singular side, keeps it out
            &["windows", "windowses"],
            &["status", "statuses"],
            &["build", "building"],
            &["deploy", "deployed"],
            &["test", "tests", "testing"],
            &["test", "tests", "tested"],
        ] {
            let group = group_of(set, &[]);
            assert!(!group.plural_only, "{set:?}");
            assert_eq!(group.plural_form(), None, "{set:?}");
        }
    }

    #[test]
    fn the_order_of_groups_is_notes_first_and_the_rest_view_drops_the_batch_bundles() {
        let clusters = variant_clusters(&slugs(&["handoff", "handoffs", "build", "building"]));
        let groups = build_groups(
            &clusters,
            &HashMap::new(),
            &notes(&[("handoffs", &["a", "b", "c"])]),
        );
        assert_eq!(groups[0].canonical, "handoffs", "the order is as it was");
        let rest = without_plural_only(groups);
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].canonical, "build");
    }

    #[test]
    fn a_note_in_two_bundles_is_rewritten_once_and_reverts_byte_for_byte() {
        let note = "---\nconcepts:\n- handoffs\n- rust\n- deploys\n- deploy\n---\nb\n";
        let targets = [
            Target {
                members: members(&["handoffs"]),
                canonical_slug: "handoff".into(),
                canonical_label: "handoff".into(),
            },
            Target {
                members: members(&["deploys"]),
                canonical_slug: "deploy".into(),
                canonical_label: "deploy".into(),
            },
        ];
        let out = merge_note_targets(note, &targets).unwrap().unwrap();
        assert_eq!(out.matches("concepts_merged:").count(), 1);
        assert!(
            out.starts_with("---\nconcepts:\n- handoff\n- rust\n- deploy\n"),
            "{out}"
        );
        // pressed again before the sync read the notes back: nothing left to rewrite
        assert_eq!(merge_note_targets(&out, &targets), Ok(None));
        assert_eq!(revert_note(&out, "deploy").unwrap().unwrap(), note);
        assert_eq!(revert_note(&out, "handoff").unwrap().unwrap(), note);
    }
}
