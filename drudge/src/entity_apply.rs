//! C-ENTITY2-RS: `entity-apply` / `entity-revert` — put the concepts a model picked from
//! `entity propose` into a note's frontmatter, and take back exactly those.
//!
//! The picks come from outside drudge (`scripts/entity_pick.py`). Apply adds each new slug to the
//! note's `concepts:` and records the same slugs under `concepts_proposed:`; revert removes what
//! `concepts_proposed:` lists and drops that key. Neither touches the graph: the next sync reads
//! the frontmatter like any other note. Edits are line-level on the YAML block, the way
//! `vault::set_relates_to` does it, so every other byte of the note stays as it was.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::ingest::slugify;
use crate::vault::split_frontmatter;

const CONCEPTS: &str = "concepts";
const PROPOSED: &str = "concepts_proposed";
/// Written when apply had to create `concepts:` itself, so revert can take the key out again.
const CREATED: &str = "concepts_proposed_created_key";
const CREATED_HEAD: &str = "concepts_proposed_created_key:";

/// One line of the picks JSONL.
#[derive(Debug, Deserialize)]
pub struct Pick {
    pub source_path: String,
    /// Where the note lives on this machine when `source_path` (the store's key) is not that path.
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub picked: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Apply,
    Revert,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub changed: usize,
    pub unchanged: usize,
    pub failed: usize,
}

impl Report {
    /// ` (dry-run): changed=… unchanged=… failed=…` — the tail of the command's one output line.
    #[must_use]
    pub fn line(&self, dry_run: bool) -> String {
        format!(
            "{}: changed={} unchanged={} failed={}",
            if dry_run { " (dry-run)" } else { "" },
            self.changed,
            self.unchanged,
            self.failed
        )
    }
}

/// Parse the picks file. A blank line is skipped; any other malformed line fails the whole read.
///
/// # Errors
/// A line that is not `{source_path, picked}` JSON, or a pick that is not already a concept slug
/// (`[a-z0-9]+`, what `ingest::slugify` returns for itself).
pub fn parse_picks(jsonl: &str) -> Result<Vec<Pick>> {
    let mut out = Vec::new();
    for (i, line) in jsonl.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let pick: Pick =
            serde_json::from_str(line).with_context(|| format!("picks line {}", i + 1))?;
        for slug in &pick.picked {
            if slug.is_empty() || slugify(slug) != *slug {
                bail!("picks line {}: {slug:?} is not a concept slug", i + 1);
            }
        }
        out.push(pick);
    }
    Ok(out)
}

/// How one list key sits in the YAML block.
#[derive(Debug)]
enum Shape {
    Absent,
    /// `key: [a, b]` or `key: []`, one line.
    Flow {
        line: usize,
        items: Vec<String>,
    },
    /// `key:` then `- item` lines `first..end`.
    Block {
        line: usize,
        end: usize,
        items: Vec<String>,
    },
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    for q in ['"', '\''] {
        if let Some(inner) = s.strip_prefix(q).and_then(|r| r.strip_suffix(q)) {
            return inner.to_owned();
        }
    }
    s.to_owned()
}

fn shape(lines: &[String], key: &str) -> Result<Shape> {
    let head = format!("{key}:");
    let Some(line) = lines.iter().position(|l| l.starts_with(&head)) else {
        return Ok(Shape::Absent);
    };
    let rest = lines[line][head.len()..].trim();
    if let Some(inner) = rest.strip_prefix('[') {
        let inner = inner
            .strip_suffix(']')
            .with_context(|| format!("{key}: unterminated flow list"))?;
        let items = inner
            .split(',')
            .map(unquote)
            .filter(|s| !s.is_empty())
            .collect();
        return Ok(Shape::Flow { line, items });
    }
    if !rest.is_empty() {
        bail!("{key}: expected a list, found {rest:?}");
    }
    let mut end = line + 1;
    let mut items = Vec::new();
    while let Some(item) = lines
        .get(end)
        .and_then(|l| l.trim_start().strip_prefix('-'))
    {
        items.push(unquote(item));
        end += 1;
    }
    Ok(Shape::Block { line, end, items })
}

fn items_of(lines: &[String], key: &str) -> Result<Vec<String>> {
    Ok(match shape(lines, key)? {
        Shape::Absent => Vec::new(),
        Shape::Flow { items, .. } | Shape::Block { items, .. } => items,
    })
}

fn flow(key: &str, items: &[String]) -> String {
    format!("{key}: [{}]", items.join(", "))
}

