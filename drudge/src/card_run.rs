//! `drudge card run <name>` — `agents/hermes/card_runner.py` `run_card()`: the hermes cron entry
//! that runs one card under its lock and timeout, with the Slack token read from
//! `$HERMES_HOME/.env`, and says what happened in one line.
//!
//! Same split as the Python: [`execute`] runs the card and returns an [`Answer`] (effects),
//! [`fold`] turns an answer into the exit code, the stream and the line (decision), and [`run`] is
//! the only caller of both. The line shapes are what `scripts/doctor.sh` (a2e) parses, so they are
//! kept byte for byte, including the `door answered HTTP` wording the retired door route left.
//!
//! The card itself is the same binary's `card <sub>` subcommand, run as a child: the timeout and
//! the tail need a process to kill and to read. Python's card-root check (`agents/slack` must
//! exist) has no object here — the card is this binary — so the check that survives is the one
//! about the thing that is run: the executable must be a file, else `<name>: 카드 뿌리 없음: <path>`.
//!
//! `tests/card_runner_parity.rs` runs both on the same fake cards. Only that test calls this
//! today; the hermes entries (`agents/hermes/run-*.sh`) are delivered separately.

use crate::hook::pyfmt::{
    J, collapse, dumps_compact, head_chars, path_str, rstrip, splitlines, strip, utf8_error_text,
};
use crate::hook::{Crash, Env, Outcome};
use crate::lock_file::open_after_making;
use crate::verdict_window::py_repr;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child as Proc, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// The cards hermes runs on a cron, with the `drudge card <sub>` each one is.
pub const CARDS: [(&str, &str); 4] = [
    ("morning-card", "morning"),
    ("weekly-card", "weekly"),
    ("repair-judge", "repair-judge"),
    ("advice-write", "advice-write"),
];

const TOKEN_NAME: &str = "SLACK_BOT_TOKEN";
/// The token is hidden in both streams before the tail is cut. Python hides it after the cut, so a
/// token the cut lands inside keeps its other half; here no part of it can reach the line.
const MASK: &str = "***";
const DEFAULT_TIMEOUT_S: f64 = 900.0;
const TAIL_LINES: usize = 5;
const TAIL_CHARS: usize = 1000;
const LINE_TAIL_CHARS: usize = 200;
const POLL: Duration = Duration::from_millis(10);

/// What `execute` found: the card's exit, or the reason there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    /// `None` when the card never produced one (timeout, spawn failure, no token, no lock).
    pub exit: Option<i32>,
    pub error: Option<String>,
    pub tail: String,
    pub posted_ts: Option<String>,
}

/// The door's old answer: an HTTP status with `{"error": …}`, or a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Http { status: u16, error: String },
    Ran(Ran),
}

fn failed(error: String) -> Answer {
    Answer::Ran(Ran {
        exit: None,
        error: Some(error),
        tail: String::new(),
        posted_ts: None,
    })
}

/// Where the lock files and the token file are, and how long a card may run.
#[derive(Debug, Clone)]
pub struct Config {
    pub lock_dir: PathBuf,
    pub env_file: PathBuf,
    pub timeout_s: f64,
}

impl Config {
    /// `HERMES_HOME` (else `~/.hermes`) and `DOOR_RUN_CARD_TIMEOUT` (else 900), read where Python
    /// reads them. A timeout that is not a number is what `float()` raising at import is there.
    pub fn from_env(env: &Env) -> Result<Self, Crash> {
        let hermes = env
            .nonempty("HERMES_HOME")
            .map_or_else(|| path_str(&format!("{}/.hermes", env.home())), path_str);
        let timeout_s = match env.get("DOOR_RUN_CARD_TIMEOUT") {
            None => DEFAULT_TIMEOUT_S,
            Some(raw) => match strip(raw).parse::<f64>() {
                Ok(secs) if !secs.is_nan() => secs,
                _ => {
                    return Err(Crash(format!(
                        "DOOR_RUN_CARD_TIMEOUT={raw:?} is not a number"
                    )));
                }
            },
        };
        Ok(Self {
            lock_dir: PathBuf::from(format!("{hermes}/card-locks")),
            env_file: PathBuf::from(format!("{hermes}/.env")),
            timeout_s,
        })
    }
}

/// What is run as the card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Child {
    program: OsString,
    args: Vec<OsString>,
}

