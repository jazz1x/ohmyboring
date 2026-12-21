//! C-CONCEPT-SIMILAR1 — concepts whose meaning is close are not merged; they are tied by a
//! `similar` edge and nothing is deleted. Owner, 12-21: 「뜻이 가까운 개념은 합치지 않고 「비슷함」
//! 선으로만 잇는다. 지우지 않는다.」
//!
//! The rule is literal containment of word runs. A concept's tokens are its label lowercased,
//! with runs of space / `_` / `-` / `/` turned into one `-`, split on `-`. Child `C` links to
//! parent `P` (edge `concept:C` → `concept:P`, kind [`SIMILAR_KIND`]) when
//!   - `P`'s tokens appear as one contiguous run inside `C`'s tokens,
//!   - that run is not all of `C` (a whole match is the same name, not a closer one),
//!   - `P` has at least [`MIN_PARENT_TOKENS`] tokens (`pr` ⊂ `stale-pr-triage` is too loose),
//!   - `P` sits on at least [`MIN_PARENT_NOTES`] notes (a parent one note holds is no shared
//!     meaning yet), and `C` ≠ `P`.
//!
//! A child may have several parents. Labels with Hangul and labels whose slug is empty are
//! skipped on both sides. Measured on the vault: 2,252 of 14,637 orphan concepts get a link,
//! 3,788 links; a 20-item sample all read right (`token-leak-audit` → `token-leak`).
//!
//! Pure: rows in, links out. The reads, the replace and the call site live in
//! `store/concept_similar_store.rs` and `serve/scheduler.rs`.

use std::collections::{BTreeSet, HashMap};

use crate::ingest::slugify;

/// The edge kind every link carries; readers that walk edges must not count it.
pub const SIMILAR_KIND: &str = "similar";
pub const MIN_PARENT_TOKENS: usize = 2;
pub const MIN_PARENT_NOTES: usize = 2;

/// `label` as tokens, or `None` when the label is not a candidate (Hangul, empty slug, no token).
#[must_use]
pub fn tokens(label: &str) -> Option<Vec<String>> {
    if slugify(label).is_empty() || label.chars().any(is_hangul) {
        return None;
    }
    let spaced: String = label
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_whitespace() || matches!(c, '_' | '/') {
                '-'
            } else {
                c
            }
        })
        .collect();
    let out: Vec<String> = spaced
        .split('-')
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect();
    (!out.is_empty()).then_some(out)
}

fn is_hangul(c: char) -> bool {
    matches!(c, '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}' | '\u{AC00}'..='\u{D7A3}')
}

/// The concepts that can be a parent: at least [`MIN_PARENT_TOKENS`] tokens and a usable label.
/// The store asks for the note counts of exactly these slugs.
#[must_use]
pub fn parent_candidates(concepts: &[(String, String)]) -> Vec<String> {
    concepts
        .iter()
        .filter(|(_, label)| tokens(label).is_some_and(|t| t.len() >= MIN_PARENT_TOKENS))
        .map(|(slug, _)| slug.clone())
        .collect()
}