/// Add `new` (already known to be absent) to the end of `key`'s list, in the list's own style.
fn push_items(lines: &mut Vec<String>, key: &str, new: &[String]) -> Result<()> {
    if new.is_empty() {
        return Ok(());
    }
    match shape(lines, key)? {
        Shape::Absent => {
            lines.push(format!("{key}:"));
            lines.extend(new.iter().map(|s| format!("- {s}")));
        }
        Shape::Flow { line, mut items } => {
            if items.is_empty() {
                lines.splice(line..=line, block(key, new));
            } else {
                items.extend_from_slice(new);
                lines[line] = flow(key, &items);
            }
        }
        Shape::Block { end, .. } => {
            let indent: String = lines[end - 1]
                .chars()
                .take_while(|c| c.is_whitespace())
                .collect();
            let added = new.iter().map(|s| format!("{indent}- {s}"));
            lines.splice(end..end, added.collect::<Vec<_>>());
        }
    }
    Ok(())
}

fn block(key: &str, items: &[String]) -> Vec<String> {
    std::iter::once(format!("{key}:"))
        .chain(items.iter().map(|s| format!("- {s}")))
        .collect()
}

/// Remove `gone` from `key`'s list; a list left empty is written `key: []`.
fn drop_items(lines: &mut Vec<String>, key: &str, gone: &[String]) -> Result<()> {
    match shape(lines, key)? {
        Shape::Absent => {}
        Shape::Flow { line, items } => {
            let kept: Vec<String> = items.into_iter().filter(|i| !gone.contains(i)).collect();
            lines[line] = flow(key, &kept);
        }
        Shape::Block { line, end, items } => {
            let mut keep_at = Vec::new();
            for (n, i) in (line + 1..end).enumerate() {
                if !gone.contains(&items[n]) {
                    keep_at.push(lines[i].clone());
                }
            }
            let replacement = if keep_at.is_empty() {
                vec![format!("{key}: []")]
            } else {
                std::iter::once(lines[line].clone())
                    .chain(keep_at)
                    .collect()
            };
            lines.splice(line..end, replacement);
        }
    }
    Ok(())
}

fn drop_key(lines: &mut Vec<String>, key: &str) -> Result<()> {
    match shape(lines, key)? {
        Shape::Absent => {}
        Shape::Flow { line, .. } => {
            lines.remove(line);
        }
        Shape::Block { line, end, .. } => {
            lines.drain(line..end);
        }
    }
    Ok(())
}

/// The frontmatter YAML with `picked` added. `None` when nothing is new (idempotent re-run).
/// Pure.
///
/// # Errors
/// A `concepts` / `concepts_proposed` value that is not a list.
pub fn apply_yaml(yaml: &str, picked: &[String]) -> Result<Option<String>> {
    let mut lines: Vec<String> = yaml.lines().map(str::to_owned).collect();
    let have = items_of(&lines, CONCEPTS)?;
    let proposed = items_of(&lines, PROPOSED)?;
    let mut fresh: Vec<String> = Vec::new();
    for slug in picked {
        if !have.contains(slug) && !fresh.contains(slug) {
            fresh.push(slug.clone());
        }
    }
    if fresh.is_empty() {
        return Ok(None);
    }
    let created = matches!(shape(&lines, CONCEPTS)?, Shape::Absent);
    push_items(&mut lines, CONCEPTS, &fresh)?;
    if created {
        lines.push(format!("{CREATED}: true"));
    }
    let unrecorded: Vec<String> = fresh
        .iter()
        .filter(|s| !proposed.contains(s))
        .cloned()
        .collect();
    push_items(&mut lines, PROPOSED, &unrecorded)?;
    Ok(Some(lines.join("\n")))
}

/// The frontmatter YAML with exactly the `concepts_proposed` slugs taken out of `concepts` and the
/// provenance key dropped. `None` when the note has no provenance. Pure.
///
/// # Errors
/// A `concepts` / `concepts_proposed` value that is not a list.
pub fn revert_yaml(yaml: &str) -> Result<Option<String>> {
    let mut lines: Vec<String> = yaml.lines().map(str::to_owned).collect();
    let proposed = items_of(&lines, PROPOSED)?;
    if matches!(shape(&lines, PROPOSED)?, Shape::Absent) {
        return Ok(None);
    }
    drop_items(&mut lines, CONCEPTS, &proposed)?;
    if let Some(at) = lines.iter().position(|l| l.starts_with(CREATED_HEAD)) {
        lines.remove(at);
        // the key was ours; it goes only if nothing else was added to it since
        if items_of(&lines, CONCEPTS)?.is_empty() {
            drop_key(&mut lines, CONCEPTS)?;
        }
    }
    drop_key(&mut lines, PROPOSED)?;
    Ok(Some(lines.join("\n")))
}

