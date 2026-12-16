//! `boring.json` as the card reads it (`ohmyboring.config`): the note language and the links the
//! card draws beside a note id.
//!
//! Python reads the file again on every question and says what is wrong with it each time, so a
//! corrupt config is announced once for the language and once more for the links: the same here.

use super::Stop;
use super::py::{Exc, Py};
use super::pyjson::{JsonError, loads};
use crate::hook::pyfmt::{strip, utf8_error_text};
use crate::hook::{Env, Outcome};
use crate::verdict_window::py_repr;

/// One configured link beside a note id.
#[derive(Debug, Clone, PartialEq)]
pub enum NoteLink {
    Obsidian { vault: String, folder: String },
    File { folder: String, editor: String },
}

/// `boring_config.load()`: the document, or an empty one — with a line on stderr — when the file
/// cannot be read or is not JSON.
fn load(env: &Env, out: &mut Outcome) -> Result<Py, Stop> {
    let empty = || Py::Dict(Vec::new());
    let Some(path) = crate::hook::repo_table::discover_config(env) else {
        return Ok(empty());
    };
    let shown = path.display();
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            out.warn(&format!(
                "[boring_config] cannot read {shown}: {e} — using empty policy"
            ));
            return Ok(empty());
        }
    };
    let text =
        std::str::from_utf8(&bytes).map_err(|e| Stop::Refused(utf8_error_text(&bytes, &e)))?;
    match loads(text) {
        Ok(doc) => Ok(doc),
        Err(JsonError::Decode { line, column, .. }) => {
            out.warn(&format!(
                "[boring_config] {shown} is not valid JSON ({line}:{column}) — using empty policy"
            ));
            Ok(empty())
        }
        Err(JsonError::Unsupported(what)) => Err(Stop::Crashed(format!("unsupported: {what}"))),
    }
}

/// `boring_config.note_lang()` folded by `resolve_lang`: ko / ja / en stay, anything else reads as
/// English. A config that is wrong says so on stderr and reads as empty.
pub fn note_lang(env: &Env, out: &mut Outcome) -> Result<String, Stop> {
    let doc = load(env, out)?;
    let Some(raw) = doc.get_truthy("note_lang").map_err(Exc::crash)? else {
        return Ok("en".to_owned());
    };
    match raw.as_str() {
        Some(lang @ ("ko" | "ja" | "en")) => Ok(lang.to_owned()),
        Some("auto") => Ok("en".to_owned()),
        _ => {
            out.warn(&format!(
                "[boring_config] note_lang {} is not one of en/ko/ja/auto — using auto",
                raw.repr()
            ));
            Ok("en".to_owned())
        }
    }
}

/// `_text(raw, key)`: a string field, stripped; anything else is empty.
fn text(raw: &Py, key: &str) -> Result<String, Exc> {
    Ok(raw
        .get(key)?
        .and_then(Py::as_str)
        .map(|s| strip(s).to_owned())
        .unwrap_or_default())
}

/// `_EDITOR_SCHEME`: a lowercase letter, then letters, digits and `+.-`.
fn is_scheme(editor: &str) -> bool {
    let mut chars = editor.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "+.-".contains(c))
}

/// `_note_link(kind, raw)`: one configured link, or the reason it cannot be one.
fn note_link(kind: &str, raw: &Py) -> Result<Result<NoteLink, String>, Exc> {
    if !matches!(raw, Py::Dict(_)) {
        return Ok(Err(format!("{kind} must be an object")));
    }
    let folder = text(raw, "folder")?;
    let editor = text(raw, "editor")?;
    let vault = text(raw, "vault")?;
    Ok(match kind {
        "obsidian" if !vault.is_empty() => Ok(NoteLink::Obsidian {
            vault,
            folder: folder.trim_matches('/').to_owned(),
        }),
        "obsidian" => Err("obsidian needs a vault name".to_owned()),
        "file"
            if folder.starts_with('/')
                && is_scheme(if editor.is_empty() { "vscode" } else { &editor }) =>
        {
            Ok(NoteLink::File {
                folder: folder.trim_end_matches('/').to_owned(),
                editor: if editor.is_empty() {
                    "vscode".to_owned()
                } else {
                    editor
                },
            })
        }
        "file" => Err(
            "file needs an absolute folder (no ~) and an editor scheme like vscode, cursor or zed"
                .to_owned(),
        ),
        _ => Err(format!("unknown link kind {}", py_repr(kind))),
    })
}

/// `boring_config.note_links()`: the links in the file's order. Nothing configured, no links; an
/// entry that cannot be a link is left out with one line on stderr naming why.
pub fn note_links(env: &Env, out: &mut Outcome) -> Result<Vec<NoteLink>, Stop> {
    let doc = load(env, out)?;
    let card = doc.get("card").map_err(Exc::crash)?;
    let Some(card) = card.filter(|c| !matches!(c, Py::None)) else {
        return Ok(Vec::new());
    };
    if !matches!(card, Py::Dict(_)) {
        out.warn("[boring_config] card must be an object — no note links");
        return Ok(Vec::new());
    }
    let links = card.get("note_links").map_err(Exc::crash)?;
    let Some(links) = links.filter(|l| !matches!(l, Py::None)) else {
        return Ok(Vec::new());
    };
    let Py::Dict(entries) = links else {
        out.warn("[boring_config] card.note_links must be an object — no note links");
        return Ok(Vec::new());
    };
    let mut parsed = Vec::new();
    for (kind, raw) in entries {
        parsed.push((kind, note_link(kind, raw).map_err(Exc::crash)?));
    }
    let mut kept = Vec::new();
    for (kind, link) in parsed {
        match link {
            Ok(link) => kept.push(link),
            Err(why) => {
                out.warn(&format!(
                    "[boring_config] card.note_links.{kind} ignored: {why}"
                ));
            }
        }
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_editor_scheme_is_lowercase_and_starts_with_a_letter() {
        assert!(is_scheme("vscode"));
        assert!(is_scheme("a+b.c-1"));
        assert!(!is_scheme(""));
        assert!(!is_scheme("1ab"));
        assert!(!is_scheme("Code"));
    }

    #[test]
    fn a_link_that_is_not_an_object_says_so_before_anything_else() {
        let raw = Py::str("x");
        assert_eq!(
            note_link("whatever", &raw).ok(),
            Some(Err("whatever must be an object".to_owned()))
        );
    }
}