impl Child {
    /// This binary's `card <sub>`; a test may name another program instead. The executable must
    /// be a file — a deleted or replaced binary is the one way the thing to run is not there.
    fn resolve(
        name: &str,
        sub: &str,
        exe: io::Result<PathBuf>,
        over: Option<&[String]>,
    ) -> Result<Self, Answer> {
        if let Some([program, args @ ..]) = over {
            return Ok(Self {
                program: program.into(),
                args: args.iter().map(OsString::from).collect(),
            });
        }
        match exe {
            Ok(path) if path.is_file() => Ok(Self {
                program: path.into_os_string(),
                args: vec!["card".into(), sub.into()],
            }),
            Ok(path) => Err(failed(format!(
                "{name}: 카드 뿌리 없음: {}",
                path.display()
            ))),
            Err(e) => Err(failed(format!(
                "{name}: 카드 뿌리 없음: {}",
                py_oserror(&e, None)
            ))),
        }
    }
}

/// `str(OSError)` the way Python words it: `[Errno 2] No such file or directory: '/x'`.
pub(crate) fn py_oserror(e: &io::Error, path: Option<&Path>) -> String {
    let text = e.to_string();
    let Some(errno) = e.raw_os_error() else {
        return text;
    };
    let reason = text
        .rsplit_once(" (os error ")
        .map_or(text.as_str(), |(reason, _)| reason);
    match path {
        Some(p) => format!(
            "[Errno {errno}] {reason}: {}",
            py_repr(&p.to_string_lossy())
        ),
        None => format!("[Errno {errno}] {reason}"),
    }
}

/// The `SLACK_BOT_TOKEN` value of `.env`: lines are stripped, a leading `export ` dropped, split at
/// the first `=`; the first line whose name is exactly the token's decides — an empty value after
/// stripping quotes is no token. A file that cannot be read is no token; one that is not UTF-8
/// ends the run (Python's `read_text` raises on it).
pub fn read_bot_token(env_file: &Path) -> Result<Option<String>, Crash> {
    let Ok(bytes) = fs::read(env_file) else {
        return Ok(None);
    };
    let text = decode(&bytes)?;
    for line in splitlines(text) {
        let line = strip(line);
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if strip(name) == TOKEN_NAME {
            let value = strip(value).trim_matches(['"', '\'']);
            return Ok((!value.is_empty()).then(|| value.to_owned()));
        }
    }
    Ok(None)
}

/// The newest `ts=<digits>.<digits>` on stdout (`re.findall`, last match).
fn posted_ts(stdout: &str) -> Option<String> {
    let bytes = stdout.as_bytes();
    let digits = |from: usize| {
        bytes[from..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count()
    };
    let mut found = None;
    let mut at = 0;
    while let Some(off) = stdout[at..].find("ts=") {
        let start = at + off + 3;
        let whole = digits(start);
        let dot = start + whole;
        if whole > 0 && bytes.get(dot) == Some(&b'.') {
            let frac = digits(dot + 1);
            if frac > 0 {
                let end = dot + 1 + frac;
                found = Some(stdout[start..end].to_owned());
                at = end;
                continue;
            }
        }
        at += off + 1;
    }
    found
}

/// stderr then stdout, each stripped, joined; the last five lines; the last 1000 characters.
fn tail_of(stdout: &str, stderr: &str) -> String {
    let merged = [strip(stderr), strip(stdout)]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let lines = splitlines(&merged);
    let joined = lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n");
    let skip = joined.chars().count().saturating_sub(TAIL_CHARS);
    joined.chars().skip(skip).collect()
}

struct Finished {
    exit: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn deadline_in(timeout_s: f64) -> Instant {
    let now = Instant::now();
    let wait = if timeout_s <= 0.0 {
        Duration::ZERO
    } else {
        Duration::try_from_secs_f64(timeout_s).unwrap_or(Duration::from_hours(876_000))
    };
    now.checked_add(wait)
        .unwrap_or_else(|| now + Duration::from_hours(8_760))
}

fn kill_and_reap(proc: &mut Proc) {
    let _ = proc.kill();
    let _ = proc.wait();
}

/// Run the child to its end or to the deadline. Output is read on two threads so a full pipe
/// never stops the card; the deadline covers the pipes closing too, as `communicate(timeout=)`.
fn run_child(child: &Child, token: &str, timeout_s: f64) -> Result<Finished, String> {
    let program = Path::new(&child.program);
    let mut proc = Command::new(&child.program)
        .args(&child.args)
        .env(TOKEN_NAME, token)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn failed: {}", py_oserror(&e, Some(program))))?;
    let (Some(mut out), Some(mut err)) = (proc.stdout.take(), proc.stderr.take()) else {
        kill_and_reap(&mut proc);
        return Err("spawn failed: no output pipe".to_owned());
    };
    let deadline = deadline_in(timeout_s);
    let (tx, rx) = mpsc::channel::<(bool, io::Result<Vec<u8>>)>();
    let tx_err = tx.clone();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = tx.send((true, out.read_to_end(&mut buf).map(|_| buf)));
    });
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = tx_err.send((false, err.read_to_end(&mut buf).map(|_| buf)));
    });
    let timed_out = |proc: &mut Proc| {
        kill_and_reap(proc);
        Err(format!("timeout after {timeout_s:.0}s"))
    };
    let status = loop {
        match proc.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                kill_and_reap(&mut proc);
                return Err(format!("spawn failed: {}", py_oserror(&e, None)));
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return timed_out(&mut proc);
        }
        thread::sleep(POLL.min(deadline - now));
    };
    let (mut stdout, mut stderr) = (None, None);
    while stdout.is_none() || stderr.is_none() {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok((true, got)) => stdout = Some(got),
            Ok((false, got)) => stderr = Some(got),
            Err(_) => return timed_out(&mut proc),
        }
    }
    let read = |got: Option<io::Result<Vec<u8>>>| match got {
        Some(Ok(bytes)) => Ok(bytes),
        Some(Err(e)) => Err(format!("spawn failed: {}", py_oserror(&e, None))),
        None => Err("spawn failed: output lost".to_owned()),
    };
    Ok(Finished {
        exit: status
            .code()
            .or_else(|| status.signal().map(|signal| -signal)),
        stdout: read(stdout)?,
        stderr: read(stderr)?,
    })
}