/// Rewrite one note's text. `None` = already in the wanted state.
fn rewrite(text: &str, picked: &[String], mode: Mode) -> Result<Option<String>> {
    let (yaml, body) = split_frontmatter(text).context("no frontmatter")?;
    if yaml.contains('\r') {
        bail!("CRLF frontmatter is not edited");
    }
    let new = match mode {
        Mode::Apply => apply_yaml(yaml, picked)?,
        Mode::Revert => revert_yaml(yaml)?,
    };
    Ok(new.map(|y| format!("---\n{y}\n---\n{body}")))
}

fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".entity-tmp");
    let tmp = PathBuf::from(tmp);
    // create_new = O_EXCL: a file or symlink already at the temp path is an error, never followed
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .with_context(|| format!("create {}", tmp.display()))?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .with_context(|| format!("write {}", tmp.display()))
        .and_then(|()| {
            fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))
        });
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Run apply or revert over the picks. `dry_run` writes nothing and only counts. A note must resolve (symlinks
/// followed) to a path under `vault`.
///
/// # Errors
/// Unreadable picks file or an escape from `vault`; a note that fails is counted in
/// `Report::failed` and printed to stderr, not fatal.
pub fn run(picks: &[Pick], vault: &Path, mode: Mode, dry_run: bool) -> Result<Report> {
    let root = vault
        .canonicalize()
        .with_context(|| format!("vault folder {}", vault.display()))?;
    let mut report = Report::default();
    for pick in picks {
        let named = PathBuf::from(pick.file.as_deref().unwrap_or(&pick.source_path));
        let path = match named.canonicalize() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("[entity] {}: {e}", named.display());
                report.failed += 1;
                continue;
            }
        };
        anyhow::ensure!(
            path.starts_with(&root),
            "{} resolves to {}, outside {}",
            named.display(),
            path.display(),
            root.display()
        );
        let outcome = fs::read_to_string(&path)
            .with_context(|| format!("read {}", path.display()))
            .and_then(|text| rewrite(&text, &pick.picked, mode));
        match outcome {
            Ok(None) => report.unchanged += 1,
            Ok(Some(new)) => {
                if !dry_run && let Err(e) = write_atomic(&path, &new) {
                    eprintln!("[entity] {}: {e:#}", path.display());
                    report.failed += 1;
                    continue;
                }
                report.changed += 1;
            }
            Err(e) => {
                eprintln!("[entity] {}: {e:#}", path.display());
                report.failed += 1;
            }
        }
    }
    Ok(report)
}

