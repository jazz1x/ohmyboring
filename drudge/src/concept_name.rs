//! C-CONCEPT-NAME1 — the concept-naming rule every note write passes through (`remember`, which
//! distill also calls). The owner's rule (12-21): lowercase, `-` between words, no plural, no
//! incident or cycle number in the name, no broad one-word name, and look the name up before
//! coining a new one.
//!
//! The engine settles what it can check without judgement:
//!   - the spelling form: lowercase, runs of space / `_` / `/` / `-` become one `-`;
//!   - an incident, PR, cycle, note or date number (`c-thread3`, `pr-617`, `#622`,
//!     `wiki-00000049851`, `2026-12-21`) drops the name;
//!   - a name whose graph key (`ingest::slugify`) is already a concept keeps the established
//!     spelling, and a plural (`-s` / `-es`) of an established concept becomes that concept.
//!
//! "Broad one word" needs judgement, so it lives in the prompts ([`RULE`]), not here. Nothing is
//! deleted from the graph: only the names a new note is written with change.

use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use crate::concept_variants::{CONCEPT_PREFIX, MIN_STEM, slug_of};
use crate::ingest::slugify;
use crate::store::Store;

/// Plural endings folded onto an established concept. `-ing` / `-ed` stay out: those are the
/// owner's button in `/repairs/concept-variants` (`build` / `building` are not always one idea).
pub const PLURAL_SUFFIXES: [&str; 2] = ["es", "s"];

/// The rule as the prompts state it, so distill and `remember` say the same thing.
pub const RULE: &str = "lowercase English words joined by '-' (e.g. code-parity, version-upgrade); \
singular, never plural; no incident, PR, cycle or date number in the name (not c-thread3, pr-617); \
no broad one-word name (not devops, blocked, automation) — name the specific idea; \
reuse an established concept name before coining a new one";

/// Each compiles (`tests::every_numbered_pattern_compiles`), so none is lost by `filter_map`.
const NUMBERED_PATTERNS: [&str; 7] = [
    // contract / cycle ids: c-thread3, c-onto1-metrics1
    r"^c-[a-z]+[0-9]",
    // PR / issue numbers
    r"(^|-)pr-?[0-9]+($|-)",
    r"#[0-9]",
    // note ids
    r"(^|-)wiki-?[0-9]{3,}",
    // dates: 2026-12-21 anywhere, 12-21 at the start
    r"(^|-)20[0-9]{2}-[0-9]{2}",
    r"^[0-9]{2}-[0-9]{2}($|-)",
    // numbered cycles / incidents / slices
    r"(^|-)(cycle|incident|slice|round|sprint)-?[0-9]+($|-)",
];

static NUMBERED: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    NUMBERED_PATTERNS
        .iter()
        .filter_map(|p| Regex::new(p).ok())
        .collect()
});

/// The spelling form: trimmed, lowercase, every run of space / `_` / `/` / `-` one `-`, no `-`
/// at either end. `.` is kept (`.net`, `node.js`): slugify gives those their key.
pub fn form(name: &str) -> String {
    let lower = name.trim().to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut sep = false;
    for c in lower.chars() {
        if c.is_whitespace() || matches!(c, '_' | '-' | '/') {
            sep = true;
        } else {
            if sep && !out.is_empty() {
                out.push('-');
            }
            sep = false;
            out.push(c);
        }
    }
    out
}

/// Whether the (formed) name carries an incident, PR, cycle, note or date number.
pub fn numbered(formed: &str) -> bool {
    NUMBERED.iter().any(|re| re.is_match(formed))
}

/// Why one name changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// Only the spelling form changed (`new_idea` → `new-idea`).
    Form,
    /// The graph already has this concept; its spelling is kept.
    Established,
    /// A plural of an established concept became that concept.
    Plural,
    /// An incident, PR, cycle, note or date number: dropped.
    Numbered,
    /// An earlier name on the same note already took this concept: dropped.
    Repeat,
    /// Blank: dropped.
    Empty,
}

/// What happened to one name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    pub from: String,
    /// `None` when the name was dropped.
    pub to: Option<String>,
    pub why: Why,
}

/// The graph keys whose concept node, if it exists, settles `names`: each name's own key and its
/// singular keys. Ask the store for these, then pass its answer to [`settle`].
pub fn lookup_keys(names: &[String]) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for name in names {
        let key = slugify(&form(name));
        if key.is_empty() {
            continue;
        }
        keys.extend(singular_keys(&key));
        keys.push(key);
    }
    keys.sort();
    keys.dedup();
    keys
}

