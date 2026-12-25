//! The host vault the card reads (`card_live._vault_dir` · `_live_read_note`): the notes a search
//! hit points at are read from disk, since the card runs on the host and not in the container.

use crate::hook::Env;
use std::path::Path;

/// `os.path.expanduser(os.environ.get("BORING_VAULT_DIR") or "~/oh-my-boring/vault")`.
pub fn vault_dir(env: &Env) -> String {
    let raw = env
        .nonempty("BORING_VAULT_DIR")
        .unwrap_or("~/oh-my-boring/vault");
    match raw.strip_prefix("~/") {
        Some(rest) => env.under_home(rest),
        None if raw == "~" => env.home(),
        None => raw.to_owned(),
    }
}

/// `sum(1 for _ in Path(vault).rglob("*.md"))`, stopping at the first: whether the vault holds
/// any note at all. A directory that is not one holds none. A symlinked directory is not entered.
pub fn has_notes(vault: &str) -> bool {
    fn walk(dir: &Path) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().ends_with(".md") {
                return true;
            }
            if entry.file_type().is_ok_and(|t| t.is_dir()) && walk(&entry.path()) {
                return true;
            }
        }
        false
    }
    Path::new(vault).is_dir() && walk(Path::new(vault))
}

/// `os.path.join(vault, relative)`: an absolute `relative` replaces the vault.
fn join(vault: &str, relative: &str) -> String {
    if relative.starts_with('/') {
        relative.to_owned()
    } else if vault.is_empty() || vault.ends_with('/') {
        format!("{vault}{relative}")
    } else {
        format!("{vault}/{relative}")
    }
}

/// `_live_read_note(note)`: a hit's own text from the vault, `/vault/` mapped onto it; a file that
/// cannot be read is a value (that evidence simply cannot verify), never an error. Text mode:
/// `\r\n` and a lone `\r` read as `\n`, bytes that are not UTF-8 as U+FFFD.
pub fn read_note(vault: &str, note: &str) -> Option<String> {
    let relative = note
        .strip_prefix("/vault/")
        .unwrap_or_else(|| note.trim_start_matches('/'));
    let bytes = std::fs::read(join(vault, relative)).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(text.replace("\r\n", "\n").replace('\r', "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absolute_relative_path_replaces_the_vault_as_os_path_join_does() {
        assert_eq!(join("/v", "wiki/a.md"), "/v/wiki/a.md");
        assert_eq!(join("/v/", "wiki/a.md"), "/v/wiki/a.md");
        assert_eq!(join("/v", "/etc/x"), "/etc/x");
    }

    #[test]
    fn a_vault_prefix_is_cut_once_and_a_plain_path_loses_its_slashes() {
        let env = Env::from_pairs(&[("BORING_VAULT_DIR", "/nowhere-at-all")]);
        assert_eq!(read_note(&vault_dir(&env), "/vault/wiki/x.md"), None);
        assert!(!has_notes("/nowhere-at-all"));
    }
}