fn decode(bytes: &[u8]) -> Result<&str, Crash> {
    std::str::from_utf8(bytes).map_err(|e| Crash(utf8_error_text(bytes, &e)))
}

/// Run one card under its per-card lock. A second concurrent caller is turned away with the
/// door's 409.
pub fn execute(
    name: &str,
    cfg: &Config,
    over: Option<&[String]>,
    exe: io::Result<PathBuf>,
) -> Result<Answer, Crash> {
    let Some((_, sub)) = CARDS.iter().find(|(card, _)| *card == name) else {
        return Ok(Answer::Http {
            status: 404,
            error: format!("unknown card {name}"),
        });
    };
    let child = match Child::resolve(name, sub, exe, over) {
        Ok(child) => child,
        Err(answer) => return Ok(answer),
    };
    let Some(token) = read_bot_token(&cfg.env_file)? else {
        return Ok(failed(format!("{name}: {TOKEN_NAME} 없음")));
    };
    if let Err(e) = fs::create_dir_all(&cfg.lock_dir) {
        return Ok(failed(format!(
            "lock unavailable: {}",
            py_oserror(&e, Some(&cfg.lock_dir))
        )));
    }
    let lock_path = cfg.lock_dir.join(format!("{name}.lock"));
    let handle: File = match open_after_making(&lock_path, OpenOptions::new().append(true)) {
        Ok(handle) => handle,
        Err(e) => {
            return Ok(failed(format!(
                "lock unavailable: {}",
                py_oserror(&e, Some(&lock_path))
            )));
        }
    };
    match handle.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Ok(Answer::Http {
                status: 409,
                error: format!("{name} already running"),
            });
        }
        Err(TryLockError::Error(e)) => {
            return Ok(failed(format!(
                "lock unavailable: {}",
                py_oserror(&e, None)
            )));
        }
    }
    let finished = match run_child(&child, &token, cfg.timeout_s) {
        Ok(finished) => finished,
        Err(error) => return Ok(failed(error)),
    };
    drop(handle);
    let (stdout, stderr) = (decode(&finished.stdout)?, decode(&finished.stderr)?);
    Ok(Answer::Ran(Ran {
        exit: finished.exit,
        error: None,
        tail: tail_of(&stdout.replace(&token, MASK), &stderr.replace(&token, MASK))
            .replace(&token, MASK),
        posted_ts: posted_ts(stdout),
    }))
}