/// Keys that end like a plural and are not one: their "singular" is another idea (`https` is not
/// several `http`, `windows` the OS is not several `window`). Found by the independent check of
/// #624; widen it when a settled answer shows a wrong fold.
pub const NOT_PLURAL: [&str; 12] = [
    "https",
    "windows",
    "news",
    "kubernetes",
    "jenkins",
    "rails",
    "pandas",
    "analytics",
    "physics",
    "graphics",
    "status",
    "series",
];

fn singular_keys(key: &str) -> Vec<String> {
    if NOT_PLURAL.contains(&key) {
        return Vec::new();
    }
    PLURAL_SUFFIXES
        .iter()
        .filter_map(|s| key.strip_suffix(s))
        .filter(|stem| stem.chars().count() >= MIN_STEM)
        .map(str::to_owned)
        .collect()
}

/// Settle a note's concept names against the established ones (`established`: graph key → the
/// label its node carries). Order is kept; a name whose key an earlier name already took is
/// dropped. Names with no graph key (Hangul only) are kept as written: the graph ignores them and
/// the prompts ask for English.
pub fn settle(
    names: &[String],
    established: &BTreeMap<String, String>,
) -> (Vec<String>, Vec<Change>) {
    let mut kept = Vec::new();
    let mut changes = Vec::new();
    let mut taken: HashSet<String> = HashSet::new();
    let dropped = |from: &str, why| Change {
        from: from.to_owned(),
        to: None,
        why,
    };
    for name in names {
        let raw = name.trim();
        if raw.is_empty() {
            changes.push(dropped(name, Why::Empty));
            continue;
        }
        let formed = form(raw);
        if numbered(&formed) {
            changes.push(dropped(name, Why::Numbered));
            continue;
        }
        let key = slugify(&formed);
        if key.is_empty() {
            kept.push(raw.to_owned());
            continue;
        }
        let (settled, key, why) = if let Some(label) = established.get(&key) {
            (form(label), key, Why::Established)
        } else if let Some((stem, label)) = singular_keys(&key)
            .into_iter()
            .find_map(|s| established.get(&s).map(|l| (s, l)))
        {
            (form(label), stem, Why::Plural)
        } else {
            (formed, key, Why::Form)
        };
        if !taken.insert(key) {
            changes.push(dropped(name, Why::Repeat));
            continue;
        }
        if settled != raw {
            changes.push(Change {
                from: name.clone(),
                to: Some(settled.clone()),
                why,
            });
        }
        kept.push(settled);
    }
    (kept, changes)
}

/// [`settle`] against the concept nodes `store` holds for the names' [`lookup_keys`]. With no
/// store, or a store that cannot answer, the names are settled against nothing — the spelling
/// form and the numbered-name drop still apply, and the note is never refused for it.
pub async fn settle_on(store: Option<&Store>, names: &[String]) -> (Vec<String>, Vec<Change>) {
    let ids: Vec<String> = lookup_keys(names)
        .iter()
        .map(|k| format!("{CONCEPT_PREFIX}{k}"))
        .collect();
    let established: BTreeMap<String, String> = match store {
        Some(store) => match store.entity_concept_labels(&ids).await {
            Ok(rows) => rows
                .into_iter()
                .filter_map(|(id, label)| slug_of(&id).map(|k| (k.to_owned(), label)))
                .collect(),
            Err(e) => {
                eprintln!("[concept_name] concept lookup failed, settling by form only: {e:#}");
                BTreeMap::new()
            }
        },
        None => BTreeMap::new(),
    };
    settle(names, &established)
}

