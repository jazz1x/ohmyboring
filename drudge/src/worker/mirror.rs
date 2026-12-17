//! Where the worker looks for things. In the hermes container the host's home is mounted at
//! `/host`, but `boring.json` paths expand to the container's own home (`/root`); the worker
//! rewrites them to the mirror, and keeps its markers where the host's hooks keep theirs.

use crate::hook::collect_claude;
use crate::hook::{Crash, Env};

/// Where the markers, the queue and the repo table live inside the container.
const CONTAINER_MARK_DIR: &str = "/host/.cache/boring-distill";

/// The environment the worker reads and writes its markers through (`markers.set_mark_dir`, which
/// Python calls only inside the container).
#[must_use]
pub fn view_of(env: &Env) -> Env {
    if env.in_container() {
        env.with_mark_dir(CONTAINER_MARK_DIR)
    } else {
        env.clone()
    }
}

/// `_source_dirs()`'s rewrite: a path under the home becomes the same path under `/host`, the home
/// itself becomes `/host`, anything else stays.
#[must_use]
pub fn mirrored(home: &str, dir: &str) -> String {
    if let Some(rest) = dir.strip_prefix(&format!("{home}/")) {
        return format!("/host/{rest}");
    }
    if dir == home {
        return "/host".to_owned();
    }
    dir.to_owned()
}

/// `_source_dirs()` — the session folders of every enabled `session-end` agent, `~/.claude/projects`
/// when `boring.json` names none, and inside the container the paths of the `/host` mirror.
pub fn source_dirs(env: &Env, stderr: &mut String) -> Result<Vec<String>, Crash> {
    let mut dirs = collect_claude::source_dirs(env, stderr)?;
    if dirs.is_empty() {
        dirs.push(env.under_home(".claude/projects"));
    }
    if !env.in_container() {
        return Ok(dirs);
    }
    let home = env.home();
    Ok(dirs.iter().map(|d| mirrored(&home, d)).collect())
}

/// `_agent_for_dir` — the agent id a session folder says by its path. A session file carries no
/// label of its own; anything not recognised is `claude-code`, the queue's historical source.
#[must_use]
pub fn agent_for_dir(source_dir: &str) -> &'static str {
    let d = source_dir.replace('\\', "/").to_lowercase();
    if d.contains(".claude/") {
        "claude-code"
    } else if d.contains(".codex/") {
        "codex"
    } else {
        "claude-code"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_under_the_home_moves_to_the_host_mirror() {
        assert_eq!(
            mirrored("/root", "/root/.claude/projects"),
            "/host/.claude/projects"
        );
        assert_eq!(mirrored("/root", "/root"), "/host");
        // `/root` is not a parent of `/rootfs`.
        assert_eq!(mirrored("/root", "/rootfs/x"), "/rootfs/x");
        assert_eq!(mirrored("/root", "/data/sessions"), "/data/sessions");
    }

    #[test]
    fn the_agent_comes_from_the_folder_name() {
        assert_eq!(agent_for_dir("/h/.claude/projects"), "claude-code");
        assert_eq!(agent_for_dir("/h/.Codex/sessions"), "codex");
        assert_eq!(agent_for_dir("/data/anything"), "claude-code");
        // `.claude/` is looked for first, as Python's table is ordered.
        assert_eq!(agent_for_dir("/h/.codex/.claude/x"), "claude-code");
    }

    #[test]
    fn inside_the_container_the_markers_are_the_hosts() {
        let host = Env::from_pairs(&[("HOME", "/h")]);
        assert!(view_of(&host).mark_dir_override().is_none());
        let container = Env::from_pairs(&[("HOME", "/root"), ("BORING_IN_CONTAINER", "1")]);
        assert_eq!(
            view_of(&container).mark_dir_override(),
            Some(std::path::Path::new("/host/.cache/boring-distill"))
        );
    }
}