/// Which stream the one line goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// (exit code, stream, line) — the line printed for this answer.
pub fn fold(label: &str, answer: &Answer) -> (i32, Stream, String) {
    match answer {
        Answer::Http { status, error } => {
            let body = dumps_compact(&J::obj([("error", J::str(error.as_str()))]), false);
            let detail = head_chars(&collapse(&body), LINE_TAIL_CHARS);
            let line = format!("{label} FAILED: door answered HTTP {status} {detail}");
            (1, Stream::Stderr, rstrip(&line).to_owned())
        }
        Answer::Ran(ran) if ran.exit == Some(0) => {
            let suffix = ran
                .posted_ts
                .as_deref()
                .map_or_else(String::new, |ts| format!(" posted_ts={ts}"));
            (0, Stream::Stdout, format!("{label} ok exit=0{suffix}"))
        }
        Answer::Ran(ran) => {
            let at = ran.exit.map_or_else(
                || {
                    ran.error
                        .clone()
                        .unwrap_or_else(|| "no exit code".to_owned())
                },
                |code| format!("exit={code}"),
            );
            let tail = head_chars(&collapse(&ran.tail), LINE_TAIL_CHARS);
            (
                1,
                Stream::Stderr,
                format!("{label} FAILED: {at} tail={tail}"),
            )
        }
    }
}

