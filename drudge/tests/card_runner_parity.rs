//! `drudge card run` against `agents/hermes/card_runner.py` `run_card()` — same fake card, same
//! one line, same stream, same exit code.
//!
//! Every case builds two temp worlds (a `HERMES_HOME` with the token file, a fake card program),
//! runs the real Python `run_card` (through `tests/fixtures/card_runner_parity/run_card.py`, which
//! swaps one card's program for the fake and changes nothing else) and the Rust subcommand (whose
//! child is the same fake, named through the `test-knobs` flag `--child-arg`), and compares stdout,
//! stderr and the exit code. Cases that pin the answer as well (so two identical failures cannot
//! pass for a harness mistake) say what the line must be.
//!
//! The Python scenes of `agents/hermes/test_card_runner.py` are here as: the concurrent second run
//! (`concurrent_double_run`), the missing token (`token_file_shapes`), and the card root — which has
//! no Rust counterpart: `card_root_is_not_read` pins the difference.
//!
//! Python is `$CARD_RUNNER_PARITY_PYTHON`, else the checkout's `.venv/bin/python`, else `python3`
//! (the runner imports only the standard library). Every run is `env_clear` plus a temp `HOME` and
//! `HERMES_HOME`; nothing reads `~/.hermes`, nothing reaches Slack (the token is a fake string).

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::format_collect
)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TOKEN: &str = "xoxb-parity-fake-token";
const NAME: &str = "morning-card";
const LABEL: &str = "[x]";

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn python() -> String {
    if let Ok(p) = std::env::var("CARD_RUNNER_PARITY_PYTHON") {
        return p;
    }
    let venv = repo().join(".venv/bin/python");
    if venv.exists() {
        return venv.to_string_lossy().into_owned();
    }
    "python3".to_owned()
}

fn harness() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/card_runner_parity/run_card.py")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Python,
    Rust,
}

/// What one run printed and returned.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

#[derive(Clone)]
enum Compare {
    Full,
    /// Python dies with a traceback and Rust with a line: the words differ, the exit code and the
    /// empty stdout do not.
    ExitOnly,
}

#[derive(Clone)]
struct Case {
    name: &'static str,
    label: Option<&'static str>,
    /// Python source of the fake card; `None` runs the real program table (unknown names).
    card: Option<&'static str>,
    /// Bytes of `$HERMES_HOME/.env`; `None` writes no file.
    env_file: Option<Vec<u8>>,
    timeout: Option<&'static str>,
    /// `Some("")` is set-but-empty; `None` is unset (then `HOME/.hermes` is the home).
    hermes_home: HermesHome,
    extra_env: Vec<(&'static str, &'static str)>,
    prep: Option<fn(&World)>,
    compare: Compare,
}

#[derive(Clone, Copy)]
enum HermesHome {
    Set,
    Unset,
    Empty,
}

fn case(card: &'static str) -> Case {
    Case {
        name: NAME,
        label: Some(LABEL),
        card: Some(card),
        env_file: Some(format!("SLACK_BOT_TOKEN={TOKEN}\n").into_bytes()),
        timeout: None,
        hermes_home: HermesHome::Set,
        extra_env: Vec::new(),
        prep: None,
        compare: Compare::Full,
    }
}

struct World {
    root: PathBuf,
    /// Where the card program looks for `.env` and `card-locks`.
    hermes: PathBuf,
    card: PathBuf,
    marker: PathBuf,
}

fn world(tmp: &Path, side: &str, case: &Case) -> World {
    let root = tmp.join(side);
    let home = root.join("home");
    let hermes = match case.hermes_home {
        HermesHome::Set => root.join("hermes"),
        HermesHome::Unset | HermesHome::Empty => home.join(".hermes"),
    };
    std::fs::create_dir_all(&hermes).unwrap();
    let card = root.join("card.py");
    std::fs::write(&card, case.card.unwrap_or("")).unwrap();
    if let Some(bytes) = &case.env_file {
        std::fs::write(hermes.join(".env"), bytes).unwrap();
    }
    let w = World {
        marker: root.join("started"),
        root,
        hermes,
        card,
    };
    if let Some(prep) = case.prep {
        prep(&w);
    }
    w
}

fn command(side: Side, w: &World, case: &Case) -> Command {
    let mut cmd;
    match side {
        Side::Python => {
            cmd = Command::new(python());
            cmd.arg(harness()).arg(case.name).arg(label_of(case));
            if case.card.is_some() {
                cmd.arg(&w.card);
            }
        }
        Side::Rust => {
            cmd = Command::new(env!("CARGO_BIN_EXE_drudge"));
            cmd.args(["card", "run", case.name]);
            if let Some(label) = case.label {
                cmd.args(["--label", label]);
            }
            if case.card.is_some() {
                cmd.arg("--child-arg").arg(python());
                cmd.arg("--child-arg").arg(&w.card);
            }
        }
    }
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", w.root.join("home"))
        .env("PARITY_MARKER", &w.marker)
        .current_dir(&w.root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match case.hermes_home {
        HermesHome::Set => {
            cmd.env("HERMES_HOME", &w.hermes);
        }
        HermesHome::Empty => {
            cmd.env("HERMES_HOME", "");
        }
        HermesHome::Unset => {}
    }
    if let Some(t) = case.timeout {
        cmd.env("DOOR_RUN_CARD_TIMEOUT", t);
    }
    for (k, v) in &case.extra_env {
        cmd.env(k, v);
    }
    cmd
}

/// The label the Python harness is given: the one the entry scripts pass, else a fixed one.
fn label_of(case: &Case) -> String {
    case.label
        .map_or_else(|| format!("[run-{}]", case.name), str::to_owned)
}

fn collect(child: Child, w: &World) -> Run {
    let out = child.wait_with_output().unwrap();
    let norm = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes).replace(w.root.to_string_lossy().as_ref(), "<W>")
    };
    Run {
        code: out.status.code().unwrap_or(-1),
        stdout: norm(&out.stdout),
        stderr: norm(&out.stderr),
    }
}