/// One line for the `remember` answer, empty when nothing but the spelling form changed:
/// ` · concepts settled: owner-decisions→owner-decision, c-thread3→(dropped)`.
pub fn summary(changes: &[Change]) -> String {
    let shown: Vec<String> = changes
        .iter()
        .filter(|c| c.why != Why::Form)
        .map(|c| format!("{}→{}", c.from, c.to.as_deref().unwrap_or("(dropped)")))
        .collect();
    if shown.is_empty() {
        String::new()
    } else {
        format!(" · concepts settled: {}", shown.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    fn est(v: &[(&str, &str)]) -> BTreeMap<String, String> {
        v.iter()
            .map(|(k, l)| ((*k).to_owned(), (*l).to_owned()))
            .collect()
    }

    #[test]
    fn form_lowercases_and_joins_with_one_dash() {
        assert_eq!(form("Golden Set"), "golden-set");
        assert_eq!(form("north_star__metric"), "north-star-metric");
        assert_eq!(form(" -merge/gate- "), "merge-gate");
        assert_eq!(form("bge-m3"), "bge-m3");
        assert_eq!(form("C++"), "c++");
        assert_eq!(form(".NET runtime"), ".net-runtime");
        assert_eq!(form("판정과 실행의 분리"), "판정과-실행의-분리");
    }

    #[test]
    fn every_numbered_pattern_compiles() {
        assert_eq!(NUMBERED.len(), NUMBERED_PATTERNS.len());
    }

    #[test]
    fn numbered_names_are_caught() {
        for n in [
            "c-thread3",
            "C-ONTO1-METRICS1",
            "pr-617",
            "fix_pr617",
            "issue #622",
            "wiki-00000049851",
            "2026-12-21 review",
            "12-21-direction",
            "cycle 12",
            "slice3-cleanup",
        ] {
            assert!(numbered(&form(n)), "{n} should be numbered");
        }
    }

    #[test]
    fn plain_names_with_digits_pass() {
        for n in [
            "bge-m3",
            "http2",
            "s3-upload",
            "utf-8",
            "c-api",
            "oauth2-pkce",
            "pr-review",
        ] {
            assert!(!numbered(&form(n)), "{n} should pass");
        }
    }

    #[test]
    fn established_spelling_wins_and_plural_folds_onto_it() {
        let e = est(&[
            ("ownerdecision", "owner decision"),
            ("mergegate", "merge-gate"),
            ("test", "test"),
        ]);
        let (kept, changes) = settle(
            &names(&[
                "Owner_Decisions",
                "merge-gates",
                "Merge Gate",
                "tests",
                "new_idea",
            ]),
            &e,
        );
        assert_eq!(
            kept,
            names(&["owner-decision", "merge-gate", "test", "new-idea"])
        );
        let whys: Vec<_> = changes.iter().map(|c| (c.from.as_str(), c.why)).collect();
        assert_eq!(
            whys,
            vec![
                ("Owner_Decisions", Why::Plural),
                ("merge-gates", Why::Plural),
                ("Merge Gate", Why::Repeat),
                ("tests", Why::Plural),
                ("new_idea", Why::Form),
            ]
        );
    }

    #[test]
    fn an_established_name_written_its_own_way_is_left_alone() {
        let (kept, changes) = settle(
            &names(&["merge-gate"]),
            &est(&[("mergegate", "merge-gate")]),
        );
        assert_eq!(kept, names(&["merge-gate"]));
        assert_eq!(changes, Vec::<Change>::new());
    }

    #[test]
    fn a_word_that_only_looks_plural_keeps_its_own_concept() {
        let e = est(&[("http", "http"), ("window", "window")]);
        let (kept, changes) = settle(&names(&["https", "Windows"]), &e);
        assert_eq!(kept, names(&["https", "windows"]));
        assert_eq!(
            changes.iter().map(|c| c.why).collect::<Vec<_>>(),
            [Why::Form]
        );
    }

    #[test]
    fn a_short_stem_is_not_a_plural() {
        // `bugs` / `bug`: the stem is under MIN_STEM, a different word as far as this rule goes.
        let (kept, _) = settle(&names(&["bugs"]), &est(&[("bug", "bug")]));
        assert_eq!(kept, names(&["bugs"]));
    }

    #[test]
    fn numbered_and_empty_names_drop_and_hangul_is_kept() {
        let (kept, changes) = settle(&names(&["c-thread3", " ", "판정과 실행의 분리"]), &est(&[]));
        assert_eq!(kept, names(&["판정과 실행의 분리"]));
        let whys: Vec<_> = changes.iter().map(|c| (c.to.clone(), c.why)).collect();
        assert_eq!(whys, vec![(None, Why::Numbered), (None, Why::Empty)]);
    }

    #[test]
    fn lookup_keys_ask_for_each_key_and_its_singulars() {
        assert_eq!(
            lookup_keys(&names(&["Merge Gates", "bugs", "c++", "판정"])),
            names(&["bugs", "cpp", "mergegat", "mergegate", "mergegates"])
        );
    }

    #[test]
    fn summary_names_folds_and_drops_but_not_plain_reform() {
        let (_, changes) = settle(
            &names(&["new_idea", "owner-decisions", "c-thread3"]),
            &est(&[("ownerdecision", "owner-decision")]),
        );
        assert_eq!(
            summary(&changes),
            " · concepts settled: owner-decisions→owner-decision, c-thread3→(dropped)"
        );
        assert_eq!(summary(&changes[..1]), "");
    }
}