/// Run the card, say one line, return what the cron sees. `label` defaults to `[run-<name>]`;
/// `over` is the test knob that runs another program as the card.
#[must_use]
pub fn run(env: &Env, name: &str, label: Option<&str>, over: Option<&[String]>) -> Outcome {
    let label = label.map_or_else(|| format!("[run-{name}]"), str::to_owned);
    let answer =
        Config::from_env(env).and_then(|cfg| execute(name, &cfg, over, std::env::current_exe()));
    match answer {
        Ok(answer) => {
            let (exit, stream, line) = fold(&label, &answer);
            let line = format!("{line}\n");
            match stream {
                Stream::Stdout => Outcome {
                    stdout: line,
                    stderr: String::new(),
                    exit,
                },
                Stream::Stderr => Outcome {
                    stdout: String::new(),
                    stderr: line,
                    exit,
                },
            }
        }
        Err(crash) => Outcome {
            stdout: String::new(),
            stderr: format!("[drudge-card-run] {crash}\n"),
            exit: 1,
        },
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn ran(exit: Option<i32>, error: Option<&str>, tail: &str, ts: Option<&str>) -> Answer {
        Answer::Ran(Ran {
            exit,
            error: error.map(str::to_owned),
            tail: tail.to_owned(),
            posted_ts: ts.map(str::to_owned),
        })
    }

    #[test]
    fn the_cards_cron_lock_is_opened_again_after_it_is_made() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config {
            lock_dir: tmp.path().join("card-locks"),
            env_file: tmp.path().join(".env"),
            timeout_s: 30.0,
        };
        fs::write(&cfg.env_file, format!("{TOKEN_NAME}=fake\n")).unwrap();
        let _lost = crate::lock_file::LockFileLost::between_the_opens();
        let over = ["true".to_owned()];
        let answer = execute(CARDS[0].0, &cfg, Some(&over), std::env::current_exe()).unwrap();
        assert!(matches!(
            answer,
            Answer::Ran(Ran { error: Some(why), .. }) if why.starts_with("lock unavailable: ")
        ));
    }

    #[test]
    fn fold_says_the_three_lines_doctor_reads() {
        assert_eq!(
            fold("[x]", &ran(Some(0), None, "t", Some("1.5"))),
            (0, Stream::Stdout, "[x] ok exit=0 posted_ts=1.5".to_owned())
        );
        assert_eq!(
            fold("[x]", &ran(Some(0), None, "", None)),
            (0, Stream::Stdout, "[x] ok exit=0".to_owned())
        );
        assert_eq!(
            fold("[x]", &ran(Some(3), None, "a\nb   c", None)),
            (
                1,
                Stream::Stderr,
                "[x] FAILED: exit=3 tail=a b c".to_owned()
            )
        );
        assert_eq!(
            fold("[x]", &ran(None, Some("timeout after 9s"), "", None)).2,
            "[x] FAILED: timeout after 9s tail="
        );
        assert_eq!(
            fold("[x]", &ran(None, None, "", None)).2,
            "[x] FAILED: no exit code tail="
        );
        let http = Answer::Http {
            status: 409,
            error: "morning-card already running".to_owned(),
        };
        assert_eq!(
            fold("[x]", &http).2,
            r#"[x] FAILED: door answered HTTP 409 {"error":"morning-card already running"}"#
        );
    }

    #[test]
    fn the_tail_is_cut_by_lines_then_by_characters() {
        assert_eq!(tail_of("1\n2\n3\n4\n5\n6\n7", ""), "3\n4\n5\n6\n7");
        assert_eq!(tail_of("o", "e"), "e\no");
        assert_eq!(tail_of("  \n", " \n"), "");
        let long = "가".repeat(1500);
        assert_eq!(tail_of(&long, "").chars().count(), 1000);
    }

    #[test]
    fn posted_ts_is_the_last_match() {
        assert_eq!(posted_ts("ts=1.5 ts=2.25"), Some("2.25".to_owned()));
        assert_eq!(posted_ts("ts=4.5.6"), Some("4.5".to_owned()));
        assert_eq!(posted_ts("ts=12 ts=.5 ts=1. ts=x"), None);
        assert_eq!(posted_ts("tts=3.5"), Some("3.5".to_owned()));
        assert_eq!(posted_ts("ts=ts=7.5"), Some("7.5".to_owned()));
        assert_eq!(posted_ts(""), None);
    }

    #[test]
    fn the_timeout_in_the_line_rounds_as_python_does() {
        let said = |s: f64| format!("{s:.0}");
        assert_eq!(
            [said(0.5), said(1.5), said(2.5), said(900.0), said(-0.4)],
            ["0", "2", "2", "900", "-0"]
        );
    }

    #[test]
    fn oserror_is_worded_as_python_words_it() {
        let e = io::Error::from_raw_os_error(2);
        assert_eq!(
            py_oserror(&e, Some(Path::new("/a/b"))),
            "[Errno 2] No such file or directory: '/a/b'"
        );
        assert_eq!(py_oserror(&e, None), "[Errno 2] No such file or directory");
    }

    #[test]
    fn a_missing_executable_is_the_card_root_line() {
        let gone = PathBuf::from("/nonexistent/drudge");
        let Err(Answer::Ran(r)) = Child::resolve("morning-card", "morning", Ok(gone), None) else {
            panic!("a missing executable must not resolve");
        };
        assert_eq!(
            r.error.as_deref(),
            Some("morning-card: 카드 뿌리 없음: /nonexistent/drudge")
        );
        let Err(Answer::Ran(r)) = Child::resolve(
            "morning-card",
            "morning",
            Err(io::Error::from_raw_os_error(2)),
            None,
        ) else {
            panic!("an unknown executable must not resolve");
        };
        assert_eq!(
            r.error.as_deref(),
            Some("morning-card: 카드 뿌리 없음: [Errno 2] No such file or directory")
        );
    }

    #[test]
    fn the_child_is_this_binarys_card_subcommand() {
        let here = std::env::current_exe().unwrap();
        for (name, sub) in CARDS {
            let child = Child::resolve(name, sub, Ok(here.clone()), None).unwrap();
            assert_eq!(child.program, here.as_os_str());
            assert_eq!(child.args, ["card", sub]);
        }
        let swapped = ["/bin/echo".to_owned(), "hi".to_owned()];
        let child = Child::resolve("morning-card", "morning", Ok(here), Some(&swapped)).unwrap();
        assert_eq!(child.args, ["hi"]);
    }

    #[test]
    fn config_reads_hermes_home_and_the_timeout() {
        let env = Env::from_pairs(&[("HERMES_HOME", "/h//x/"), ("DOOR_RUN_CARD_TIMEOUT", " 30 ")]);
        let cfg = Config::from_env(&env).unwrap();
        assert_eq!(cfg.lock_dir, Path::new("/h/x/card-locks"));
        assert_eq!(cfg.env_file, Path::new("/h/x/.env"));
        assert!((cfg.timeout_s - 30.0).abs() < f64::EPSILON);
        let home = Env::from_pairs(&[("HOME", "/u"), ("HERMES_HOME", "")]);
        let cfg = Config::from_env(&home).unwrap();
        assert_eq!(cfg.env_file, Path::new("/u/.hermes/.env"));
        assert!((cfg.timeout_s - 900.0).abs() < f64::EPSILON);
        for bad in ["", "abc", "nan"] {
            let env = Env::from_pairs(&[("DOOR_RUN_CARD_TIMEOUT", bad)]);
            assert!(Config::from_env(&env).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_token_file_is_read_as_the_python_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let read = |text: &str| {
            let path = dir.path().join(".env");
            fs::write(&path, text).unwrap();
            read_bot_token(&path).unwrap()
        };
        assert_eq!(read("export SLACK_BOT_TOKEN = 'abc'\n"), Some("abc".into()));
        assert_eq!(read("SLACK_BOT_TOKEN=\nSLACK_BOT_TOKEN=two\n"), None);
        assert_eq!(
            read("# SLACK_BOT_TOKEN=x\nSLACK_BOT_TOKEN=a=b\n"),
            Some("a=b".into())
        );
        assert_eq!(read_bot_token(&dir.path().join("missing")).unwrap(), None);
        assert_eq!(read_bot_token(dir.path()).unwrap(), None);
    }
}