/// `(child slug, parent slug)` links, sorted and without repeats.
///
/// `concepts` is `(slug, label)` of every concept node; `notes` is how many distinct existing
/// notes each slug is `about`-linked from (a slug missing from it counts 0).
#[must_use]
pub fn similar_links(
    concepts: &[(String, String)],
    notes: &HashMap<String, usize>,
) -> Vec<(String, String)> {
    let parsed: Vec<(&str, Vec<String>)> = concepts
        .iter()
        .filter_map(|(slug, label)| Some((slug.as_str(), tokens(label)?)))
        .collect();
    let mut parents: HashMap<String, Vec<&str>> = HashMap::new();
    for (slug, toks) in &parsed {
        if toks.len() >= MIN_PARENT_TOKENS
            && notes.get(*slug).copied().unwrap_or(0) >= MIN_PARENT_NOTES
        {
            parents.entry(toks.join("-")).or_default().push(slug);
        }
    }
    let mut links = BTreeSet::new();
    for (child, toks) in &parsed {
        let n = toks.len();
        for len in MIN_PARENT_TOKENS..n {
            for start in 0..=(n - len) {
                let Some(found) = parents.get(&toks[start..start + len].join("-")) else {
                    continue;
                };
                for parent in found.iter().filter(|p| *p != child) {
                    links.insert(((*child).to_owned(), (*parent).to_owned()));
                }
            }
        }
    }
    links.into_iter().collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn none() -> Vec<(String, String)> {
        Vec::new()
    }

    fn concept(label: &str) -> (String, String) {
        (slugify(label), label.to_owned())
    }

    fn run(labels: &[&str], two_notes: &[&str]) -> Vec<(String, String)> {
        let concepts: Vec<_> = labels.iter().map(|l| concept(l)).collect();
        let notes = two_notes.iter().map(|l| (slugify(l), 2)).collect();
        similar_links(&concepts, &notes)
    }

    fn pair(c: &str, p: &str) -> (String, String) {
        (slugify(c), slugify(p))
    }

    #[test]
    fn tokens_fold_separators() {
        assert_eq!(
            tokens("Token_Leak  audit/v2").unwrap(),
            ["token", "leak", "audit", "v2"]
        );
        assert_eq!(tokens("-lead-trail-").unwrap(), ["lead", "trail"]);
    }

    #[test]
    fn child_links_to_a_parent_run_anywhere_inside() {
        let got = run(
            &[
                "token-leak-audit",
                "token-leak",
                "stale-pr-triage",
                "pr-triage",
                "design-peer-review",
                "peer-review",
            ],
            &["token-leak", "pr-triage", "peer-review"],
        );
        assert_eq!(
            got,
            vec![
                pair("design-peer-review", "peer-review"),
                pair("stale-pr-triage", "pr-triage"),
                pair("token-leak-audit", "token-leak"),
            ]
        );
    }

    #[test]
    fn a_child_may_have_several_parents() {
        let got = run(&["a-b-c-d", "a-b", "c-d"], &["a-b", "c-d"]);
        assert_eq!(got, vec![pair("a-b-c-d", "a-b"), pair("a-b-c-d", "c-d")]);
    }

    #[test]
    fn single_token_parent_is_excluded() {
        assert_eq!(run(&["token-leak", "token"], &["token"]), none());
    }

    #[test]
    fn one_note_parent_is_excluded() {
        let concepts = vec![concept("token-leak-audit"), concept("token-leak")];
        let notes = HashMap::from([(slugify("token-leak"), 1)]);
        assert_eq!(similar_links(&concepts, &notes), none());
        assert_eq!(similar_links(&concepts, &HashMap::new()), none());
    }

    #[test]
    fn whole_match_is_excluded() {
        // Same tokens under different spellings share a slug, and a run equal to the child is
        // never a link; a longer child still links.
        assert_eq!(run(&["token-leak", "Token Leak"], &["token-leak"]), none());
    }

    #[test]
    fn run_must_be_contiguous() {
        assert_eq!(
            run(&["token-x-leak", "token-leak"], &["token-leak"]),
            none()
        );
    }

    #[test]
    fn hangul_and_empty_slug_are_skipped() {
        assert!(tokens("토큰-leak").is_none());
        assert!(tokens("---").is_none());
        assert_eq!(
            run(&["토큰-유출-감사", "토큰-유출"], &["토큰-유출"]),
            none()
        );
        // A Hangul child under an ASCII parent label is skipped too.
        assert_eq!(
            run(&["token-leak-감사", "token-leak"], &["token-leak"]),
            none()
        );
    }

    #[test]
    fn parent_candidates_need_two_tokens() {
        let concepts = vec![
            concept("token"),
            concept("token-leak"),
            concept("토큰-유출"),
        ];
        assert_eq!(parent_candidates(&concepts), [slugify("token-leak")]);
    }
}