fn spawn(side: Side, w: &World, case: &Case) -> Child {
    command(side, w, case).spawn().unwrap()
}

fn run_side(side: Side, w: &World, case: &Case) -> Run {
    collect(spawn(side, w, case), w)
}

fn wait_for(path: &Path) {
    let until = Instant::now() + Duration::from_secs(20);
    while !path.exists() {
        assert!(Instant::now() < until, "{} never appeared", path.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Both sides on the same case; returns (python, rust) after the comparison holds.
fn both(case: &Case) -> (Run, Run) {
    let tmp = tempfile::tempdir().unwrap();
    let py = run_side(Side::Python, &world(tmp.path(), "py", case), case);
    let rs = run_side(Side::Rust, &world(tmp.path(), "rs", case), case);
    match case.compare {
        Compare::Full => assert_eq!(rs, py, "rust != python"),
        Compare::ExitOnly => {
            assert_eq!(rs.code, py.code, "exit codes: rust {rs:?} python {py:?}");
            assert_eq!(rs.stdout, py.stdout, "stdout: rust {rs:?} python {py:?}");
        }
    }
    (py, rs)
}

/// `both`, and the line (which stream, which text, which exit) is the one the case says.
fn both_say(case: &Case, code: i32, line: &str) {
    let (py, rs) = both(case);
    let (out, err) = if code == 0 { (line, "") } else { ("", line) };
    for (who, run) in [("python", &py), ("rust", &rs)] {
        assert_eq!(run.code, code, "{who} exit");
        assert_eq!(run.stdout, format!("{}{}", out, nl(out)), "{who} stdout");
        assert_eq!(run.stderr, format!("{}{}", err, nl(err)), "{who} stderr");
    }
}

fn nl(s: &str) -> &'static str {
    if s.is_empty() { "" } else { "\n" }
}

// ───────────────────────────── the fake cards ─────────────────────────────

const OK_TS: &str = "print('[card] posted ts=123.456')\n";
const OK_NO_TS: &str = "print('done, nothing posted')\n";
const EXIT3: &str = "import sys\nprint('partial')\nprint('boom', file=sys.stderr)\nsys.exit(3)\n";
const HANG: &str =
    "import time\nopen(__import__('os').environ['PARITY_MARKER'], 'w').close()\ntime.sleep(20)\n";
const LEAK_FAIL: &str = "import os, sys\nt = os.environ['SLACK_BOT_TOKEN']\nprint('out token=' + t)\nprint('err token=' + t, file=sys.stderr)\nsys.exit(4)\n";
const LEAK_OK: &str = "import os\nprint('token=' + os.environ['SLACK_BOT_TOKEN'] + ' ts=5.5')\n";
/// Prints the token reversed, because the tail would show the real one as `***`.
const SHOW_TOKEN: &str = "import os, sys\nt = os.environ.get('SLACK_BOT_TOKEN')\nprint('tok=%r' % (None if t is None else t[::-1]))\nsys.exit(1)\n";
const MARK_AND_EXIT: &str = "import os\nopen(os.environ['PARITY_MARKER'], 'w').close()\n";
const HOLD: &str = "import os, time\nopen(os.environ['PARITY_MARKER'], 'w').close()\nprint('[card] posted ts=77.5', flush=True)\ntime.sleep(2.5)\n";

fn timeout_case(card: &'static str, secs: &'static str) -> Case {
    let mut c = case(card);
    c.timeout = Some(secs);
    c
}

// ───────────────────────────── one line, one exit ─────────────────────────────

#[test]
fn fast_ok_with_a_posted_ts() {
    both_say(&case(OK_TS), 0, "[x] ok exit=0 posted_ts=123.456");
}

#[test]
fn fast_ok_without_a_ts() {
    both_say(&case(OK_NO_TS), 0, "[x] ok exit=0");
}

#[test]
fn the_default_label_is_run_dash_name() {
    for name in [
        "morning-card",
        "weekly-card",
        "repair-judge",
        "advice-write",
    ] {
        let mut c = case(OK_TS);
        c.name = name;
        c.label = None;
        both_say(&c, 0, &format!("[run-{name}] ok exit=0 posted_ts=123.456"));
    }
}

#[test]
fn the_newest_ts_on_stdout_is_posted_ts() {
    let multi = "print('[card] posted ts=1.5')\nprint('later ts=2.25 and ts=3.125')\nprint('ts=4.0 is last')\nprint('stderr ts=9.9', file=__import__('sys').stderr)\n";
    both_say(&case(multi), 0, "[x] ok exit=0 posted_ts=4.0");
}

#[test]
fn a_ts_only_on_stderr_is_not_posted() {
    let err_only = "import sys\nprint('ts=8.8', file=sys.stderr)\nprint('nothing here')\n";
    both_say(&case(err_only), 0, "[x] ok exit=0");
}

#[test]
fn what_counts_as_a_ts() {
    let shapes = "print('ts=12')\nprint('ts=.5')\nprint('ts=1.')\nprint('ts=4.5.6')\nprint('xts=3.25')\nprint('ts=')\nprint('ts=7.x')\n";
    both_say(&case(shapes), 0, "[x] ok exit=0 posted_ts=3.25");
    let dotted = "print('a ts=4.5.6 b')\n";
    both_say(&case(dotted), 0, "[x] ok exit=0 posted_ts=4.5");
    let wide = "print('ts=0001.000200 ts=١.٢')\n";
    both_say(&case(wide), 0, "[x] ok exit=0 posted_ts=0001.000200");
}

#[test]
fn a_failing_card_says_its_exit_and_its_tail() {
    both_say(&case(EXIT3), 1, "[x] FAILED: exit=3 tail=boom partial");
}

#[test]
fn a_card_with_no_output_has_an_empty_tail() {
    both_say(
        &case("import sys\nsys.exit(5)\n"),
        1,
        "[x] FAILED: exit=5 tail=",
    );
}

#[test]
fn a_card_killed_by_a_signal_has_a_negative_exit() {
    let killed = "import os, signal\nos.kill(os.getpid(), signal.SIGKILL)\n";
    both_say(&case(killed), 1, "[x] FAILED: exit=-9 tail=");
}

#[test]
fn a_card_that_hangs_is_given_up_on() {
    both_say(
        &timeout_case(HANG, "1"),
        1,
        "[x] FAILED: timeout after 1s tail=",
    );
}

#[test]
fn the_timeout_is_worded_as_python_rounds_it() {
    for (secs, said) in [
        ("1.5", "2"),
        ("0.4", "0"),
        ("0", "0"),
        ("-5", "-5"),
        (" 1 ", "1"),
    ] {
        both_say(
            &timeout_case(HANG, secs),
            1,
            &format!("[x] FAILED: timeout after {said}s tail="),
        );
    }
}

#[test]
fn a_timeout_that_is_not_a_number_ends_the_run() {
    for bad in ["abc", "", "1,5"] {
        let mut c = timeout_case(OK_TS, bad);
        c.compare = Compare::ExitOnly;
        let (py, rs) = both(&c);
        assert_eq!((py.code, rs.code), (1, 1), "{bad:?}");
        assert!(rs.stderr.contains("DOOR_RUN_CARD_TIMEOUT"), "{rs:?}");
    }
}

#[test]
fn a_card_that_leaves_a_pipe_open_holds_the_run_until_the_timeout() {
    let orphan = "import subprocess\nsubprocess.Popen(['sleep', '4'])\nprint('parent done')\n";
    both_say(
        &timeout_case(orphan, "1"),
        1,
        "[x] FAILED: timeout after 1s tail=",
    );
}

#[test]
fn a_card_that_floods_its_pipes_is_not_stuck() {
    let flood = "import sys\nsys.stdout.write('x' * 3_000_000 + '\\n')\nsys.stderr.write('y' * 3_000_000 + '\\n')\nprint('ts=6.5')\n";
    both_say(&case(flood), 0, "[x] ok exit=0 posted_ts=6.5");
}

// ───────────────────────────── the tail and the token ─────────────────────────────

#[test]
fn the_token_is_hidden_in_the_tail() {
    both_say(
        &case(LEAK_FAIL),
        1,
        "[x] FAILED: exit=4 tail=err token=*** out token=***",
    );
}

#[test]
fn an_ok_line_never_carries_the_card_output() {
    both_say(&case(LEAK_OK), 0, "[x] ok exit=0 posted_ts=5.5");
}

fn no_piece_of_the_token(run: &Run) {
    let chars: Vec<char> = TOKEN.chars().collect();
    for part in chars.windows(8) {
        let piece: String = part.iter().collect();
        assert!(
            !run.stdout.contains(&piece) && !run.stderr.contains(&piece),
            "a piece of the token reached the output: {run:?}"
        );
    }
}

/// Rust-only on purpose: card_runner.py masks the tail AFTER cutting it, so a token the
/// 1000-character cut lands inside keeps its second half in the line (and in the cron output and
/// the failure DM). Rust masks both streams before the cut. The Python half is asserted too, so
/// the day Python is fixed this scene says the deviation is gone.
#[test]
fn a_token_straddling_the_thousand_character_cut_leaks_nothing_in_rust() {
    let straddle = "import os, sys\nt = os.environ['SLACK_BOT_TOKEN']\nsys.stdout.write('A' * 40 + t + 'B' * (1000 - 12))\nsys.exit(2)\n";
    let tmp = tempfile::tempdir().unwrap();
    let c = case(straddle);
    let py = run_side(Side::Python, &world(tmp.path(), "py", &c), &c);
    assert!(
        py.stderr.contains(&TOKEN[10..]),
        "python no longer leaks: {py:?}"
    );
    let rs = run_side(Side::Rust, &world(tmp.path(), "rs", &c), &c);
    no_piece_of_the_token(&rs);
    assert_eq!(
        rs.stderr,
        format!("[x] FAILED: exit=2 tail=AAAAAAAAA***{}\n", "B".repeat(188))
    );
}

/// The 1000-character cut lands at every offset inside the token, on stdout and on stderr.
#[test]
fn a_token_cut_at_every_offset_leaks_nothing_in_rust() {
    for stream in ["stdout", "stderr"] {
        for inside in 1..TOKEN.len() {
            // 1030 characters, the cut at 30, the token starting `inside` characters before it
            let card = format!(
                "import os, sys\nt = os.environ['SLACK_BOT_TOKEN']\nsys.{stream}.write('A' * {} + t + 'B' * {})\nsys.exit(2)\n",
                30 - inside,
                1030 - (30 - inside) - TOKEN.len()
            );
            let tmp = tempfile::tempdir().unwrap();
            let c = case(Box::leak(card.into_boxed_str()));
            let rs = run_side(Side::Rust, &world(tmp.path(), "rs", &c), &c);
            assert_eq!(rs.code, 1, "{stream} {inside}: {rs:?}");
            assert!(rs.stderr.contains("tail="), "{stream} {inside}: {rs:?}");
            no_piece_of_the_token(&rs);
        }
    }
}

#[test]
fn a_token_on_the_line_the_tail_drops_or_keeps_is_the_same_on_both_sides() {
    let kept = "import os, sys\nt = os.environ['SLACK_BOT_TOKEN']\nprint('first ' + t)\nfor i in range(4):\n    print('l%d' % i)\nsys.exit(1)\n";
    both_say(
        &case(kept),
        1,
        "[x] FAILED: exit=1 tail=first *** l0 l1 l2 l3",
    );
    let dropped = "import os, sys\nt = os.environ['SLACK_BOT_TOKEN']\nprint('first ' + t)\nfor i in range(5):\n    print('l%d' % i)\nsys.exit(1)\n";
    both_say(&case(dropped), 1, "[x] FAILED: exit=1 tail=l0 l1 l2 l3 l4");
}

#[test]
fn the_tail_is_the_last_five_lines() {
    let nine = "for i in range(1, 10):\n    print('l%d' % i)\nimport sys\nsys.exit(1)\n";
    both_say(&case(nine), 1, "[x] FAILED: exit=1 tail=l5 l6 l7 l8 l9");
}

#[test]
fn the_tail_is_stderr_then_stdout() {
    let mixed = "import sys\nfor i in range(1, 5):\n    print('e%d' % i, file=sys.stderr)\nfor i in range(1, 4):\n    print('o%d' % i)\nsys.exit(1)\n";
    both_say(&case(mixed), 1, "[x] FAILED: exit=1 tail=e3 e4 o1 o2 o3");
}

#[test]
fn the_tail_is_the_last_thousand_characters_and_the_line_shows_two_hundred() {
    let ascii =
        "import sys\nsys.stdout.write(''.join('%04d' % i for i in range(375)))\nsys.exit(1)\n";
    let (py, _) = both(&case(ascii));
    let want: String = (125..175).map(|i| format!("{i:04}")).collect();
    assert_eq!(py.stderr, format!("[x] FAILED: exit=1 tail={want}\n"));
    let korean = "import sys\nsys.stdout.write(''.join('가나다라%03d' % i for i in range(300)))\nsys.exit(1)\n";
    let (py, _) = both(&case(korean));
    assert!(py.stderr.starts_with("[x] FAILED: exit=1 tail="), "{py:?}");
}

#[test]
fn whitespace_and_odd_line_ends_collapse_to_one_line() {
    let odd = "import sys\nsys.stdout.write('a\\tb  c\\r\\nd\\re\\x0bf\\x0cg\\u2028h\\x1ci\\x85j\\u00a0k\\u3000l\\n')\nsys.exit(1)\n";
    both_say(&case(odd), 1, "[x] FAILED: exit=1 tail=f g h i j k l");
    let many = "import sys\nfor i in range(5):\n    print(('%d' % i) * 120)\nsys.exit(1)\n";
    let (py, _) = both(&case(many));
    assert_eq!(
        py.stderr.trim_end().len(),
        "[x] FAILED: exit=1 tail=".len() + 200,
        "{py:?}"
    );
}

#[test]
fn output_that_is_not_utf8_ends_the_run_with_exit_one() {
    let mut c = case("import sys\nsys.stdout.buffer.write(b'caf\\xe9\\n')\n");
    c.compare = Compare::ExitOnly;
    let (py, rs) = both(&c);
    assert_eq!((py.code, rs.code), (1, 1));
}

#[test]
fn the_card_gets_this_environment_and_the_token_from_the_file() {
    let env_card = "import os, sys\nprint('foo=%s tok=%s home=%s' % (os.environ.get('FOO'), os.environ.get('SLACK_BOT_TOKEN'), os.environ.get('HERMES_HOME') is not None))\nsys.exit(1)\n";
    let mut c = case(env_card);
    c.extra_env = vec![("FOO", "bar"), ("SLACK_BOT_TOKEN", "from-the-parent")];
    both_say(&c, 1, "[x] FAILED: exit=1 tail=foo=bar tok=*** home=True");
}

// ───────────────────────────── the token file ─────────────────────────────

fn shape(
    label: &'static str,
    bytes: &[u8],
    token: Option<&'static str>,
) -> (&'static str, Vec<u8>, Option<&'static str>) {
    (label, bytes.to_vec(), token)
}

#[test]
fn token_file_shapes() {
    let shapes = [
        shape("plain", b"SLACK_BOT_TOKEN=abc\n", Some("abc")),
        shape("no final newline", b"SLACK_BOT_TOKEN=abc", Some("abc")),
        shape("export", b"export SLACK_BOT_TOKEN=abc\n", Some("abc")),
        shape("export twice spaced", b"export   SLACK_BOT_TOKEN=abc\n", Some("abc")),
        shape("export with a tab", b"export\tSLACK_BOT_TOKEN=abc\n", None),
        shape("indented export", b"   export SLACK_BOT_TOKEN=abc   \n", Some("abc")),
        shape("spaces around =", b"SLACK_BOT_TOKEN = abc\n", Some("abc")),
        shape("tabs around", b"\tSLACK_BOT_TOKEN =\tabc\t\n", Some("abc")),
        shape("double quotes", b"SLACK_BOT_TOKEN=\"abc\"\n", Some("abc")),
        shape("single quotes", b"SLACK_BOT_TOKEN='abc'\n", Some("abc")),
        shape("mixed quotes", b"SLACK_BOT_TOKEN=\"abc'\n", Some("abc")),
        shape("nested quotes", b"SLACK_BOT_TOKEN='\"abc\"'\n", Some("abc")),
        shape("quoted with spaces", b"SLACK_BOT_TOKEN=\" abc \"\n", Some(" abc ")),
        shape("quote inside", b"SLACK_BOT_TOKEN=ab\"cd\n", Some("ab\"cd")),
        shape("equals inside", b"SLACK_BOT_TOKEN=a=b==c\n", Some("a=b==c")),
        shape("comment line", b"# SLACK_BOT_TOKEN=nope\n", None),
        shape("comment then real", b"# SLACK_BOT_TOKEN=nope\nSLACK_BOT_TOKEN=abc\n", Some("abc")),
        shape("trailing comment is part of the value", b"SLACK_BOT_TOKEN=abc # c\n", Some("abc # c")),
        shape("empty value", b"SLACK_BOT_TOKEN=\n", None),
        shape("blank value", b"SLACK_BOT_TOKEN=    \n", None),
        shape("empty quotes", b"SLACK_BOT_TOKEN=\"\"\n", None),
        shape("only quotes", b"SLACK_BOT_TOKEN='\"'\"\n", None),
        shape("no equals", b"SLACK_BOT_TOKEN\n", None),
        shape("duplicate, first wins", b"SLACK_BOT_TOKEN=one\nSLACK_BOT_TOKEN=two\n", Some("one")),
        shape("duplicate, first empty", b"SLACK_BOT_TOKEN=\nSLACK_BOT_TOKEN=two\n", None),
        shape("other names", b"SLACK_BOT_TOKEN_OLD=x\nNOT_SLACK_BOT_TOKEN=y\nxSLACK_BOT_TOKEN=z\nslack_bot_token=w\n", None),
        shape("other names then real", b"OTHER=1\nSLACK_BOT_TOKEN_OLD=x\nSLACK_BOT_TOKEN=abc\nLATER=2\n", Some("abc")),
        shape("crlf", b"A=1\r\nSLACK_BOT_TOKEN=abc\r\nB=2\r\n", Some("abc")),
        shape("cr only", b"A=1\rSLACK_BOT_TOKEN=abc\rB=2\r", Some("abc")),
        shape("form feed line end", b"A=1\x0cSLACK_BOT_TOKEN=abc\n", Some("abc")),
        shape("bom", b"\xef\xbb\xbfSLACK_BOT_TOKEN=abc\n", None),
        shape("bom on the line before", b"\xef\xbb\xbfA=1\nSLACK_BOT_TOKEN=abc\n", Some("abc")),
        shape("unicode spaces", "\u{3000}SLACK_BOT_TOKEN\u{a0}=\u{3000}abc\u{3000}\n".as_bytes(), Some("abc")),
        shape("separator control chars", b"\x1cSLACK_BOT_TOKEN=abc\x1f\n", Some("abc")),
        shape("korean value", "SLACK_BOT_TOKEN=토큰값\n".as_bytes(), Some("토큰값")),
        shape("empty file", b"", None),
        shape("only blank lines", b"\n\n   \n", None),
    ];
    for (label, bytes, token) in shapes {
        let mut c = case(SHOW_TOKEN);
        c.env_file = Some(bytes);
        let line = token.map_or_else(
            || format!("[x] FAILED: {NAME}: SLACK_BOT_TOKEN 없음 tail="),
            |t| {
                let backwards: String = t.chars().rev().collect();
                let shown = format!("tok={}", py_repr(&backwards));
                let one = shown.split_whitespace().collect::<Vec<_>>().join(" ");
                format!("[x] FAILED: exit=1 tail={one}")
            },
        );
        eprintln!("shape {label:?}");
        let (py, rs) = both(&c);
        assert_eq!(py.stderr, format!("{line}\n"), "python, shape {label:?}");
        assert_eq!(rs.stderr, py.stderr, "rust, shape {label:?}");
    }
}

/// `repr()` of a short string the way the fake card prints it with `%r`.
fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    format!("{quote}{}{quote}", s.replace(quote, &format!("\\{quote}")))
}

#[test]
fn a_missing_token_stops_before_the_card_starts() {
    let line = format!("[x] FAILED: {NAME}: SLACK_BOT_TOKEN 없음 tail=");
    let mut missing = case(MARK_AND_EXIT);
    missing.env_file = None;
    let mut other_only = case(MARK_AND_EXIT);
    other_only.env_file = Some(b"OTHER=1\n".to_vec());
    for c in [missing, other_only] {
        both_say(&c, 1, &line);
        let tmp = tempfile::tempdir().unwrap();
        for side in [Side::Python, Side::Rust] {
            let w = world(tmp.path(), "side", &c);
            let _ = run_side(side, &w, &c);
            assert!(
                !w.marker.exists(),
                "{side:?} started the card without a token"
            );
            std::fs::remove_dir_all(&w.root).unwrap();
        }
    }
}

#[test]
fn an_unreadable_token_file_is_no_token() {
    let line = format!("[x] FAILED: {NAME}: SLACK_BOT_TOKEN 없음 tail=");
    let mut as_dir = case(OK_TS);
    as_dir.env_file = None;
    as_dir.prep = Some(|w| std::fs::create_dir(w.hermes.join(".env")).unwrap());
    both_say(&as_dir, 1, &line);
    // a file with no read permission: the answer depends on who runs the test (root reads it), so
    // the two sides are only required to agree
    let mut no_read = case(SHOW_TOKEN);
    no_read.prep = Some(|w| {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(
            w.hermes.join(".env"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
    });
    both(&no_read);
}

#[test]
fn a_token_file_that_is_not_utf8_ends_the_run() {
    let mut c = case(OK_TS);
    c.env_file = Some(b"SLACK_BOT_TOKEN=caf\xe9\n".to_vec());
    c.compare = Compare::ExitOnly;
    let (py, rs) = both(&c);
    assert_eq!((py.code, rs.code), (1, 1));
}

#[test]
fn the_home_is_hermes_home_else_dot_hermes_under_home() {
    for home in [HermesHome::Unset, HermesHome::Empty] {
        let mut c = case(OK_TS);
        c.hermes_home = home;
        both_say(&c, 0, "[x] ok exit=0 posted_ts=123.456");
    }
}

// ───────────────────────────── names ─────────────────────────────

#[test]
fn an_unknown_card_is_the_404_line() {
    let mut c = case(OK_TS);
    c.name = "nope";
    c.card = None;
    both_say(
        &c,
        1,
        "[x] FAILED: door answered HTTP 404 {\"error\":\"unknown card nope\"}",
    );
}

#[test]
fn an_unknown_name_is_quoted_as_json_and_cut_at_two_hundred() {
    for name in [
        "we\"ird",
        "한글 카드",
        "tab\there",
        "back\\slash",
        "\u{7f}del",
    ] {
        let mut c = case(OK_TS);
        c.name = name;
        c.card = None;
        let (py, rs) = both(&c);
        assert!(py.stderr.contains("HTTP 404"), "{py:?} {rs:?}");
    }
    let mut long = case(OK_TS);
    long.name = Box::leak("a".repeat(300).into_boxed_str());
    long.card = None;
    let (py, _) = both(&long);
    assert_eq!(
        py.stderr.trim_end().len(),
        "[x] FAILED: door answered HTTP 404 ".len() + 200
    );
}

#[test]
fn an_unknown_card_does_not_need_a_token_or_a_lock() {
    let mut c = case(OK_TS);
    c.name = "nope";
    c.card = None;
    c.env_file = None;
    both_say(
        &c,
        1,
        "[x] FAILED: door answered HTTP 404 {\"error\":\"unknown card nope\"}",
    );
}

// ───────────────────────────── the lock ─────────────────────────────

/// n runs of one case started together on one side; their results, sorted.
fn together(side: Side, w: &World, cases: &[Case]) -> Vec<Run> {
    let kids: Vec<Child> = cases.iter().map(|c| spawn(side, w, c)).collect();
    let mut runs: Vec<Run> = kids.into_iter().map(|k| collect(k, w)).collect();
    runs.sort();
    runs
}

#[test]
fn concurrent_double_run() {
    let two = case(HOLD);
    let tmp = tempfile::tempdir().unwrap();
    let py = together(
        Side::Python,
        &world(tmp.path(), "py", &two),
        &[two.clone(), two.clone()],
    );
    let rs = together(
        Side::Rust,
        &world(tmp.path(), "rs", &two),
        &[two.clone(), two.clone()],
    );
    assert_eq!(rs, py);
    let lines: Vec<(&i32, &str, &str)> = rs
        .iter()
        .map(|r| (&r.code, r.stdout.as_str(), r.stderr.as_str()))
        .collect();
    assert_eq!(
        lines,
        [
            (&0, "[x] ok exit=0 posted_ts=77.5\n", ""),
            (
                &1,
                "",
                "[x] FAILED: door answered HTTP 409 {\"error\":\"morning-card already running\"}\n"
            ),
        ]
    );
}

#[test]
fn different_cards_do_not_block_each_other() {
    let mut a = case(HOLD);
    a.name = "morning-card";
    let mut b = case(HOLD);
    b.name = "weekly-card";
    let tmp = tempfile::tempdir().unwrap();
    let py = together(
        Side::Python,
        &world(tmp.path(), "py", &a),
        &[a.clone(), b.clone()],
    );
    let rs = together(
        Side::Rust,
        &world(tmp.path(), "rs", &a),
        &[a.clone(), b.clone()],
    );
    assert_eq!(rs, py);
    assert!(rs.iter().all(|r| r.code == 0), "{rs:?}");
}

/// A Python holder and a Rust runner on one lock directory (and the reverse): the two are one lock,
/// which is what the switch-over day needs.
#[test]
fn the_lock_is_the_same_lock_across_the_two_runners() {
    let line = "[x] FAILED: door answered HTTP 409 {\"error\":\"morning-card already running\"}\n";
    for (holder, runner) in [(Side::Python, Side::Rust), (Side::Rust, Side::Python)] {
        let c = case(HOLD);
        let tmp = tempfile::tempdir().unwrap();
        let w = world(tmp.path(), "w", &c);
        let held = spawn(holder, &w, &c);
        wait_for(&w.marker);
        let turned_away = run_side(runner, &w, &c);
        assert_eq!(
            turned_away.stderr, line,
            "{runner:?} while {holder:?} holds"
        );
        assert_eq!(turned_away.code, 1);
        let held = collect(held, &w);
        assert_eq!(held.stdout, "[x] ok exit=0 posted_ts=77.5\n", "{holder:?}");
    }
}

#[test]
fn the_lock_is_free_again_after_a_run_ends_or_is_killed() {
    let tmp = tempfile::tempdir().unwrap();
    for side in [Side::Python, Side::Rust] {
        let hang = timeout_case(HANG, "1");
        let w = world(
            tmp.path(),
            if side == Side::Python { "py" } else { "rs" },
            &hang,
        );
        let timed_out = run_side(side, &w, &hang);
        assert_eq!(
            timed_out.stderr, "[x] FAILED: timeout after 1s tail=\n",
            "{side:?}"
        );
        std::fs::write(&w.card, OK_TS).unwrap();
        let again = run_side(side, &w, &case(OK_TS));
        assert_eq!(
            again.stdout, "[x] ok exit=0 posted_ts=123.456\n",
            "{side:?}"
        );
    }
}

#[test]
fn the_lock_directory_is_made_when_it_is_missing() {
    let c = case(OK_TS);
    let tmp = tempfile::tempdir().unwrap();
    for (side, dir) in [(Side::Python, "py"), (Side::Rust, "rs")] {
        let w = world(tmp.path(), dir, &c);
        assert!(!w.hermes.join("card-locks").exists());
        let run = run_side(side, &w, &c);
        assert_eq!(run.code, 0, "{run:?}");
        assert!(
            w.hermes
                .join("card-locks")
                .join(format!("{NAME}.lock"))
                .is_file(),
            "{side:?}"
        );
    }
}

#[test]
fn a_lock_that_cannot_be_made_is_a_failure_line_in_pythons_words() {
    let mut blocked_dir = case(MARK_AND_EXIT);
    blocked_dir.prep =
        Some(|w| std::fs::write(w.hermes.join("card-locks"), b"in the way").unwrap());
    both_say(
        &blocked_dir,
        1,
        "[x] FAILED: lock unavailable: [Errno 17] File exists: '<W>/hermes/card-locks' tail=",
    );
}

#[test]
fn a_lock_file_that_is_a_directory_is_a_failure_line() {
    let mut c = case(MARK_AND_EXIT);
    c.prep = Some(|w| {
        std::fs::create_dir_all(w.hermes.join("card-locks").join(format!("{NAME}.lock"))).unwrap();
    });
    both_say(
        &c,
        1,
        "[x] FAILED: lock unavailable: [Errno 21] Is a directory: '<W>/hermes/card-locks/morning-card.lock' tail=",
    );
}

// ───────────────────────────── where Rust is deliberately not Python ─────────────────────────────

#[test]
fn the_card_root_is_not_read_in_rust() {
    // card_runner.py needs $BORING_CARD_ROOT/agents/slack; the card here is the binary itself
    let mut c = case(OK_TS);
    c.extra_env = vec![("BORING_CARD_ROOT", "/nonexistent/card/root")];
    let tmp = tempfile::tempdir().unwrap();
    let py = run_side(Side::Python, &world(tmp.path(), "py", &c), &c);
    assert_eq!(
        py.stderr,
        "[x] FAILED: morning-card: 카드 뿌리 없음: /nonexistent/card/root tail=\n"
    );
    let rs = run_side(Side::Rust, &world(tmp.path(), "rs", &c), &c);
    assert_eq!(rs.stdout, "[x] ok exit=0 posted_ts=123.456\n");
}

#[test]
fn tool_scope_is_not_a_cron_card_in_rust() {
    let mut c = case(OK_TS);
    c.name = "tool-scope";
    c.card = None;
    let tmp = tempfile::tempdir().unwrap();
    let rs = run_side(Side::Rust, &world(tmp.path(), "rs", &c), &c);
    assert_eq!(
        rs.stderr,
        "[x] FAILED: door answered HTTP 404 {\"error\":\"unknown card tool-scope\"}\n"
    );
}

#[test]
fn a_program_that_cannot_start_is_a_spawn_failure_in_pythons_words() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("no-such-program");
    let not_exec = tmp.path().join("not-executable");
    std::fs::write(&not_exec, b"#!/bin/sh\n").unwrap();
    for program in [&missing, &not_exec] {
        let said = Command::new(python())
            .args([
                "-c",
                "import subprocess, sys\ntry:\n    subprocess.run([sys.argv[1]])\nexcept OSError as e:\n    print(e)\n",
            ])
            .arg(program)
            .output()
            .unwrap();
        let python_says = String::from_utf8_lossy(&said.stdout).trim().to_owned();
        assert!(python_says.starts_with("[Errno"), "{python_says}");
        let c = case("");
        let w = world(tmp.path(), "rs", &c);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_drudge"));
        cmd.args(["card", "run", NAME, "--label", LABEL, "--child-arg"])
            .arg(program)
            .env_clear()
            .env("HERMES_HOME", &w.hermes);
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            format!("[x] FAILED: spawn failed: {python_says} tail=\n")
        );
    }
}

#[test]
fn each_card_runs_its_own_drudge_subcommand() {
    // no `--child-arg`: the child is this binary's `card <sub>`, pointed at a door nobody answers.
    // Each subcommand fails in its own words, so the tail says which one ran
    let tmp = tempfile::tempdir().unwrap();
    let hermes = tmp.path().join("hermes");
    std::fs::create_dir_all(&hermes).unwrap();
    std::fs::write(hermes.join(".env"), format!("SLACK_BOT_TOKEN={TOKEN}\n")).unwrap();
    for (name, said) in [
        ("repair-judge", "[repair-judge]"),
        ("advice-write", "[advice-write]"),
        ("weekly-card", "[weekly]"),
        ("morning-card", "[card]"),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_drudge"))
            .args(["card", "run", name])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", tmp.path())
            .env("HERMES_HOME", &hermes)
            .env("BORING_DOOR_URL", "http://127.0.0.1:9")
            .env("BORING_VAULT_DIR", tmp.path().join("vault"))
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{name}: {err}");
        assert!(
            err.starts_with(&format!("[run-{name}] FAILED: exit=")) && err.contains(said),
            "{name}: {err}"
        );
        assert!(!err.contains(TOKEN), "{name} leaked the token: {err}");
    }
}

/// The four `agents/hermes/run-*.sh` entries, run by bash as hermes runs them. Each must end in
/// the literal `exec /usr/local/bin/drudge card run <name>`; the copy run here has that path
/// swapped for a stub that adds the fake card to the test binary, so what is under test is the
/// card name (and with it the default label).
#[test]
fn the_hermes_entry_scripts_call_drudge_card_run_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let card = tmp.path().join("card.py");
    std::fs::write(&card, OK_TS).unwrap();
    let stub = bin.join("drudge");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\nexec '{}' \"$@\" --child-arg '{}' --child-arg '{}'\n",
            env!("CARGO_BIN_EXE_drudge"),
            python(),
            card.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let hermes = tmp.path().join("hermes");
    std::fs::create_dir_all(&hermes).unwrap();
    std::fs::write(hermes.join(".env"), format!("SLACK_BOT_TOKEN={TOKEN}\n")).unwrap();
    for name in [
        "morning-card",
        "weekly-card",
        "repair-judge",
        "advice-write",
    ] {
        let text =
            std::fs::read_to_string(repo().join(format!("agents/hermes/run-{name}.sh"))).unwrap();
        // the container PATH has /opt/data/.local/bin (the ~/.hermes mount) before
        // /usr/local/bin, so the entry names the binary by its absolute path
        let exec = format!("exec /usr/local/bin/drudge card run {name}\n");
        assert!(
            text.lines().last().is_some_and(|l| l == exec.trim_end()),
            "{name}: last line is not `{}`",
            exec.trim_end()
        );
        let script = tmp.path().join(format!("run-{name}.sh"));
        std::fs::write(
            &script,
            text.replace("/usr/local/bin/drudge", &stub.to_string_lossy()),
        )
        .unwrap();
        let out = Command::new("bash")
            .arg(&script)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", tmp.path())
            .env("HERMES_HOME", &hermes)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("[run-{name}] ok exit=0 posted_ts=123.456\n"),
            "{name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(0), "{name}");
    }
}