/// Every `*.md` under `dir` (one level, the wiki folder), as picks with nothing picked — the
/// revert-everything input.
///
/// # Errors
/// The folder cannot be read.
pub fn notes_in(dir: &Path) -> Result<Vec<Pick>> {
    let mut out: Vec<Pick> = fs::read_dir(dir)
        .with_context(|| format!("read {}", dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "md"))
        .map(|p| Pick {
            source_path: p.to_string_lossy().into_owned(),
            file: None,
            picked: Vec::new(),
        })
        .collect();
    out.sort_by(|a, b| a.source_path.cmp(&b.source_path));
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const BLOCK: &str = "---\ntitle: t\nconcepts:\n- alpha\n- beta\ntags:\n- x\n---\nbody\n";
    const EMPTY: &str = "---\ntitle: t\nconcepts: []\ntags: []\n---\nbody\n";
    const FLOW: &str = "---\ntitle: t\nconcepts: [alpha, beta]\n---\nbody\n";

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_owned()).collect()
    }

    fn picks_for(path: &Path, picked: &[&str]) -> Vec<Pick> {
        vec![Pick {
            source_path: path.to_string_lossy().into_owned(),
            file: None,
            picked: s(picked),
        }]
    }

    fn roundtrip(original: &str, picked: &[&str]) {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("wiki-1.md");
        fs::write(&note, original).unwrap();
        let p = picks_for(&note, picked);

        let r = run(&p, dir.path(), Mode::Apply, false).unwrap();
        assert_eq!((r.changed, r.failed), (1, 0));
        let applied = fs::read_to_string(&note).unwrap();
        for slug in picked {
            assert!(applied.contains(slug), "{slug} missing:\n{applied}");
        }
        assert!(applied.contains("concepts_proposed:"));
        assert!(applied.ends_with("---\nbody\n"));

        // idempotent: a second apply changes nothing
        let again = run(&p, dir.path(), Mode::Apply, false).unwrap();
        assert_eq!((again.changed, again.unchanged), (0, 1));
        assert_eq!(fs::read_to_string(&note).unwrap(), applied);

        let r = run(&p, dir.path(), Mode::Revert, false).unwrap();
        assert_eq!(r.changed, 1);
        assert_eq!(fs::read_to_string(&note).unwrap(), original);
        let again = run(&p, dir.path(), Mode::Revert, false).unwrap();
        assert_eq!((again.changed, again.unchanged), (0, 1));
    }

    #[test]
    fn block_list_round_trips_byte_identical() {
        roundtrip(BLOCK, &["gamma", "delta"]);
    }

    #[test]
    fn note_without_concepts_key_round_trips_byte_identical() {
        roundtrip("---\ntitle: t\ntags:\n- x\n---\nbody\n", &["gamma"]);
    }

    #[test]
    fn empty_list_round_trips_byte_identical() {
        roundtrip(EMPTY, &["gamma"]);
    }

    #[test]
    fn flow_list_round_trips_byte_identical() {
        roundtrip(FLOW, &["gamma"]);
    }

    #[test]
    fn revert_removes_only_what_provenance_lists() {
        // `beta` was the owner's, `gamma` ours; revert keeps beta.
        let yaml = "concepts:\n- alpha\n- beta\n- gamma\nconcepts_proposed:\n- gamma";
        assert_eq!(
            revert_yaml(yaml).unwrap().unwrap(),
            "concepts:\n- alpha\n- beta"
        );
    }

    #[test]
    fn a_concept_the_owner_already_has_is_not_claimed_as_ours() {
        let out = apply_yaml("concepts:\n- alpha", &s(&["alpha", "gamma"]))
            .unwrap()
            .unwrap();
        assert_eq!(
            out,
            "concepts:\n- alpha\n- gamma\nconcepts_proposed:\n- gamma"
        );
        assert!(
            apply_yaml("concepts:\n- alpha", &s(&["alpha"]))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn dry_run_counts_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("wiki-1.md");
        fs::write(&note, BLOCK).unwrap();
        let r = run(&picks_for(&note, &["gamma"]), dir.path(), Mode::Apply, true).unwrap();
        assert_eq!(r.changed, 1);
        assert_eq!(fs::read_to_string(&note).unwrap(), BLOCK);
    }

    #[test]
    fn a_pick_outside_the_vault_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let note = other.path().join("wiki-1.md");
        fs::write(&note, BLOCK).unwrap();
        assert!(
            run(
                &picks_for(&note, &["gamma"]),
                dir.path(),
                Mode::Apply,
                false
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(&note).unwrap(), BLOCK);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_inside_the_vault_pointing_outside_is_refused() {
        let vault = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let target = other.path().join("secret.md");
        fs::write(&target, BLOCK).unwrap();
        let link = vault.path().join("wiki-1.md");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(
            run(
                &picks_for(&link, &["gamma"]),
                vault.path(),
                Mode::Apply,
                false
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), BLOCK);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_planted_at_the_temp_path_is_not_followed() {
        let vault = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let victim = other.path().join("victim.txt");
        fs::write(&victim, "keep").unwrap();
        let note = vault.path().join("wiki-1.md");
        fs::write(&note, BLOCK).unwrap();
        let tmp = vault.path().join("wiki-1.md.entity-tmp");
        std::os::unix::fs::symlink(&victim, &tmp).unwrap();
        let r = run(
            &picks_for(&note, &["gamma"]),
            vault.path(),
            Mode::Apply,
            false,
        )
        .unwrap();
        assert_eq!((r.changed, r.failed), (0, 1));
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
        assert_eq!(fs::read_to_string(&note).unwrap(), BLOCK);
    }

    #[test]
    fn a_dotdot_path_that_leaves_the_vault_is_refused() {
        let vault = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join("n.md"), BLOCK).unwrap();
        let sneaky = vault
            .path()
            .join("..")
            .join(other.path().file_name().unwrap())
            .join("n.md");
        assert!(
            run(
                &picks_for(&sneaky, &["gamma"]),
                vault.path(),
                Mode::Apply,
                false
            )
            .is_err()
        );
    }

    #[test]
    fn picks_must_be_slugs() {
        assert!(parse_picks("{\"source_path\":\"/a.md\",\"picked\":[\"Not A Slug\"]}").is_err());
        let ok = parse_picks("{\"source_path\":\"/a.md\",\"picked\":[\"abc1\"]}\n\n").unwrap();
        assert_eq!(ok.len(), 1);
    }
}
