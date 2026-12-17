//! `drudge hook hermes-card` — the boring-card plugin's entry as a hermes shell hook.
//!
//! hermes runs it on `gateway_platform_event` with `{extra: {platform, event_type, payload}}` on
//! stdin, and waits for it: the call is a synchronous `subprocess.run(capture_output=True)` on the
//! event loop, and a grandchild that still holds the hook's stdout pipe keeps it waiting until its
//! timeout. So this does the least that is safe and leaves. It checks the event is ours (a card
//! button of the owner's, or the comment modal's submission), writes it to a file only the owner
//! can read, starts `drudge card press <file>` with its own process group and every stdio
//! stream pointed at a log file instead of the hook's pipes, and exits 0. The work is the press's.
//!
//! Anything else — another platform, another event, someone else's click, a button that is not a
//! card's — is silence and exit 0 with no process started and no request made. A hook that cannot
//! start the press says so on stderr and still exits 0: the click was acked long ago, and a
//! non-zero exit only makes hermes warn.

use super::{Env, Outcome};
use crate::card::press::flow::state_dir;
use crate::card::press::types::COMMENT_CALLBACK_ID;
use crate::card::py::Py;
use crate::card::wire::decode;
use crate::hook::pyfmt::{J, dumps};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const TAG: &str = "[boring-card hook]";

fn text<'a>(py: &'a Py, key: &str) -> Option<&'a str> {
    match py.get(key) {
        Ok(Some(Py::Str(s))) if !s.is_empty() => Some(s),
        _ => None,
    }
}

/// What the hook decided of one stdin payload.
enum Verdict {
    /// Not ours: say nothing.
    Skip,
    /// Ours: the event to hand over.
    Ours { kind: String, payload: Py },
}

fn judge(stdin: &str, owner: &str) -> Result<Verdict, String> {
    let doc = decode(stdin.as_bytes()).map_err(|_| "stdin is not JSON".to_owned())?;
    let Some(extra) = doc.get("extra").ok().flatten() else {
        return Ok(Verdict::Skip);
    };
    if text(extra, "platform") != Some("slack") {
        return Ok(Verdict::Skip);
    }
    let Some(payload) = extra
        .get("payload")
        .ok()
        .flatten()
        .filter(|p| matches!(p, Py::Dict(_)))
    else {
        return Ok(Verdict::Skip);
    };
    let kind = text(extra, "event_type").unwrap_or_default();
    let ours = match kind {
        "block_action" => text(payload, "action_id").is_some_and(|id| id.starts_with("card:")),
        "view_submission" => text(payload, "callback_id") == Some(COMMENT_CALLBACK_ID),
        _ => false,
    };
    if !ours || text(payload, "user_id") != Some(owner) {
        return Ok(Verdict::Skip);
    }
    Ok(Verdict::Ours {
        kind: kind.to_owned(),
        payload: payload.clone(),
    })
}

fn private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

/// The event as the press reads it, in a file only this user can read.
fn write_event(dir: &Path, kind: &str, payload: &Py) -> std::io::Result<PathBuf> {
    private_dir(dir)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let path = dir.join(format!("{}-{stamp}.json", std::process::id()));
    let body = dumps(
        &J::obj([("event_type", J::str(kind)), ("payload", payload.to_j())]),
        false,
        false,
    );
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(body.as_bytes())?;
    Ok(path)
}

/// Start `drudge card press <file>` apart from this process and do not wait for it.
fn spawn_press(file: &Path, log: &Path) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let sink = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log)?;
    let again = sink.try_clone()?;
    Command::new(exe)
        .args(["card", "press"])
        .arg(file)
        .stdin(Stdio::null())
        .stdout(Stdio::from(sink))
        .stderr(Stdio::from(again))
        .process_group(0)
        .spawn()
        .map(|_child| ())
}

/// Run the hook on one stdin payload.
pub fn run(stdin: &str, env: &Env) -> Outcome {
    let mut out = Outcome::default();
    let Some(owner) = env.nonempty("SECRETARY_OWNER_ID") else {
        out.warn(&format!(
            "{TAG} SECRETARY_OWNER_ID is not set — refusing every press; without an owner check no press is trustworthy"
        ));
        return out;
    };
    let (kind, payload) = match judge(stdin, owner) {
        Ok(Verdict::Ours { kind, payload }) => (kind, payload),
        Ok(Verdict::Skip) => return out,
        Err(why) => {
            out.warn(&format!("{TAG} {why}"));
            return out;
        }
    };
    let state = state_dir(env);
    let started = write_event(&state.join("events"), &kind, &payload)
        .map_err(|e| format!("cannot write the event — {e}"))
        .and_then(|file| {
            spawn_press(&file, &state.join("press.log")).map_err(|e| {
                let _ = std::fs::remove_file(&file);
                format!("cannot start the press — {e}")
            })
        });
    if let Err(why) = started {
        out.warn(&format!("{TAG} {why}"));
    }
    out
}
