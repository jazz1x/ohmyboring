//! `drudge doctor-probe …` against the answers the snippets inside `scripts/doctor.sh` gave.
//!
//! Those snippets were Python heredocs. Each case below was run once through the original
//! heredoc (the text in doctor.sh at 3796b44, the same one b5d1841 carries) on the same files,
//! and what it printed and exited with is the table here. Nothing in this repo runs that Python
//! any more, so this table is the record of what the shell lines were reading.
//!
//! `$W` in a file body, an argument or an expected line is the case's own folder.
//! `DOCTOR_PROBE_KEEP=<dir>` leaves every case's folder and command line there instead of
//! deleting them, which is how the table was made.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

#[derive(Clone)]
struct Case {
    name: &'static str,
    probe: &'static str,
    /// (path under $W, body); a path ending in `/` makes a folder
    files: Vec<(&'static str, &'static str)>,
    /// (path under $W, seconds before the fixed epoch the file's mtime is set to)
    mtimes: Vec<(&'static str, u64)>,
    args: Vec<&'static str>,
    env: Vec<(&'static str, &'static str)>,
    out: &'static str,
    rc: i32,
}

fn case(
    name: &'static str,
    probe: &'static str,
    files: &[(&'static str, &'static str)],
    args: &[&'static str],
) -> Case {
    let (_, rc, out) = ANSWERS
        .iter()
        .find(|(n, ..)| *n == name)
        .copied()
        .unwrap_or((name, -9, "no answer recorded for this case"));
    Case {
        name,
        probe,
        files: files.to_vec(),
        mtimes: Vec::new(),
        args: args.to_vec(),
        env: Vec::new(),
        out,
        rc,
    }
}

/// (case, exit code, stdout): what the original heredoc printed on that case's files.
const ANSWERS: &[(&str, i32, &str)] = &[
    ("card-job-a-job-that-is-not-an-object", 1, ""),
    ("card-job-broken-json", 0, "UNREADABLE\n"),
    ("card-job-folder-not-file", 0, "UNREADABLE\n"),
    ("card-job-found", 0, "abc123\n"),
    ("card-job-id-null", 0, "\n"),
    ("card-job-jobs-null", 1, ""),
    ("card-job-missing-file", 0, "UNREADABLE\n"),
    ("card-job-no-id", 0, "\n"),
    ("card-job-no-jobs-key", 0, ""),
    ("card-job-not-listed", 0, ""),
    ("card-job-numeric-id", 0, "7\n"),
    ("card-job-top-level-list", 0, "UNREADABLE\n"),
    ("cron-absent-record", 0, "ABSENT\n"),
    ("cron-broken-json", 0, "UNREADABLE\tJSONDecodeError\n"),
    ("cron-disabled-job-is-not-counted", 0, "COUNT\t0\t0\n"),
    ("cron-empty-jobs", 0, "COUNT\t0\t0\n"),
    (
        "cron-error-line-cut-at-two-hundred-characters",
        0,
        "FAIL\tnightly\tj1\tError: 가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가 end\nCOUNT\t1\t1\n",
    ),
    (
        "cron-folders-inside-the-output-folder-do-not-count",
        0,
        "COUNT\t1\t0\n",
    ),
    (
        "cron-four-runs-the-oldest-fine-is-outside-the-three",
        0,
        "FAIL\tnightly\tj1\tValueError: boom\nCOUNT\t1\t1\n",
    ),
    (
        "cron-job-not-an-object-dies-after-the-first-fail-line",
        1,
        "FAIL\tn\tj1\tValueError: boom\n",
    ),
    (
        "cron-job-without-a-name-prints-a-question-mark",
        0,
        "FAIL\t?\tj1\tValueError: boom\nCOUNT\t1\t1\n",
    ),
    (
        "cron-jobs-is-a-folder",
        0,
        "UNREADABLE\tIsADirectoryError\n",
    ),
    ("cron-jobs-null-dies", 1, ""),
    (
        "cron-newest-by-mtime-not-by-name",
        0,
        "FAIL\tnightly\tj1\tValueError: boom\nCOUNT\t1\t1\n",
    ),
    (
        "cron-no-error-word-takes-the-first-line",
        0,
        "FAIL\tnightly\tj1\tnothing named here\nCOUNT\t1\t1\n",
    ),
    ("cron-no-jobs-key", 0, "COUNT\t0\t0\n"),
    (
        "cron-no-stderr-at-all",
        0,
        "FAIL\tnightly\tj1\t**Status:** script failed\nCOUNT\t1\t1\n",
    ),
    (
        "cron-numeric-and-missing-ids",
        0,
        "FAIL\tn\t5\tValueError: boom\nCOUNT\t2\t1\n",
    ),
    (
        "cron-output-folder-missing-for-an-enabled-job",
        0,
        "COUNT\t1\t0\n",
    ),
    ("cron-same-mtime-ties-by-path", 0, "COUNT\t1\t1\n"),
    (
        "cron-status-line-with-spaces",
        0,
        "FAIL\tnightly\tj1\tIOError: first\nCOUNT\t1\t1\n",
    ),
    (
        "cron-three-failures",
        0,
        "FAIL\tnightly\tj1\tValueError: boom\nCOUNT\t1\t1\n",
    ),
    ("cron-three-runs-one-fine-newest", 0, "COUNT\t1\t1\n"),
    ("cron-top-level-list", 0, "UNREADABLE\tAttributeError\n"),
    ("cron-truthy-enabled-values", 0, "COUNT\t3\t0\n"),
    (
        "cron-two-failing-jobs-keep-file-order",
        0,
        "FAIL\tsecond-in-name\tj2\tValueError: boom\nFAIL\tfirst-in-name\tj1\tValueError: boom\nCOUNT\t2\t2\n",
    ),
    ("cron-two-runs-are-not-a-verdict", 0, "COUNT\t1\t0\n"),
    ("judge-bad-file-name", 1, ""),
    ("judge-bad-now", 1, ""),
    (
        "judge-month-boundary",
        0,
        "stale=0\nthreshold=2026-11-30T08:05:00+09:00\nrun=2026-11-30T09:00:00+09:00\n",
    ),
    (
        "judge-now-at-the-line-yesterdays-run-is-stale",
        0,
        "stale=1\nthreshold=2026-12-10T08:05:00+09:00\nrun=2026-12-09T23:59:59+09:00\n",
    ),
    (
        "judge-now-before-the-line-run-after-midnight",
        0,
        "stale=0\nthreshold=2026-12-09T08:05:00+09:00\nrun=2026-12-10T00:00:00+09:00\n",
    ),
    (
        "judge-now-before-the-line-run-the-evening-before",
        0,
        "stale=0\nthreshold=2026-12-09T08:05:00+09:00\nrun=2026-12-09T23:00:00+09:00\n",
    ),
    (
        "judge-now-in-another-offset",
        0,
        "stale=1\nthreshold=2026-12-10T08:05:00+00:00\nrun=2026-12-09T08:05:00+09:00\n",
    ),
    (
        "judge-now-one-second-before-the-line-yesterdays-run",
        0,
        "stale=0\nthreshold=2026-12-09T08:05:00+09:00\nrun=2026-12-09T08:05:00+09:00\n",
    ),
    ("judge-now-without-offset", 1, ""),
    (
        "judge-now-zulu",
        0,
        "stale=1\nthreshold=2026-12-10T08:05:00+00:00\nrun=2026-12-09T08:05:00+09:00\n",
    ),
    (
        "judge-ran-at-the-line",
        0,
        "stale=0\nthreshold=2026-12-10T08:05:00+09:00\nrun=2026-12-10T08:05:00+09:00\n",
    ),
    (
        "judge-ran-one-second-before-the-line-same-day",
        0,
        "stale=0\nthreshold=2026-12-10T08:05:00+09:00\nrun=2026-12-10T08:04:59+09:00\n",
    ),
    (
        "judge-two-days-old",
        0,
        "stale=1\nthreshold=2026-12-10T08:05:00+09:00\nrun=2026-12-08T09:00:00+09:00\n",
    ),
    (
        "judge-year-boundary",
        0,
        "stale=0\nthreshold=2025-12-31T08:05:00+09:00\nrun=2025-12-31T09:00:00+09:00\n",
    ),
    (
        "paths-a-path-glued-to-a-word-is-not-one",
        0,
        "MISSING\t/paren/path\nMISSING\t/flag/path\nCOUNT\t2\n",
    ),
    (
        "paths-a-test-on-another-path-guards-nothing",
        0,
        "GUARDED\t/other/b.sh\nMISSING\t/gone/a.sh\nCOUNT\t2\n",
    ),
    ("paths-all-exist", 0, "COUNT\t1\n"),
    ("paths-broken-json", 0, "UNREADABLE\tJSONDecodeError\n"),
    ("paths-command-key-absent", 0, "COUNT\t0\n"),
    ("paths-event-is-a-string", 0, "UNREADABLE\tAttributeError\n"),
    ("paths-event-is-an-empty-object", 0, "COUNT\t0\n"),
    ("paths-events-not-lists", 0, "UNREADABLE\tTypeError\n"),
    (
        "paths-every-kind-in-file-order",
        0,
        "MISSING\t/nonexistent/zzz/a.py\nWORKTREE\t/Users/x/.claude/worktrees/foo/bar.sh\nGUARDED\t$W/missing.sh\nMISSING\t/no/guard/here.sh\nGUARDED\t/nope/direct.sh\nMISSING\t/quoted/path.sh\nMISSING\t/sub/shell.sh\nMISSING\t/not/abs\nMISSING\t/eq/path.sh\nMISSING\t/trail/slash\nMISSING\t/a.b/c-d_e@f+g/h\nCOUNT\t12\n",
    ),
    (
        "paths-folder-not-file",
        0,
        "UNREADABLE\tIsADirectoryError\n",
    ),
    ("paths-group-hooks-null", 0, "UNREADABLE\tTypeError\n"),
    (
        "paths-group-not-an-object",
        0,
        "UNREADABLE\tAttributeError\n",
    ),
    (
        "paths-guarded-by-a-test-on-the-path",
        0,
        "GUARDED\t/gone/a.sh\nCOUNT\t1\n",
    ),
    (
        "paths-guarded-through-a-variable",
        0,
        "GUARDED\t/gone/a.sh\nCOUNT\t1\n",
    ),
    ("paths-hooks-a-list", 0, "UNREADABLE\tAttributeError\n"),
    ("paths-hooks-empty-object", 0, "COUNT\t0\n"),
    ("paths-hooks-null", 0, "COUNT\t0\n"),
    ("paths-missing-file", 0, "UNREADABLE\tFileNotFoundError\n"),
    ("paths-no-hooks-key", 0, "COUNT\t0\n"),
    (
        "paths-null-command-dies-silently",
        1,
        "MISSING\t/gone/a.sh\n",
    ),
    ("paths-number-command-dies", 1, "MISSING\t/gone/a.sh\n"),
    (
        "paths-same-path-twice-counts-once",
        0,
        "MISSING\t/gone/a.sh\nCOUNT\t1\n",
    ),
    (
        "paths-test-flag-must-be-efrxs",
        0,
        "MISSING\t/gone/a.sh\nCOUNT\t1\n",
    ),
    ("paths-top-level-list", 0, "UNREADABLE\tAttributeError\n"),
    (
        "paths-worktree-wins-over-existence",
        0,
        "WORKTREE\t$W/.claude/worktrees/x/run.sh\nCOUNT\t1\n",
    ),
    ("se-broken-json", 2, ""),
    ("se-dict-command-is-skipped", 0, "a distill-session.py\n"),
    ("se-empty-object", 1, ""),
    ("se-first-match-wins", 0, "one distill-session.py\n"),
    ("se-folder-not-file", 2, ""),
    ("se-group-without-hooks-key", 0, "distill-session.py\n"),
    ("se-hooks-null", 1, ""),
    ("se-list-command-is-skipped", 0, "a distill-session.py\n"),
    ("se-missing-file", 2, ""),
    (
        "se-names-script-twice",
        0,
        "a distill-session.py && b distill-session.py\n",
    ),
    ("se-no-session-end", 1, ""),
    (
        "se-normal",
        0,
        "f=$(mktemp); cat > \"$f\"; nohup sh -c 'python3 ~/oh-my-boring/hooks/distill-session.py < \"$0\"' \"$f\" &\n",
    ),
    ("se-null-command-stops-the-search", 1, ""),
    ("se-second-group", 0, "x distill-session.py y\n"),
    ("se-session-end-without-the-script", 1, ""),
    ("se-top-level-list", 1, ""),
    ("ttl-blank-env-is-skipped", 0, "33\n"),
    ("ttl-bool-in-the-file", 1, ""),
    ("ttl-broken-json-reads-as-empty", 0, "1800\n"),
    ("ttl-collect-env-beats-ingest-env", 0, "12\n"),
    ("ttl-collect-not-an-object", 1, ""),
    ("ttl-collect-null", 0, "1800\n"),
    ("ttl-defaults-pending", 0, "1800\n"),
    ("ttl-defaults-retry-follows-pending", 0, "1800\n"),
    ("ttl-env-exponent", 0, "1000\n"),
    ("ttl-env-nan-min-bytes", 1, ""),
    ("ttl-env-nan-pending-retry-has-its-own", 0, "300\n"),
    ("ttl-env-nan-pending", 1, ""),
    ("ttl-env-negative", 1, ""),
    ("ttl-env-not-a-number", 1, ""),
    ("ttl-env-zero-hours-breaks-every-field", 1, ""),
    ("ttl-env-zero-ttl-is-allowed", 0, "0\n"),
    ("ttl-file-pending", 0, "900\n"),
    ("ttl-file-retry-follows-the-file-pending", 0, "900\n"),
    ("ttl-file-retry-own-value", 0, "300\n"),
    ("ttl-fraction-in-the-file", 1, ""),
    ("ttl-ingest-env-over-file", 0, "60\n"),
    ("ttl-null-min-bytes", 1, ""),
    ("ttl-null-min-bytes-env-fills-it", 0, "1800\n"),
    ("ttl-null-pending", 1, ""),
    ("ttl-null-pending-env-fills-it", 0, "600\n"),
    ("ttl-null-pending-retry-follows-it", 1, ""),
    ("ttl-null-pending-retry-has-its-own", 0, "300\n"),
    ("ttl-null-retry-follows-pending", 0, "900\n"),
    ("ttl-null-stable-age-is-fine", 0, "1800\n"),
    ("ttl-null-window-is-fine", 0, "1800\n"),
    ("ttl-retry-env", 0, "7\n"),
    ("ttl-retry-follows-the-env-pending", 0, "60\n"),
    ("ttl-top-level-list", 1, ""),
    ("ttl-unknown-field-only-warns", 0, "1800\n"),
    ("ttl-zero-in-the-file", 1, ""),
    ("ttl-zero-min-bytes-and-stable-age-are-fine", 0, "1800\n"),
    ("ttl-file-nan-in-collect", 1, ""),
    ("ttl-file-infinity-in-collect", 1, ""),
    ("ttl-file-minus-infinity-in-collect", 1, ""),
    ("ttl-file-1e400-in-collect", 1, ""),
    ("ttl-file-nan-in-another-collect-field", 1, ""),
    ("ttl-file-nan-outside-collect-is-fine", 0, "900\n"),
    ("ttl-file-nan-spelled-inside-a-string-is-text", 0, "900\n"),
    ("ttl-env-underscore-between-digits", 0, "1000\n"),
    ("ttl-env-underscore-leading", 1, ""),
    ("ttl-env-underscore-doubled", 1, ""),
    ("ttl-env-underscore-trailing", 1, ""),
    ("ttl-env-padded-with-spaces", 0, "7\n"),
    // Python's `int` has no ceiling and prints 100000000000000000000, 1000000000000000019884624838656
    // and 99999999999999999999 here. A number past 64 bits is not guessed: it reads as unreadable (1).
    ("ttl-env-past-a-64-bit-integer", 1, ""),
    ("ttl-env-a-float-past-a-64-bit-integer", 1, ""),
    ("ttl-file-past-a-64-bit-integer", 1, ""),
];

const S: &str = "$W/settings.json";
const J: &str = "$W/jobs.json";

const SESSION_END: &str = r#"{"hooks":{"UserPromptSubmit":[{"hooks":[{"type":"command","command":"python3 ~/oh-my-boring/hooks/recall.py"}]}],"SessionEnd":[{"hooks":[{"type":"command","command":"f=$(mktemp); cat > \"$f\"; nohup sh -c 'python3 ~/oh-my-boring/hooks/distill-session.py < \"$0\"' \"$f\" &"}]}]}}"#;

fn cases() -> Vec<Case> {
    [
        session_end_cases(),
        ttl_cases(),
        card_cases(),
        cron_cases(),
        path_cases(),
    ]
    .concat()
}

fn session_end_cases() -> Vec<Case> {
    vec![
        // ── (a1b) the SessionEnd command ──
        case(
            "se-normal",
            "session-end-command",
            &[("settings.json", SESSION_END)],
            &[S],
        ),
        case(
            "se-second-group",
            "session-end-command",
            &[(
                "settings.json",
                r#"{"hooks":{"SessionEnd":[{"hooks":[{"command":"echo other"}]},{"hooks":[{"command":"x distill-session.py y"}]}]}}"#,
            )],
            &[S],
        ),
        case(
            "se-names-script-twice",
            "session-end-command",
            &[(
                "settings.json",
                r#"{"hooks":{"SessionEnd":[{"hooks":[{"command":"a distill-session.py && b distill-session.py"}]}]}}"#,
            )],
            &[S],
        ),
        case(
            "se-first-match-wins",
            "session-end-command",
            &[(
                "settings.json",
                r#"{"hooks":{"SessionEnd":[{"hooks":[{"command":"one distill-session.py"},{"command":"two distill-session.py"}]}]}}"#,
            )],
            &[S],
        ),
        case(
            "se-no-session-end",
            "session-end-command",
            &[("settings.json", r#"{"hooks":{"UserPromptSubmit":[]}}"#)],
            &[S],
        ),
        case(
            "se-session-end-without-the-script",
            "session-end-command",
            &[(
                "settings.json",
                r#"{"hooks":{"SessionEnd":[{"hooks":[{"command":"echo hi"}]}]}}"#,
            )],
            &[S],
        ),
        case(
            "se-empty-object",
            "session-end-command",
            &[("settings.json", "{}")],
            &[S],
        ),
        case("se-missing-file", "session-end-command", &[], &[S]),
        case(
            "se-broken-json",
            "session-end-command",
            &[("settings.json", "{oops")],
            &[S],
        ),
        case(
            "se-folder-not-file",
            "session-end-command",
            &[("settings.json/", "")],
            &[S],
        ),
        case(
            "se-top-level-list",
            "session-end-command",
            &[("settings.json", "[1]")],
            &[S],
        ),
        case(
            "se-hooks-null",
            "session-end-command",
            &[("settings.json", r#"{"hooks":null}"#)],
            &[S],
        ),
        case(
            "se-list-command-is-skipped",
            "session-end-command",
            &[(
                "settings.json",
                r#"{"hooks":{"SessionEnd":[{"hooks":[{"command":["x"]},{"command":"a distill-session.py"}]}]}}"#,
            )],
            &[S],
        ),
        case(
            "se-dict-command-is-skipped",
            "session-end-command",
            &[(
                "settings.json",
                r#"{"hooks":{"SessionEnd":[{"hooks":[{"command":{"k":1}},{"command":"a distill-session.py"}]}]}}"#,
            )],
            &[S],
        ),
        case(
            "se-null-command-stops-the-search",
            "session-end-command",
            &[(
                "settings.json",
                r#"{"hooks":{"SessionEnd":[{"hooks":[{"command":null},{"command":"distill-session.py"}]}]}}"#,
            )],
            &[S],
        ),
        case(
            "se-group-without-hooks-key",
            "session-end-command",
            &[(
                "settings.json",
                r#"{"hooks":{"SessionEnd":[{"matcher":"x"},{"hooks":[{"command":"distill-session.py"}]}]}}"#,
            )],
            &[S],
        ),
    ]
}

const CFG: &str = "$W/boring.json";

/// A `collect` block run: boring.json named by BORING_CONFIG, plus env on top.
fn ttl(
    name: &'static str,
    which: &'static str,
    boring: &'static str,
    env: &[(&'static str, &'static str)],
) -> Case {
    Case {
        env: env.to_vec(),
        ..case(name, "collect-ttl", &[("boring.json", boring)], &[which])
    }
}

const BC: (&str, &str) = ("BORING_CONFIG", CFG);

fn ttl_cases() -> Vec<Case> {
    vec![
        // ── (d2b) marker TTLs ──
        ttl("ttl-defaults-pending", "pending", "{}", &[BC]),
        ttl("ttl-defaults-retry-follows-pending", "retry", "{}", &[BC]),
        ttl(
            "ttl-file-pending",
            "pending",
            r#"{"collect":{"pending_ttl_seconds":900}}"#,
            &[BC],
        ),
        ttl(
            "ttl-file-retry-follows-the-file-pending",
            "retry",
            r#"{"collect":{"pending_ttl_seconds":900}}"#,
            &[BC],
        ),
        ttl(
            "ttl-file-retry-own-value",
            "retry",
            r#"{"collect":{"pending_ttl_seconds":900,"retry_ttl_seconds":300}}"#,
            &[BC],
        ),
        ttl(
            "ttl-ingest-env-over-file",
            "pending",
            r#"{"collect":{"pending_ttl_seconds":900}}"#,
            &[BC, ("INGEST_PENDING_TTL", "60")],
        ),
        ttl(
            "ttl-retry-follows-the-env-pending",
            "retry",
            r#"{"collect":{"pending_ttl_seconds":900}}"#,
            &[BC, ("INGEST_PENDING_TTL", "60")],
        ),
        ttl(
            "ttl-collect-env-beats-ingest-env",
            "pending",
            "{}",
            &[
                BC,
                ("COLLECT_PENDING_TTL", "12.7"),
                ("INGEST_PENDING_TTL", "5"),
            ],
        ),
        ttl(
            "ttl-blank-env-is-skipped",
            "pending",
            "{}",
            &[
                BC,
                ("COLLECT_PENDING_TTL", "  "),
                ("INGEST_PENDING_TTL", "33"),
            ],
        ),
        ttl(
            "ttl-retry-env",
            "retry",
            r#"{"collect":{"retry_ttl_seconds":300}}"#,
            &[BC, ("INGEST_RETRY_TTL", "7")],
        ),
        ttl(
            "ttl-zero-in-the-file",
            "pending",
            r#"{"collect":{"pending_ttl_seconds":0}}"#,
            &[BC],
        ),
        ttl(
            "ttl-fraction-in-the-file",
            "pending",
            r#"{"collect":{"pending_ttl_seconds":1.5}}"#,
            &[BC],
        ),
        ttl(
            "ttl-bool-in-the-file",
            "pending",
            r#"{"collect":{"pending_ttl_seconds":true}}"#,
            &[BC],
        ),
        ttl(
            "ttl-collect-not-an-object",
            "pending",
            r#"{"collect":5}"#,
            &[BC],
        ),
        ttl("ttl-collect-null", "pending", r#"{"collect":null}"#, &[BC]),
        // A null field is None in Python: harmless unless `int()` meets it.
        ttl(
            "ttl-null-window-is-fine",
            "pending",
            r#"{"collect":{"window_hours":null}}"#,
            &[BC],
        ),
        ttl(
            "ttl-null-stable-age-is-fine",
            "pending",
            r#"{"collect":{"stable_age_seconds":null}}"#,
            &[BC],
        ),
        ttl(
            "ttl-null-pending",
            "pending",
            r#"{"collect":{"pending_ttl_seconds":null}}"#,
            &[BC],
        ),
        ttl(
            "ttl-null-pending-env-fills-it",
            "pending",
            r#"{"collect":{"pending_ttl_seconds":null}}"#,
            &[BC, ("INGEST_PENDING_TTL", "600")],
        ),
        ttl(
            "ttl-null-retry-follows-pending",
            "retry",
            r#"{"collect":{"retry_ttl_seconds":null,"pending_ttl_seconds":900}}"#,
            &[BC],
        ),
        ttl(
            "ttl-null-pending-retry-follows-it",
            "retry",
            r#"{"collect":{"pending_ttl_seconds":null}}"#,
            &[BC],
        ),
        ttl(
            "ttl-null-pending-retry-has-its-own",
            "retry",
            r#"{"collect":{"pending_ttl_seconds":null,"retry_ttl_seconds":300}}"#,
            &[BC],
        ),
        ttl(
            "ttl-null-min-bytes",
            "pending",
            r#"{"collect":{"min_bytes":null}}"#,
            &[BC],
        ),
        ttl(
            "ttl-null-min-bytes-env-fills-it",
            "pending",
            r#"{"collect":{"min_bytes":null}}"#,
            &[BC, ("COLLECT_MIN_KB", "5")],
        ),
        ttl(
            "ttl-env-nan-min-bytes",
            "pending",
            "{}",
            &[BC, ("COLLECT_MIN_KB", "nan")],
        ),
        ttl(
            "ttl-unknown-field-only-warns",
            "pending",
            r#"{"collect":{"zzz":1}}"#,
            &[BC],
        ),
        ttl("ttl-broken-json-reads-as-empty", "pending", "{oops", &[BC]),
        ttl("ttl-top-level-list", "pending", "[1]", &[BC]),
        ttl(
            "ttl-env-not-a-number",
            "pending",
            "{}",
            &[BC, ("COLLECT_PENDING_TTL", "abc")],
        ),
        ttl(
            "ttl-env-negative",
            "pending",
            "{}",
            &[BC, ("INGEST_PENDING_TTL", "-1")],
        ),
        ttl(
            "ttl-env-zero-hours-breaks-every-field",
            "pending",
            "{}",
            &[BC, ("COLLECT_WINDOW_HOURS", "0")],
        ),
        ttl(
            "ttl-env-zero-ttl-is-allowed",
            "pending",
            "{}",
            &[BC, ("COLLECT_PENDING_TTL", "0")],
        ),
        ttl(
            "ttl-env-nan-pending",
            "pending",
            "{}",
            &[BC, ("COLLECT_PENDING_TTL", "nan")],
        ),
        ttl(
            "ttl-env-nan-pending-retry-has-its-own",
            "retry",
            r#"{"collect":{"retry_ttl_seconds":300}}"#,
            &[BC, ("COLLECT_PENDING_TTL", "nan")],
        ),
        ttl(
            "ttl-env-exponent",
            "retry",
            "{}",
            &[BC, ("COLLECT_RETRY_TTL", "1e3")],
        ),
        ttl(
            "ttl-zero-min-bytes-and-stable-age-are-fine",
            "pending",
            r#"{"collect":{"min_bytes":0,"stable_age_seconds":0}}"#,
            &[BC],
        ),
        // ── a file Python reads and serde does not: not an empty policy ──
        ttl(
            "ttl-file-nan-in-collect",
            "pending",
            r#"{"collect":{"pending_ttl_seconds":NaN}}"#,
            &[BC],
        ),
        ttl(
            "ttl-file-infinity-in-collect",
            "retry",
            r#"{"collect":{"retry_ttl_seconds":Infinity}}"#,
            &[BC],
        ),
        ttl(
            "ttl-file-minus-infinity-in-collect",
            "pending",
            r#"{"collect":{"pending_ttl_seconds":-Infinity}}"#,
            &[BC],
        ),
        ttl(
            "ttl-file-1e400-in-collect",
            "pending",
            r#"{"collect":{"pending_ttl_seconds":1e400}}"#,
            &[BC],
        ),
        ttl(
            "ttl-file-nan-in-another-collect-field",
            "pending",
            r#"{"collect":{"window_hours":NaN}}"#,
            &[BC],
        ),
        ttl(
            "ttl-file-nan-outside-collect-is-fine",
            "pending",
            r#"{"zzz":NaN,"collect":{"pending_ttl_seconds":900}}"#,
            &[BC],
        ),
        ttl(
            "ttl-file-nan-spelled-inside-a-string-is-text",
            "pending",
            r#"{"note":"NaN Infinity 1e400 \" NaN","collect":{"pending_ttl_seconds":900}}"#,
            &[BC],
        ),
        // ── numbers the way Python's `float` and `int` read them ──
        ttl(
            "ttl-env-underscore-between-digits",
            "pending",
            "{}",
            &[BC, ("COLLECT_PENDING_TTL", "1_000")],
        ),
        ttl(
            "ttl-env-underscore-leading",
            "pending",
            "{}",
            &[BC, ("COLLECT_PENDING_TTL", "_1000")],
        ),
        ttl(
            "ttl-env-underscore-doubled",
            "pending",
            "{}",
            &[BC, ("COLLECT_PENDING_TTL", "1__000")],
        ),
        ttl(
            "ttl-env-underscore-trailing",
            "pending",
            "{}",
            &[BC, ("COLLECT_PENDING_TTL", "1000_")],
        ),
        ttl(
            "ttl-env-padded-with-spaces",
            "pending",
            "{}",
            &[BC, ("COLLECT_PENDING_TTL", " 7 ")],
        ),
        ttl(
            "ttl-env-past-a-64-bit-integer",
            "pending",
            "{}",
            &[BC, ("COLLECT_PENDING_TTL", "99999999999999999999")],
        ),
        ttl(
            "ttl-env-a-float-past-a-64-bit-integer",
            "pending",
            "{}",
            &[BC, ("COLLECT_PENDING_TTL", "1e30")],
        ),
        ttl(
            "ttl-file-past-a-64-bit-integer",
            "pending",
            r#"{"collect":{"pending_ttl_seconds":99999999999999999999}}"#,
            &[BC],
        ),
    ]
}

const CARD_JOBS: &str = r#"{"jobs":[{"name":"briefing","id":"b1"},{"name":"morning-card","id":"abc123"},{"name":"morning-card","id":"second"}]}"#;

fn judge(name: &'static str, args: &[&'static str]) -> Case {
    case(name, "card-judge", &[], args)
}

fn card_cases() -> Vec<Case> {
    vec![
        // ── (a2e) the morning card's job id ──
        case(
            "card-job-found",
            "card-job",
            &[("jobs.json", CARD_JOBS)],
            &[J],
        ),
        case(
            "card-job-not-listed",
            "card-job",
            &[("jobs.json", r#"{"jobs":[{"name":"briefing","id":"b1"}]}"#)],
            &[J],
        ),
        case(
            "card-job-no-id",
            "card-job",
            &[("jobs.json", r#"{"jobs":[{"name":"morning-card"}]}"#)],
            &[J],
        ),
        case(
            "card-job-numeric-id",
            "card-job",
            &[("jobs.json", r#"{"jobs":[{"name":"morning-card","id":7}]}"#)],
            &[J],
        ),
        case(
            "card-job-id-null",
            "card-job",
            &[(
                "jobs.json",
                r#"{"jobs":[{"name":"morning-card","id":null}]}"#,
            )],
            &[J],
        ),
        case(
            "card-job-no-jobs-key",
            "card-job",
            &[("jobs.json", "{}")],
            &[J],
        ),
        case(
            "card-job-jobs-null",
            "card-job",
            &[("jobs.json", r#"{"jobs":null}"#)],
            &[J],
        ),
        case(
            "card-job-a-job-that-is-not-an-object",
            "card-job",
            &[(
                "jobs.json",
                r#"{"jobs":["x",{"name":"morning-card","id":"late"}]}"#,
            )],
            &[J],
        ),
        case("card-job-missing-file", "card-job", &[], &[J]),
        case(
            "card-job-broken-json",
            "card-job",
            &[("jobs.json", "{oops")],
            &[J],
        ),
        case(
            "card-job-top-level-list",
            "card-job",
            &[("jobs.json", "[1]")],
            &[J],
        ),
        case(
            "card-job-folder-not-file",
            "card-job",
            &[("jobs.json/", "")],
            &[J],
        ),
        // ── (a2e) the card's date judge: only calendar days are compared, 08:05 is the line ──
        judge(
            "judge-ran-at-the-line",
            &["2026-12-10_08-05-00", "2026-12-10T08:05:00+0900"],
        ),
        judge(
            "judge-ran-one-second-before-the-line-same-day",
            &["2026-12-10_08-04-59", "2026-12-10T08:05:00+0900"],
        ),
        judge(
            "judge-now-one-second-before-the-line-yesterdays-run",
            &["2026-12-09_08-05-00", "2026-12-10T08:04:59+0900"],
        ),
        judge(
            "judge-now-at-the-line-yesterdays-run-is-stale",
            &["2026-12-09_23-59-59", "2026-12-10T08:05:00+0900"],
        ),
        judge(
            "judge-now-before-the-line-run-the-evening-before",
            &["2026-12-09_23-00-00", "2026-12-10T08:04:00+09:00"],
        ),
        judge(
            "judge-now-before-the-line-run-after-midnight",
            &["2026-12-10_00-00-00", "2026-12-10T07:59:00+0900"],
        ),
        judge(
            "judge-two-days-old",
            &["2026-12-08_09-00-00", "2026-12-10T09:00:00+0900"],
        ),
        judge(
            "judge-now-in-another-offset",
            &["2026-12-09_08-05-00", "2026-12-10T08:05:00+0000"],
        ),
        judge(
            "judge-now-zulu",
            &["2026-12-09_08-05-00", "2026-12-10T08:05:00Z"],
        ),
        judge(
            "judge-month-boundary",
            &["2026-11-30_09-00-00", "2026-12-01T08:04:00+0900"],
        ),
        judge(
            "judge-year-boundary",
            &["2025-12-31_09-00-00", "2026-01-01T08:04:00+0900"],
        ),
        judge(
            "judge-bad-file-name",
            &["not-a-time", "2026-12-10T08:05:00+0900"],
        ),
        judge("judge-bad-now", &["2026-12-10_08-05-00", "garbage"]),
        judge(
            "judge-now-without-offset",
            &["2026-12-10_08-05-00", "2026-12-10T08:05:00"],
        ),
    ]
}

const FAILED: &str =
    "# run\n**Status:** script failed\n\nstderr:\n  warn\nTraceback\nValueError: boom\n";

/// Folder `out/<id>/` holding files `1.md`.. with the bodies given; `3` of them make a verdict.
fn cron(
    name: &'static str,
    files: &[(&'static str, &'static str)],
    mtimes: &[(&'static str, u64)],
    _unused: &'static str,
) -> Case {
    Case {
        mtimes: mtimes.to_vec(),
        ..case(name, "cron-failures", files, &[J, "$W/out"])
    }
}

fn cron_cases() -> Vec<Case> {
    const ONE: &str = r#"{"jobs":[{"name":"nightly","id":"j1","enabled":true}]}"#;
    vec![
        // ── (d7b) hermes jobs whose last three runs all died ──
        cron(
            "cron-three-failures",
            &[
                ("jobs.json", ONE),
                ("out/j1/a.md", FAILED),
                ("out/j1/b.md", FAILED),
                ("out/j1/c.md", FAILED),
            ],
            &[
                ("out/j1/a.md", 300),
                ("out/j1/b.md", 200),
                ("out/j1/c.md", 100),
            ],
            ONE,
        ),
        cron(
            "cron-two-runs-are-not-a-verdict",
            &[
                ("jobs.json", ONE),
                ("out/j1/a.md", FAILED),
                ("out/j1/b.md", FAILED),
            ],
            &[],
            ONE,
        ),
        cron(
            "cron-three-runs-one-fine-newest",
            &[
                ("jobs.json", ONE),
                ("out/j1/a.md", FAILED),
                ("out/j1/b.md", FAILED),
                ("out/j1/c.md", "ok\n"),
            ],
            &[
                ("out/j1/a.md", 300),
                ("out/j1/b.md", 200),
                ("out/j1/c.md", 100),
            ],
            ONE,
        ),
        cron(
            "cron-four-runs-the-oldest-fine-is-outside-the-three",
            &[
                ("jobs.json", ONE),
                ("out/j1/a.md", "fine\n"),
                ("out/j1/b.md", FAILED),
                ("out/j1/c.md", FAILED),
                ("out/j1/d.md", FAILED),
            ],
            &[
                ("out/j1/a.md", 900),
                ("out/j1/b.md", 300),
                ("out/j1/c.md", 200),
                ("out/j1/d.md", 100),
            ],
            ONE,
        ),
        cron(
            "cron-newest-by-mtime-not-by-name",
            &[
                ("jobs.json", ONE),
                ("out/j1/z.md", "fine\n"),
                ("out/j1/b.md", FAILED),
                ("out/j1/c.md", FAILED),
                ("out/j1/d.md", FAILED),
            ],
            &[
                ("out/j1/z.md", 900),
                ("out/j1/b.md", 300),
                ("out/j1/c.md", 200),
                ("out/j1/d.md", 100),
            ],
            ONE,
        ),
        cron(
            "cron-same-mtime-ties-by-path",
            &[
                ("jobs.json", ONE),
                ("out/j1/a.md", FAILED),
                ("out/j1/b.md", FAILED),
                ("out/j1/c.md", FAILED),
                ("out/j1/d.md", "fine\n"),
            ],
            &[
                ("out/j1/a.md", 100),
                ("out/j1/b.md", 100),
                ("out/j1/c.md", 100),
                ("out/j1/d.md", 100),
            ],
            ONE,
        ),
        cron(
            "cron-folders-inside-the-output-folder-do-not-count",
            &[
                ("jobs.json", ONE),
                ("out/j1/a.md", FAILED),
                ("out/j1/b.md", FAILED),
                ("out/j1/sub/", ""),
            ],
            &[],
            ONE,
        ),
        cron(
            "cron-status-line-with-spaces",
            &[
                ("jobs.json", ONE),
                ("out/j1/a.md", "**Status:**   script failed\n"),
                ("out/j1/b.md", "x\n**Status:** script failed\n"),
                (
                    "out/j1/c.md",
                    "**Status:**\tscript failed\nstderr:\n\n   \n IOError: first\nException: second\n",
                ),
            ],
            &[
                ("out/j1/a.md", 300),
                ("out/j1/b.md", 200),
                ("out/j1/c.md", 100),
            ],
            ONE,
        ),
        cron(
            "cron-no-error-word-takes-the-first-line",
            &[
                ("jobs.json", ONE),
                ("out/j1/a.md", FAILED),
                ("out/j1/b.md", FAILED),
                (
                    "out/j1/c.md",
                    "**Status:** script failed\nstderr:\n\n  nothing named here \nsecond line\n",
                ),
            ],
            &[
                ("out/j1/a.md", 300),
                ("out/j1/b.md", 200),
                ("out/j1/c.md", 100),
            ],
            ONE,
        ),
        cron(
            "cron-no-stderr-at-all",
            &[
                ("jobs.json", ONE),
                ("out/j1/a.md", FAILED),
                ("out/j1/b.md", FAILED),
                ("out/j1/c.md", "**Status:** script failed"),
            ],
            &[
                ("out/j1/a.md", 300),
                ("out/j1/b.md", 200),
                ("out/j1/c.md", 100),
            ],
            ONE,
        ),
        cron(
            "cron-error-line-cut-at-two-hundred-characters",
            &[
                ("jobs.json", ONE),
                ("out/j1/a.md", FAILED),
                ("out/j1/b.md", FAILED),
                (
                    "out/j1/c.md",
                    "**Status:** script failed\nstderr:\nError: 가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가가 end\n",
                ),
            ],
            &[
                ("out/j1/a.md", 300),
                ("out/j1/b.md", 200),
                ("out/j1/c.md", 100),
            ],
            ONE,
        ),
        cron(
            "cron-disabled-job-is-not-counted",
            &[(
                "jobs.json",
                r#"{"jobs":[{"name":"n","id":"j1","enabled":false},{"name":"m","id":"j2"},{"name":"o","id":"j3","enabled":0}]}"#,
            )],
            &[],
            ONE,
        ),
        cron(
            "cron-truthy-enabled-values",
            &[(
                "jobs.json",
                r#"{"jobs":[{"name":"a","id":"j1","enabled":1},{"name":"b","id":"j2","enabled":"yes"},{"name":"c","id":"j3","enabled":[0]}]}"#,
            )],
            &[],
            ONE,
        ),
        cron(
            "cron-output-folder-missing-for-an-enabled-job",
            &[("jobs.json", ONE)],
            &[],
            ONE,
        ),
        cron(
            "cron-numeric-and-missing-ids",
            &[
                (
                    "jobs.json",
                    r#"{"jobs":[{"name":"n","id":5,"enabled":true},{"name":"m","enabled":true}]}"#,
                ),
                ("out/5/a.md", FAILED),
                ("out/5/b.md", FAILED),
                ("out/5/c.md", FAILED),
            ],
            &[
                ("out/5/a.md", 300),
                ("out/5/b.md", 200),
                ("out/5/c.md", 100),
            ],
            ONE,
        ),
        cron(
            "cron-job-without-a-name-prints-a-question-mark",
            &[
                ("jobs.json", r#"{"jobs":[{"id":"j1","enabled":true}]}"#),
                ("out/j1/a.md", FAILED),
                ("out/j1/b.md", FAILED),
                ("out/j1/c.md", FAILED),
            ],
            &[
                ("out/j1/a.md", 300),
                ("out/j1/b.md", 200),
                ("out/j1/c.md", 100),
            ],
            ONE,
        ),
        cron(
            "cron-two-failing-jobs-keep-file-order",
            &[
                (
                    "jobs.json",
                    r#"{"jobs":[{"name":"second-in-name","id":"j2","enabled":true},{"name":"first-in-name","id":"j1","enabled":true}]}"#,
                ),
                ("out/j1/a.md", FAILED),
                ("out/j1/b.md", FAILED),
                ("out/j1/c.md", FAILED),
                ("out/j2/a.md", FAILED),
                ("out/j2/b.md", FAILED),
                ("out/j2/c.md", FAILED),
            ],
            &[
                ("out/j1/a.md", 3),
                ("out/j1/b.md", 2),
                ("out/j1/c.md", 1),
                ("out/j2/a.md", 3),
                ("out/j2/b.md", 2),
                ("out/j2/c.md", 1),
            ],
            ONE,
        ),
        cron(
            "cron-empty-jobs",
            &[("jobs.json", r#"{"jobs":[]}"#)],
            &[],
            ONE,
        ),
        cron("cron-no-jobs-key", &[("jobs.json", "{}")], &[], ONE),
        cron("cron-absent-record", &[], &[], ONE),
        cron("cron-broken-json", &[("jobs.json", "{oops")], &[], ONE),
        cron("cron-top-level-list", &[("jobs.json", "[]")], &[], ONE),
        cron("cron-jobs-is-a-folder", &[("jobs.json/", "")], &[], ONE),
        cron(
            "cron-jobs-null-dies",
            &[("jobs.json", r#"{"jobs":null}"#)],
            &[],
            ONE,
        ),
        cron(
            "cron-job-not-an-object-dies-after-the-first-fail-line",
            &[
                (
                    "jobs.json",
                    r#"{"jobs":[{"name":"n","id":"j1","enabled":true},5]}"#,
                ),
                ("out/j1/a.md", FAILED),
                ("out/j1/b.md", FAILED),
                ("out/j1/c.md", FAILED),
            ],
            &[
                ("out/j1/a.md", 300),
                ("out/j1/b.md", 200),
                ("out/j1/c.md", 100),
            ],
            ONE,
        ),
    ]
}

const HOOKS: &str = r#"{"hooks":{"B":[{"hooks":[{"command":"python3 /nonexistent/zzz/a.py && /Users/x/.claude/worktrees/foo/bar.sh"}]}],"A":[{"hooks":[{"command":"S=$W/missing.sh; [ -r $S ] && sh $S || true; sh $W/real/exists.sh; /no/guard/here.sh"},{"command":"[ -x /nope/direct.sh ] && /nope/direct.sh; echo \"/quoted/path.sh\" ; $(/sub/shell.sh) a/b/c /not/abs x=/eq/path.sh /trail/slash/ /a.b/c-d_e@f+g/h"},{"command":""}]},{"hooks":[]}],"C":[]}}"#;

fn path_cases() -> Vec<Case> {
    vec![
        // ── (d7c) absolute paths the Claude hook commands name ──
        case(
            "paths-every-kind-in-file-order",
            "hook-paths",
            &[("settings.json", HOOKS), ("real/exists.sh", "")],
            &[S],
        ),
        case(
            "paths-all-exist",
            "hook-paths",
            &[
                (
                    "settings.json",
                    r#"{"hooks":{"A":[{"hooks":[{"command":"sh $W/real/exists.sh"},{"command":"sh $W/real/exists.sh"}]}]}}"#,
                ),
                ("real/exists.sh", ""),
            ],
            &[S],
        ),
        case(
            "paths-same-path-twice-counts-once",
            "hook-paths",
            &[(
                "settings.json",
                r#"{"hooks":{"A":[{"hooks":[{"command":"/gone/a.sh"},{"command":"/gone/a.sh --x"}]}]}}"#,
            )],
            &[S],
        ),
        case(
            "paths-worktree-wins-over-existence",
            "hook-paths",
            &[
                (
                    "settings.json",
                    r#"{"hooks":{"A":[{"hooks":[{"command":"sh $W/.claude/worktrees/x/run.sh"}]}]}}"#,
                ),
                (".claude/worktrees/x/run.sh", ""),
            ],
            &[S],
        ),
        case(
            "paths-guarded-by-a-test-on-the-path",
            "hook-paths",
            &[(
                "settings.json",
                r#"{"hooks":{"A":[{"hooks":[{"command":"[ -r /gone/a.sh ] && sh /gone/a.sh || true"}]}]}}"#,
            )],
            &[S],
        ),
        case(
            "paths-guarded-through-a-variable",
            "hook-paths",
            &[(
                "settings.json",
                r#"{"hooks":{"A":[{"hooks":[{"command":"S=\"/gone/a.sh\"; [[ -f ${S} ]] && sh $S"}]}]}}"#,
            )],
            &[S],
        ),
        case(
            "paths-a-test-on-another-path-guards-nothing",
            "hook-paths",
            &[(
                "settings.json",
                r#"{"hooks":{"A":[{"hooks":[{"command":"[ -r /other/b.sh ] && sh /gone/a.sh"}]}]}}"#,
            )],
            &[S],
        ),
        case(
            "paths-test-flag-must-be-efrxs",
            "hook-paths",
            &[(
                "settings.json",
                r#"{"hooks":{"A":[{"hooks":[{"command":"[ -z /gone/a.sh ] || sh /gone/a.sh"}]}]}}"#,
            )],
            &[S],
        ),
        case(
            "paths-a-path-glued-to-a-word-is-not-one",
            "hook-paths",
            &[(
                "settings.json",
                r#"{"hooks":{"A":[{"hooks":[{"command":"foo/bar/baz x:/colon/path y;/semi/path (/paren/path 'q/single' --p=/flag/path"}]}]}}"#,
            )],
            &[S],
        ),
        case(
            "paths-no-hooks-key",
            "hook-paths",
            &[("settings.json", "{}")],
            &[S],
        ),
        case(
            "paths-hooks-null",
            "hook-paths",
            &[("settings.json", r#"{"hooks":null}"#)],
            &[S],
        ),
        case(
            "paths-hooks-empty-object",
            "hook-paths",
            &[("settings.json", r#"{"hooks":{}}"#)],
            &[S],
        ),
        case(
            "paths-broken-json",
            "hook-paths",
            &[("settings.json", "{oops")],
            &[S],
        ),
        case("paths-missing-file", "hook-paths", &[], &[S]),
        case(
            "paths-folder-not-file",
            "hook-paths",
            &[("settings.json/", "")],
            &[S],
        ),
        case(
            "paths-top-level-list",
            "hook-paths",
            &[("settings.json", "[]")],
            &[S],
        ),
        case(
            "paths-hooks-a-list",
            "hook-paths",
            &[("settings.json", r#"{"hooks":[1]}"#)],
            &[S],
        ),
        case(
            "paths-events-not-lists",
            "hook-paths",
            &[("settings.json", r#"{"hooks":{"A":5}}"#)],
            &[S],
        ),
        case(
            "paths-group-hooks-null",
            "hook-paths",
            &[("settings.json", r#"{"hooks":{"A":[{"hooks":null}]}}"#)],
            &[S],
        ),
        case(
            "paths-group-not-an-object",
            "hook-paths",
            &[("settings.json", r#"{"hooks":{"A":[1]}}"#)],
            &[S],
        ),
        case(
            "paths-event-is-a-string",
            "hook-paths",
            &[("settings.json", r#"{"hooks":{"A":"ab"}}"#)],
            &[S],
        ),
        case(
            "paths-event-is-an-empty-object",
            "hook-paths",
            &[("settings.json", r#"{"hooks":{"A":{}}}"#)],
            &[S],
        ),
        case(
            "paths-command-key-absent",
            "hook-paths",
            &[(
                "settings.json",
                r#"{"hooks":{"A":[{"hooks":[{"nocmd":1}]}]}}"#,
            )],
            &[S],
        ),
        case(
            "paths-null-command-dies-silently",
            "hook-paths",
            &[(
                "settings.json",
                r#"{"hooks":{"A":[{"hooks":[{"command":"/gone/a.sh"},{"command":null}]}]}}"#,
            )],
            &[S],
        ),
        case(
            "paths-number-command-dies",
            "hook-paths",
            &[(
                "settings.json",
                r#"{"hooks":{"A":[{"hooks":[{"command":"/gone/a.sh"},{"command":5}]}]}}"#,
            )],
            &[S],
        ),
    ]
}

fn world_text(text: &str, world: &Path) -> String {
    text.replace("$W", &world.display().to_string())
}

fn materialise(world: &Path, c: &Case) {
    for (rel, body) in &c.files {
        let path = world.join(rel);
        if rel.ends_with('/') {
            std::fs::create_dir_all(&path).unwrap();
            continue;
        }
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, world_text(body, world)).unwrap();
    }
    let epoch = SystemTime::UNIX_EPOCH + Duration::from_hours(500_000);
    for (rel, before) in &c.mtimes {
        let file = std::fs::File::options()
            .write(true)
            .open(world.join(rel))
            .unwrap();
        file.set_modified(epoch - Duration::from_secs(*before))
            .unwrap();
    }
}

#[test]
fn doctor_probes_answer_as_the_snippets_did() {
    let work = tempfile::tempdir().unwrap();
    let keep = std::env::var("DOCTOR_PROBE_KEEP").ok();
    let mut failures = Vec::new();
    let all = cases();
    assert_eq!(
        all.len(),
        ANSWERS.len(),
        "every case has one recorded answer and every answer a case"
    );
    for c in &all {
        let home = keep.as_ref().map_or_else(
            || work.path().join(c.name),
            |dir| Path::new(dir).join(c.name).join("w"),
        );
        let _ = std::fs::remove_dir_all(&home);
        let world = home.canonicalize_or_create();
        materialise(&world, c);
        let args: Vec<String> = c.args.iter().map(|a| world_text(a, &world)).collect();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_drudge"));
        cmd.env_clear()
            .current_dir(&world)
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &world)
            .env("TZ", "Asia/Seoul")
            .arg("doctor-probe")
            .arg(c.probe)
            .args(&args);
        for (k, v) in &c.env {
            cmd.env(k, world_text(v, &world));
        }
        let out = cmd.output().unwrap();
        let stdout =
            String::from_utf8_lossy(&out.stdout).replace(&world.display().to_string(), "$W");
        let code = out.status.code().unwrap_or(-1);
        if let Some(dir) = &keep {
            let slot = Path::new(dir).join(c.name);
            let line = format!(
                "{}\t{}\t{}\n",
                c.probe,
                args.join("\u{1f}"),
                keep_env(c, &world)
            );
            std::fs::write(slot.join("cmd"), line).unwrap();
            std::fs::write(slot.join("rust.out"), format!("{stdout}rc={code}\n")).unwrap();
            continue;
        }
        if stdout != c.out || code != c.rc {
            failures.push(format!(
                "FAIL {}\n  want rc={} {:?}\n  got  rc={code} {stdout:?}",
                c.name, c.rc, c.out
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    println!("PASS doctor-probe table: {} cases", all.len());
}

fn keep_env(c: &Case, world: &Path) -> String {
    c.env
        .iter()
        .map(|(k, v)| format!("{k}={}", world_text(v, world)))
        .collect::<Vec<_>>()
        .join("\u{1f}")
}

trait CanonicalOrCreate {
    fn canonicalize_or_create(self) -> std::path::PathBuf;
}

impl CanonicalOrCreate for std::path::PathBuf {
    fn canonicalize_or_create(self) -> std::path::PathBuf {
        std::fs::create_dir_all(&self).unwrap();
        self.canonicalize().unwrap()
    }
}

// ───────────────────────── C-PORT-S7-2: the verdict probes ─────────────────────────
//
// `duplicate-injections`, `midpoint` and `hook-registrations` against what the Python they replace
// printed. Each case below was run through that Python (`agents/shared/uptake_core.py`,
// `scripts/uptake-verdict.py --midpoint`, `agents/shared/agent_wiring.py --check-registrations`)
// on the same files and, for the midpoint, the same fake engine; `VERDICT_ANSWERS` is what it
// printed. `VERDICT_PROBE_RECORD=1 VERDICT_PROBE_PYTHON=<python> cargo test --test doctor_probe
// verdict_probes -- --nocapture` runs it again and prints the table (and every place the two
// differ), which is how the table was made.
//
// `$W` is the case's folder, `$URL` the fake engine, `@now-N@` a time N seconds before the run.
// An answer's stderr of `*` is a Python traceback: only that it died (rc and empty stdout) is
// compared, the wording of a traceback is not the contract.

use std::io::{Read as _, Write as _};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct V {
    name: String,
    probe: &'static str,
    files: Vec<(String, String)>,
    links: Vec<(String, String)>,
    execs: Vec<String>,
    args: Vec<String>,
    env: Vec<(String, String)>,
    pages: Vec<(String, u16, String)>,
    engine_down: bool,
}

impl V {
    fn new(name: &str, probe: &'static str) -> Self {
        Self {
            name: name.to_owned(),
            probe,
            ..Self::default()
        }
    }
    fn file(mut self, path: &str, body: &str) -> Self {
        self.files.push((path.to_owned(), body.to_owned()));
        self
    }
    fn link(mut self, path: &str, target: &str) -> Self {
        self.links.push((path.to_owned(), target.to_owned()));
        self
    }
    fn exec(mut self, path: &str) -> Self {
        self.execs.push(path.to_owned());
        self
    }
    fn arg(mut self, a: &str) -> Self {
        self.args.push(a.to_owned());
        self
    }
    fn env(mut self, k: &str, v: &str) -> Self {
        self.env.push((k.to_owned(), v.to_owned()));
        self
    }
    fn page(mut self, event: &str, status: u16, body: &str) -> Self {
        self.pages.push((event.to_owned(), status, body.to_owned()));
        self
    }
}

fn verdict_expand(text: &str, world: &Path, url: &str, now: u64) -> String {
    let re = regex::Regex::new(r"@now-([0-9.]+)@").unwrap();
    let text = re.replace_all(text, |c: &regex::Captures| {
        #[allow(clippy::cast_precision_loss)]
        let at = now as f64 - c[1].parse::<f64>().unwrap();
        format!("{at}")
    });
    text.replace("$W", &world.display().to_string())
        .replace("$URL", url)
}

/// One request line per call: the path and query the fake engine saw.
type Seen = Arc<Mutex<Vec<String>>>;

/// A one-thread HTTP server that answers `/events?…&event=<name>` from `pages`.
fn fake_engine(pages: &[(String, u16, String)]) -> (String, Seen) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let (pages, log) = (pages.to_vec(), seen.clone());
    let asked: Arc<Mutex<std::collections::HashMap<String, usize>>> = Arc::default();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut raw = Vec::new();
            let mut buf = [0u8; 1024];
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => raw.extend_from_slice(&buf[..n]),
                }
            }
            let head = String::from_utf8_lossy(&raw).into_owned();
            let target = head
                .lines()
                .next()
                .and_then(|l| l.split(' ').nth(1))
                .unwrap_or("")
                .to_owned();
            log.lock().unwrap().push(target.clone());
            let wanted = target
                .split("event=")
                .nth(1)
                .and_then(|rest| rest.split('&').next())
                .unwrap_or("");
            // The n-th request for an event gets the n-th page registered for it (the last one
            // again after that): a walk over `before_id` reads one page per request.
            let nth = {
                let mut asked = asked.lock().unwrap();
                let n = asked.entry(wanted.to_owned()).or_insert(0usize);
                *n += 1;
                *n - 1
            };
            let of_event: Vec<_> = pages.iter().filter(|(e, ..)| e == wanted).collect();
            let (status, body) = of_event.get(nth).or(of_event.last()).map_or(
                (200, r#"{"entries":[],"maybe_truncated":false}"#.to_owned()),
                |(_, s, b)| (*s, b.clone()),
            );
            let reason = match status {
                200 => "OK",
                500 => "Internal Server Error",
                503 => "Service Unavailable",
                _ => "Status",
            };
            let reply = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    (url, seen)
}

fn verdict_world(v: &V, root: &Path, now: u64, url: &str) -> std::path::PathBuf {
    let world = root.join(&v.name).canonicalize_or_create();
    for (rel, body) in &v.files {
        let path = world.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, verdict_expand(body, &world, url, now)).unwrap();
    }
    for (rel, target) in &v.links {
        let path = world.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(verdict_expand(target, &world, url, now), path).unwrap();
    }
    for rel in &v.execs {
        use std::os::unix::fs::PermissionsExt as _;
        let path = world.join(rel);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    world
}

/// (rc, stdout, stderr) with the case's paths and engine blanked.
fn verdict_normal(
    out: &std::process::Output,
    world: &Path,
    url: &str,
    relative: bool,
) -> (i32, String, String) {
    let blank = |bytes: &[u8]| {
        let text = String::from_utf8_lossy(bytes).replace(&world.display().to_string(), "$W");
        if url.is_empty() {
            text
        } else {
            text.replace(url, "$URL")
        }
    };
    let down =
        regex::Regex::new(r"(?m)^(\[uptake-verdict\] engine unreachable at \S+): .*$").unwrap();
    // `since_hours` grows by one an hour; `oldest_out` of a ledger written as "N seconds ago" is a
    // clock reading. Neither is part of what the table pins.
    let hours = regex::Regex::new(r"since_hours=\d+").unwrap();
    let clock = regex::Regex::new(r"oldest_out=\S+").unwrap();
    let stderr = blank(&out.stderr);
    let stderr = down.replace_all(&stderr, "$1: …").into_owned();
    let stderr = hours.replace_all(&stderr, "since_hours=N").into_owned();
    let stdout = blank(&out.stdout);
    let stdout = if relative {
        clock.replace_all(&stdout, "oldest_out=T").into_owned()
    } else {
        stdout
    };
    (out.status.code().unwrap_or(-1), stdout, stderr)
}

fn verdict_command(v: &V, world: &Path, url: &str, now: u64, python: Option<&str>) -> Command {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut cmd;
    let args: Vec<String> = v
        .args
        .iter()
        .map(|a| verdict_expand(a, world, url, now))
        .collect();
    if let Some(py) = python {
        cmd = Command::new(py);
        match v.probe {
            "duplicate-injections" => {
                cmd.arg(root.join("agents/shared/uptake_core.py"))
                    .arg("--duplicate-injections");
            }
            "midpoint" => {
                cmd.arg(root.join("scripts/uptake-verdict.py"))
                    .arg("--midpoint");
            }
            _ => {
                cmd.arg(root.join("agents/shared/agent_wiring.py"))
                    .arg("--check-registrations")
                    .arg("--boring-home");
            }
        }
    } else {
        cmd = Command::new(env!("CARGO_BIN_EXE_drudge"));
        cmd.arg("doctor-probe").arg(v.probe);
        if v.probe == "hook-registrations" {
            cmd.arg("--boring-home");
        }
        if pinned(v) {
            cmd.arg("--now").arg(PINNED_NOW_RFC3339);
        }
    }
    cmd.args(&args)
        .env_clear()
        .current_dir(world)
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", world)
        .env("TZ", "Asia/Seoul");
    for (k, val) in &v.env {
        cmd.env(k, verdict_expand(val, world, url, now));
    }
    cmd
}

/// 2026-12-21 21:00 KST, the day the answers were recorded, before the window 12-22~12-28. On the
/// wall clock they turned red the day each window opened (12-16, then 12-22).
const PINNED_NOW: u64 = 1_797_854_400;
const PINNED_NOW_RFC3339: &str = "2026-12-21T12:00:00Z";

fn pinned(v: &V) -> bool {
    matches!(v.probe, "duplicate-injections" | "midpoint")
}

fn run_verdict(v: &V, root: &Path, python: Option<&str>) -> (i32, String, String, Seen) {
    let now = if pinned(v) && python.is_none() {
        PINNED_NOW
    } else {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let (url, seen) = if v.engine_down {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        (
            format!("http://{}", l.local_addr().unwrap()),
            Seen::default(),
        )
    } else if v.probe == "midpoint" {
        fake_engine(&v.pages)
    } else {
        (String::new(), Seen::default())
    };
    let world = verdict_world(
        v,
        &root.join(if python.is_some() { "py" } else { "rs" }),
        now,
        &url,
    );
    let mut cmd = verdict_command(v, &world, &url, now, python);
    if v.probe == "midpoint" {
        cmd.env("BORING_URL", &url);
    }
    if python.is_some() && v.probe != "midpoint" && v.probe != "duplicate-injections" {
        cmd.env("BORING_HOME", world.join("boring"));
    }
    let out = cmd.output().unwrap();
    let (rc, stdout, stderr) = verdict_normal(
        &out,
        &world,
        &url,
        v.files.iter().any(|(_, b)| b.contains("@now-")),
    );
    (rc, stdout, stderr, seen)
}

const NOT_YET: (&str, i32, &str, &str) = ("", -9, "no answer recorded for this case", "");

// (case, exit code, stdout, stderr): what the Python printed on that case's files.
include!("doctor_probe_verdict_answers.in");

fn row(ts: &str, sid: &str, words: &str) -> String {
    format!(r#"{{"ts": {ts}, "session_id": "{sid}", "prompt_words": [{words}]}}"#)
}

/// Seconds since the epoch of the window's first midnight (2026-12-22 +09:00) and its last (2026-12-28).
const SINCE: u64 = 1_797_865_200;
const UNTIL: u64 = 1_798_383_600;

fn ledger(rows: &[String]) -> String {
    rows.join("\n") + "\n"
}

fn duplicate_cases() -> Vec<V> {
    let d = |name: &str| V::new(name, "duplicate-injections").arg("$W/ledger.jsonl");
    vec![
        d("dup-empty-ledger").file("ledger.jsonl", ""),
        d("dup-missing-ledger"),
        d("dup-recent-clean").file(
            "ledger.jsonl",
            &ledger(&[
                row("@now-3600@", "s1", r#""a", "b""#),
                row("@now-3500@", "s1", r#""c""#),
            ]),
        ),
        d("dup-recent-double-fire").file(
            "ledger.jsonl",
            &ledger(&[
                row("@now-3600@", "s1", r#""a", "b""#),
                row("@now-3599.5@", "s1", r#""a", "b""#),
                row("@now-90@", "s2", r#""z""#),
            ]),
        ),
        d("dup-recent-exactly-one-second-is-a-repeat").file(
            "ledger.jsonl",
            &ledger(&[
                row("@now-7200@", "s1", r#""a""#),
                row("@now-7199@", "s1", r#""a""#),
            ]),
        ),
        d("dup-recent-just-over-one-second-is-not").file(
            "ledger.jsonl",
            &ledger(&[
                row("@now-7200@", "s1", r#""a""#),
                row("@now-7198.999@", "s1", r#""a""#),
            ]),
        ),
        d("dup-recent-same-words-other-session-is-not").file(
            "ledger.jsonl",
            &ledger(&[
                row("@now-600@", "s1", r#""a""#),
                row("@now-599.9@", "s2", r#""a""#),
            ]),
        ),
        d("dup-recent-no-prompt-words-still-a-key").file(
            "ledger.jsonl",
            &ledger(&[
                r#"{"ts": @now-300@, "session_id": "s1"}"#.to_owned(),
                r#"{"ts": @now-299.8@, "session_id": "s1"}"#.to_owned(),
            ]),
        ),
        d("dup-recent-null-and-empty-session-are-two-keys").file(
            "ledger.jsonl",
            &ledger(&[
                r#"{"ts": @now-300@, "session_id": null, "prompt_words": ["a"]}"#.to_owned(),
                r#"{"ts": @now-299.9@, "session_id": "", "prompt_words": ["a"]}"#.to_owned(),
                r#"{"ts": @now-299.8@, "prompt_words": ["a"]}"#.to_owned(),
            ]),
        ),
        d("dup-recent-an-old-row-is-outside").file(
            "ledger.jsonl",
            &ledger(&[
                // 2026-09-22: older than seven days and before the window on every day to come.
                row("1790000000", "s1", r#""a""#),
                row("1790000000.1", "s1", r#""a""#),
                row("@now-60@", "s9", r#""q""#),
            ]),
        ),
        // The cases that put rows at the fixed verdict window's edges (SINCE/UNTIL) are not in this
        // table: the probe's seven-day "recent" window follows the wall clock, so a row at a fixed
        // date moves in and out of it as days pass (`recent_rows` of those cases flipped on
        // 12-16). They run with an injected `now` in `window_edges_*` below.
        d("dup-window-microseconds-in-oldest").file(
            "ledger.jsonl",
            &ledger(&[
                row("1790000000.123456", "w1", r#""a""#),
                row("1790000000.5", "w1", r#""a""#),
                row("@now-60@", "s9", r#""q""#),
            ]),
        ),
        d("dup-ts-missing-counts-outside-and-is-never-a-repeat").file(
            "ledger.jsonl",
            &ledger(&[
                r#"{"session_id": "w1", "prompt_words": ["a"]}"#.to_owned(),
                r#"{"session_id": "w1", "prompt_words": ["a"]}"#.to_owned(),
                row("@now-60@", "s9", r#""q""#),
            ]),
        ),
        d("dup-ts-true-is-the-number-one").file(
            "ledger.jsonl",
            &ledger(&[
                r#"{"ts": true, "session_id": "w1", "prompt_words": ["a"]}"#.to_owned(),
                r#"{"ts": true, "session_id": "w1", "prompt_words": ["a"]}"#.to_owned(),
                row("@now-60@", "s9", r#""q""#),
            ]),
        ),
        d("dup-ts-text-is-outside-and-unplaced").file(
            "ledger.jsonl",
            &ledger(&[
                r#"{"ts": "2026-12-05T00:00:00+09:00", "session_id": "w1", "prompt_words": ["a"]}"#
                    .to_owned(),
                row("@now-60@", "s9", r#""q""#),
            ]),
        ),
        d("dup-ts-zero").file(
            "ledger.jsonl",
            &ledger(&[
                row("0", "w1", r#""a""#),
                row("0", "w1", r#""a""#),
                row("@now-60@", "s9", r#""q""#),
            ]),
        ),
        d("dup-ts-out-of-datetime-range-dies").file(
            "ledger.jsonl",
            &ledger(&[row("1e12", "w1", r#""a""#), row("@now-60@", "s9", r#""q""#)]),
        ),
        d("dup-ts-nan-dies").file(
            "ledger.jsonl",
            &ledger(&[
                r#"{"ts": NaN, "session_id": "w1"}"#.to_owned(),
                row("@now-60@", "s9", r#""q""#),
            ]),
        ),
        d("dup-row-is-a-list-dies").file(
            "ledger.jsonl",
            &ledger(&["[1, 2]".to_owned(), row("@now-60@", "s9", r#""q""#)]),
        ),
        d("dup-row-is-null-dies").file(
            "ledger.jsonl",
            &ledger(&["null".to_owned(), row("@now-60@", "s9", r#""q""#)]),
        ),
        d("dup-row-is-text-dies").file(
            "ledger.jsonl",
            &ledger(&[r#""just text""#.to_owned(), row("@now-60@", "s9", r#""q""#)]),
        ),
        d("dup-broken-and-blank-lines-are-skipped").file(
            "ledger.jsonl",
            &format!(
                "{{not json\n\n   \n{}\n{{\"ts\": \n{}\n",
                row("@now-60@", "s9", r#""q""#),
                row("@now-59.5@", "s9", r#""q""#)
            ),
        ),
        d("dup-crlf-lines").file(
            "ledger.jsonl",
            &format!(
                "{}\r\n{}\r\n",
                row("@now-60@", "s9", r#""q""#),
                row("@now-50@", "s9", r#""r""#)
            ),
        ),
        d("dup-last-line-without-newline").file("ledger.jsonl", &row("@now-60@", "s9", r#""q""#)),
        d("dup-prompt-words-text-is-its-characters").file(
            "ledger.jsonl",
            &ledger(&[
                r#"{"ts": @now-60@, "session_id": "s1", "prompt_words": "ab"}"#.to_owned(),
                r#"{"ts": @now-59.9@, "session_id": "s1", "prompt_words": ["a", "b"]}"#.to_owned(),
            ]),
        ),
        V::new("dup-path-from-env", "duplicate-injections")
            .env("BORING_INJECTION_LEDGER", "$W/elsewhere.jsonl")
            .file(
                "elsewhere.jsonl",
                &ledger(&[
                    row("@now-60@", "s1", r#""a""#),
                    row("@now-59.8@", "s1", r#""a""#),
                ]),
            ),
        V::new("dup-path-from-home-default", "duplicate-injections").file(
            ".cache/boring-distill/injections.jsonl",
            &ledger(&[row("@now-60@", "s1", r#""a""#)]),
        ),
        V::new("dup-argument-beats-env", "duplicate-injections")
            .arg("$W/mine.jsonl")
            .env("BORING_INJECTION_LEDGER", "$W/other.jsonl")
            .file("mine.jsonl", &ledger(&[row("@now-60@", "s1", r#""a""#)]))
            .file(
                "other.jsonl",
                &ledger(&[
                    row("@now-60@", "s1", r#""a""#),
                    row("@now-59.9@", "s1", r#""a""#),
                ]),
            ),
        V::new("dup-no-ledger-anywhere", "duplicate-injections"),
        d("dup-ledger-is-a-folder").file("ledger.jsonl/inside", "x"),
    ]
}

/// An `injection_uptake` row of `agent`'s session `sid`, observed at `at`, carrying the per-prompt
/// control counter (the shape the verdict counts).
fn uptake(agent: &str, sid: &str, at: &str) -> String {
    format!(
        r#"{{"event": "injection_uptake", "observed_at": "{at}", "agent": "{agent}", "session_id": "{sid}", "used_control_prompts": 1}}"#
    )
}

const IN_WINDOW: &str = "2026-12-24T03:00:00+00:00";

fn sessions_of(agent: &str, n: usize) -> Vec<String> {
    (0..n)
        .map(|i| uptake(agent, &format!("{agent}-{i}"), IN_WINDOW))
        .collect()
}

fn entries(rows: &[String]) -> String {
    format!(
        r#"{{"entries": [{}], "maybe_truncated": false}}"#,
        rows.join(", ")
    )
}

/// `rows` with an `id` each, counting down from `top` (the engine returns newest first).
fn with_ids(rows: &[String], top: i64) -> Vec<String> {
    rows.iter()
        .zip(0..)
        .map(|(row, i)| format!(r#"{{"id": {}, {}"#, top - i, &row[1..]))
        .collect()
}

fn page_of(rows: &[String], truncated: bool) -> String {
    format!(
        r#"{{"entries": [{}], "maybe_truncated": {truncated}}}"#,
        rows.join(", ")
    )
}

fn midpoint_cases() -> Vec<V> {
    let m = |name: &str, today: &str| V::new(name, "midpoint").env("BORING_TODAY", today);
    let both = |rows: &[String]| entries(rows);
    let met: Vec<String> = [sessions_of("claude-code", 10), sessions_of("codex", 12)].concat();
    let short: Vec<String> = [sessions_of("claude-code", 10), sessions_of("codex", 3)].concat();
    let old_format = r#"{"event": "injection_uptake", "observed_at": "2026-12-24T03:00:00+00:00", "agent": "claude-code", "session_id": "old-1"}"#;
    let mut twice = sessions_of("claude-code", 10);
    twice.extend(sessions_of("claude-code", 10));
    vec![
        m("mp-floor-met-every-adapter", "2026-12-27").page("injection_uptake", 200, &both(&met)),
        m("mp-one-adapter-short-is-a-shortfall", "2026-12-27")
            .page("injection_uptake", 200, &both(&short)),
        m("mp-nine-is-short-ten-is-not", "2026-12-25")
            .page("injection_uptake", 200, &both(&sessions_of("claude-code", 9))),
        m("mp-ten-meets-the-floor", "2026-12-28")
            .page("injection_uptake", 200, &both(&sessions_of("claude-code", 10))),
        m("mp-no-events-is-unreadable", "2026-12-27"),
        m("mp-only-rows-from-before-the-control-counter", "2026-12-27")
            .page("injection_uptake", 200, &entries(&[old_format.to_owned()])),
        m("mp-old-rows-beside-scored-ones-are-counted-out", "2026-12-27").page(
            "injection_uptake",
            200,
            &entries(&[sessions_of("claude-code", 10), vec![old_format.to_owned()]].concat()),
        ),
        m("mp-before-the-midpoint-is-not-due", "2026-12-24")
            .page("injection_uptake", 200, &both(&short)),
        m("mp-the-day-before-the-midpoint", "2026-12-24"),
        m("mp-after-the-window-is-closed", "2026-12-29")
            .page("injection_uptake", 200, &both(&short)),
        m("mp-the-last-day-still-reads", "2026-12-28").page("injection_uptake", 200, &both(&short)),
        V {
            engine_down: true,
            ..m("mp-engine-down", "2026-12-27")
        },
        m("mp-http-500", "2026-12-27").page("injection_uptake", 500, "{}"),
        m("mp-second-page-503", "2026-12-27")
            .page("injection_uptake", 200, &both(&met))
            .page("distill_resolution", 503, "{}"),
        m("mp-reply-is-not-json", "2026-12-27").page("injection_uptake", 200, "<html>"),
        m("mp-reply-is-a-list-dies", "2026-12-27").page("injection_uptake", 200, "[1, 2]"),
        m("mp-entry-is-not-an-object-dies", "2026-12-27")
            .page(
                "injection_uptake",
                200,
                r#"{"entries": [1], "maybe_truncated": false}"#,
            ),
        m("mp-entries-null-is-an-engine-fault", "2026-12-27")
            .page("injection_uptake", 200, r#"{"entries": null}"#),
        // C-VERDICT-REOPEN1: ten sessions split over two full-size pages. Read once (the old
        // `limit=5000`, clamped to one page) five of them are seen and the gate says "short";
        // walked back by `before_id` all ten are counted and the floor is met.
        m("mp-window-over-one-page-is-walked", "2026-12-27")
            .page(
                "injection_uptake",
                200,
                &page_of(&with_ids(&sessions_of("claude-code", 10)[..5], 100), true),
            )
            .page(
                "injection_uptake",
                200,
                &page_of(&with_ids(&sessions_of("claude-code", 10)[5..], 50), false),
            ),
        m("mp-full-page-without-an-id-dies", "2026-12-27").page(
            "injection_uptake",
            200,
            &page_of(&sessions_of("claude-code", 10), true),
        ),
        m("mp-cursor-that-does-not-move-is-an-engine-fault", "2026-12-27").page(
            "injection_uptake",
            200,
            &page_of(
                &with_ids(&sessions_of("claude-code", 10), 9_223_372_036_854_775_000),
                true,
            ),
        ),
        m("mp-empty-full-page-ends-the-walk", "2026-12-27").page(
            "injection_uptake",
            200,
            r#"{"entries": [], "maybe_truncated": true}"#,
        ),
        m("mp-truncated-flag-must-be-a-bool", "2026-12-27").page(
            "session_end",
            200,
            r#"{"entries": [], "maybe_truncated": 1}"#,
        ),
        m("mp-the-filter-did-not-apply", "2026-12-27").page(
            "injection_uptake",
            200,
            &entries(&[
                sessions_of("claude-code", 10),
                vec![
                    r#"{"event": "session_end", "observed_at": "2026-12-24T03:00:00+00:00"}"#
                        .to_owned(),
                    r#"{"event": "doctor", "observed_at": "2026-12-24T03:00:00+00:00"}"#
                        .to_owned(),
                    r#"{"observed_at": "2026-12-24T03:00:00+00:00"}"#.to_owned(),
                ],
            ]
            .concat()),
        ),
        m("mp-same-session-firing-twice-is-one-session", "2026-12-27")
            .page("injection_uptake", 200, &both(&twice)),
        m("mp-rows-from-before-the-repair-are-not-read", "2026-12-27").page(
            "injection_uptake",
            200,
            &entries(&[
                uptake("claude-code", "pre-1", "2026-09-10T03:00:00+00:00"),
                uptake("claude-code", "pre-2", "garbage"),
                uptake("claude-code", "pre-3", "2026-09-17T01:51:34+00:00"),
            ]),
        ),
        m("mp-the-repair-instant-itself-is-after", "2026-12-27").page(
            "injection_uptake",
            200,
            &entries(&[uptake("claude-code", "x", "2026-09-17T01:51:35+00:00")]),
        ),
        // The date reads, so the window keeps the row; the instant does not, so the repair drops it.
        m("mp-a-dated-stamp-that-is-no-instant-is-before-the-repair", "2026-12-27").page(
            "injection_uptake",
            200,
            &entries(
                &[
                    sessions_of("claude-code", 9),
                    vec![uptake("claude-code", "tenth", "2026-12-24 garbage")],
                ]
                .concat(),
            ),
        ),
        m("mp-window-edges-on-the-owners-calendar", "2026-12-27").page(
            "injection_uptake",
            200,
            &entries(&[
                uptake("codex", "before", "2026-12-02T14:59:59+00:00"),
                uptake("codex", "first", "2026-12-02T15:00:00+00:00"),
                uptake("codex", "last", "2026-12-27T14:59:59+00:00"),
                uptake("codex", "after", "2026-12-27T15:00:00+00:00"),
                uptake("codex", "z-suffix", "2026-12-24T03:00:00Z"),
                uptake("codex", "no-offset", "2026-12-24T03:00:00"),
                uptake("codex", "offset", "2026-12-24T12:00:00+09:00"),
            ]),
        ),
        m("mp-agent-and-session-in-attributes", "2026-12-27").page(
            "injection_uptake",
            200,
            &entries(&(0..10)
                .map(|i| {
                    format!(
                        r#"{{"event": "injection_uptake", "observed_at": "{IN_WINDOW}", "attributes": {{"agent": "hermes", "session_id": "h-{i}", "used_control_prompts": 0}}}}"#
                    )
                })
                .collect::<Vec<_>>()),
        ),
        m("mp-no-agent-is-unknown-and-no-session-is-a-row", "2026-12-27").page(
            "injection_uptake",
            200,
            &entries(&(0..3)
                .map(|_| {
                    format!(
                        r#"{{"event": "injection_uptake", "observed_at": "{IN_WINDOW}", "used_control_prompts": 1}}"#
                    )
                })
                .collect::<Vec<_>>()),
        ),
        m("mp-null-control-counter-is-old", "2026-12-27").page(
            "injection_uptake",
            200,
            &entries(&[format!(
                r#"{{"event": "injection_uptake", "observed_at": "{IN_WINDOW}", "agent": "codex", "session_id": "n", "used_control_prompts": null}}"#
            )]),
        ),
        m("mp-observed-at-missing", "2026-12-27").page(
            "injection_uptake",
            200,
            &entries(&[r#"{"event": "injection_uptake", "agent": "codex", "session_id": "n", "used_control_prompts": 1}"#.to_owned()]),
        ),
        m("mp-other-kinds-are-not-counted", "2026-12-27")
            .page("distill_resolution", 200, &entries(&sessions_of("codex", 12)))
            .page("session_end", 200, &entries(&sessions_of("codex", 12))),
        m("mp-today-malformed-short-month", "2026-12-8")
            .page("injection_uptake", 200, &both(&short)),
        m("mp-today-malformed-compact", "20261208").page("injection_uptake", 200, &both(&short)),
        m("mp-today-malformed-words", "tomorrow").page("injection_uptake", 200, &both(&short)),
        m("mp-today-with-a-trailing-newline-is-a-date", "2026-12-27\n")
            .page("injection_uptake", 200, &both(&short)),
        m("mp-today-empty-is-the-real-day", "").page("injection_uptake", 200, &both(&short)),
        V::new("mp-today-unset-is-the-real-day", "midpoint")
            .page("injection_uptake", 200, &both(&short)),
    ]
}

/// Settings with one `UserPromptSubmit` group holding these commands.
fn prompt_hooks(commands: &[&str]) -> String {
    let hooks: Vec<_> = commands
        .iter()
        .map(|c| serde_json::json!({"type": "command", "command": c}))
        .collect();
    serde_json::json!({"hooks": {"UserPromptSubmit": [{"hooks": hooks}]}}).to_string()
}

const RECALL: &str = "python3 $W/boring/hooks/recall.py";
const DRUDGE_RECALL: &str = "$W/boring/drudge/target/release/drudge hook recall";
const DRUDGE_START: &str = "$W/boring/drudge/target/release/drudge hook session-start";
const PYTHON_START: &str = "python3 $W/boring/agents/claude-code/session-start-recall.py";

/// A checkout with the marker every one of ours carries and the four role scripts.
fn checkout(v: V, name: &str) -> V {
    let mut v = v.file(&format!("{name}/agents/shared/agent_wiring.py"), "");
    for script in [
        "hooks/recall.py",
        "hooks/rules.py",
        "hooks/distill-session.py",
        "agents/claude-code/session-start-recall.py",
    ] {
        v = v.file(&format!("{name}/{script}"), "");
    }
    v
}

fn registration_cases() -> Vec<V> {
    let r = |name: &str| V::new(name, "hook-registrations").arg("$W/boring");
    let with = |name: &str, settings: &str| {
        checkout(r(name), "boring").file(".claude/settings.json", settings)
    };
    let drudge_bin = |v: V| {
        v.file("boring/drudge/target/release/drudge", "#!/bin/sh\n")
            .exec("boring/drudge/target/release/drudge")
    };
    vec![
        checkout(r("reg-no-settings-at-all"), "boring"),
        with("reg-settings-without-hooks", "{}"),
        with("reg-settings-not-json", "not json"),
        with("reg-settings-is-a-list", "[1, 2]"),
        with("reg-one-script-once", &prompt_hooks(&[RECALL])),
        with("reg-same-script-twice-on-one-event", &prompt_hooks(&[RECALL, RECALL])),
        with(
            "reg-same-script-on-two-events-is-fine",
            &serde_json::json!({"hooks": {
                "UserPromptSubmit": [{"hooks": [{"command": RECALL}]}],
                "SessionStart": [{"hooks": [{"command": RECALL}]}],
            }})
            .to_string(),
        ),
        with(
            "reg-two-spellings-of-the-interpreter-are-one-script",
            &prompt_hooks(&[RECALL, "/opt/homebrew/bin/python3 $W/boring/hooks/recall.py --flag"]),
        ),
        with(
            "reg-tilde-and-absolute-are-one-script",
            &prompt_hooks(&["python3 ~/boring/hooks/recall.py", RECALL]),
        ),
        with(
            "reg-a-symlinked-checkout-reaches-the-same-file",
            &prompt_hooks(&[RECALL, "python3 $W/alias/hooks/recall.py"]),
        )
        .link("alias", "$W/boring"),
        with(
            "reg-another-script-of-the-same-checkout",
            &prompt_hooks(&[RECALL, "python3 $W/boring/hooks/rules.py"]),
        ),
        with(
            "reg-script-named-twice-but-missing-is-not-counted",
            &prompt_hooks(&["python3 $W/boring/hooks/gone.py", "python3 $W/boring/hooks/gone.py"]),
        ),
        with(
            "reg-two-commands-sharing-a-script-token",
            &prompt_hooks(&["python3 $W/boring/hooks/recall.py; python3 $W/boring/hooks/recall.py"]),
        ),
        drudge_bin(with("reg-a-drudge-hook-once", &prompt_hooks(&[DRUDGE_RECALL]))),
        drudge_bin(with(
            "reg-a-drudge-hook-twice",
            &prompt_hooks(&[DRUDGE_RECALL, DRUDGE_RECALL]),
        )),
        drudge_bin(with(
            "reg-drudge-hook-beside-the-old-python-hook",
            &prompt_hooks(&[DRUDGE_RECALL, RECALL]),
        )),
        drudge_bin(with(
            "reg-recall-and-rules-are-two-roles",
            &prompt_hooks(&[DRUDGE_RECALL, "$W/boring/drudge/target/release/drudge hook rules"]),
        )),
        drudge_bin(with(
            "reg-session-start-drudge-once",
            &prompt_hooks(&[DRUDGE_START]),
        )),
        drudge_bin(with(
            "reg-session-start-drudge-beside-the-old-python-hook",
            &prompt_hooks(&[DRUDGE_START, PYTHON_START]),
        )),
        drudge_bin(with(
            "reg-session-start-drudge-twice",
            &prompt_hooks(&[DRUDGE_START, DRUDGE_START]),
        )),
        drudge_bin(with(
            "reg-session-start-and-recall-are-two-roles",
            &prompt_hooks(&[DRUDGE_START, DRUDGE_RECALL]),
        )),
        with(
            "reg-session-start-drudge-binary-missing",
            &prompt_hooks(&[DRUDGE_START]),
        ),
        drudge_bin(with(
            "reg-drudge-under-tilde-twice",
            &prompt_hooks(&[
                "~/boring/drudge/target/release/drudge hook rules",
                "~/boring/drudge/target/release/drudge hook rules",
            ]),
        )),
        with("reg-drudge-binary-missing", &prompt_hooks(&[DRUDGE_RECALL])),
        with(
            "reg-drudge-binary-missing-named-once",
            &prompt_hooks(&[DRUDGE_RECALL, DRUDGE_RECALL]),
        ),
        with("reg-drudge-binary-not-executable", &prompt_hooks(&[DRUDGE_RECALL]))
            .file("boring/drudge/target/release/drudge", "#!/bin/sh\n"),
        with("reg-drudge-binary-is-a-folder", &prompt_hooks(&[DRUDGE_RECALL]))
            .file("boring/drudge/target/release/drudge/inside", ""),
        with(
            "reg-two-checkouts-one-role",
            &prompt_hooks(&[RECALL, "python3 $W/second/hooks/recall.py"]),
        ),
        with(
            "reg-two-checkouts-rules",
            &prompt_hooks(&[
                "python3 $W/boring/hooks/rules.py",
                "python3 $W/second/hooks/rules.py",
            ]),
        ),
        with(
            "reg-two-checkouts-distill-session",
            &prompt_hooks(&[
                "python3 $W/boring/hooks/distill-session.py",
                "python3 $W/second/hooks/distill-session.py",
            ]),
        ),
        with(
            "reg-two-checkouts-session-start-recall",
            &prompt_hooks(&[
                "python3 $W/boring/agents/claude-code/session-start-recall.py",
                "python3 $W/second/agents/claude-code/session-start-recall.py",
            ]),
        ),
        with(
            "reg-two-checkouts-one-role-drudge-and-python",
            &prompt_hooks(&[DRUDGE_RECALL, "python3 $W/second/hooks/recall.py"]),
        ),
        with(
            "reg-deleted-checkouts-still-count-as-ours",
            &prompt_hooks(&["python3 $W/gone-a/hooks/recall.py", "python3 $W/gone-b/hooks/recall.py"]),
        ),
        with(
            "reg-a-strangers-recall-without-the-marker",
            &prompt_hooks(&[RECALL, "python3 $W/stranger/hooks/recall.py"]),
        )
        .file("stranger/hooks/recall.py", ""),
        with(
            "reg-a-shell-quoted-fragment-is-no-hook-path",
            &prompt_hooks(&[
                r#"sh -c ""${HOME-}/.orca/hooks/x.sh" --go""#,
                r#"sh -c ""${HOME-}/.orca/hooks/x.sh" --go""#,
            ]),
        ),
        with(
            "reg-a-command-outside-hooks-has-no-event",
            r#"{"other": [{"command": "python3 $W/boring/hooks/recall.py"}, {"command": "python3 $W/boring/hooks/recall.py"}]}"#,
        ),
        with(
            "reg-command-is-not-text",
            r#"{"hooks": {"UserPromptSubmit": [{"hooks": [{"command": 5}, {"command": null}]}]}}"#,
        ),
        with(
            "reg-trailing-slash-on-the-checkout",
            &prompt_hooks(&[RECALL, RECALL]),
        ),
    ]
    .into_iter()
    .map(|mut v| {
        if v.name == "reg-trailing-slash-on-the-checkout" {
            v.args = vec!["$W/boring/".to_owned()];
        }
        if v.name.starts_with("reg-two-checkouts") {
            v = checkout(v, "second");
        }
        v
    })
    .collect()
}

fn all_verdict_cases() -> Vec<V> {
    let mut all = duplicate_cases();
    all.extend(midpoint_cases());
    all.extend(registration_cases());
    all
}

#[test]
fn verdict_probes_answer_as_the_scripts_did() {
    let record = std::env::var("VERDICT_PROBE_RECORD").is_ok();
    let python = std::env::var("VERDICT_PROBE_PYTHON").ok();
    let work = tempfile::tempdir().unwrap();
    let all = all_verdict_cases();
    if !record {
        assert_eq!(
            all.len(),
            VERDICT_ANSWERS.len(),
            "every case has one recorded answer and every answer a case"
        );
    }
    let mut failures = Vec::new();
    for v in &all {
        let (rc, stdout, stderr, seen) = run_verdict(v, work.path(), None);
        let want = VERDICT_ANSWERS
            .iter()
            .find(|(n, ..)| *n == v.name)
            .copied()
            .unwrap_or(NOT_YET);
        let agrees = |(w_rc, w_out, w_err): (i32, &str, &str)| {
            rc == w_rc && stdout == w_out && (w_err == "*" || stderr == w_err)
        };
        if record {
            let py = run_verdict(v, work.path(), python.as_deref());
            let died = py.2.contains("Traceback");
            let py_err = if died { "*" } else { py.2.as_str() };
            println!("    ({:?}, {}, {:?}, {:?}),", v.name, py.0, py.1, py_err);
            if !agrees((py.0, &py.1, py_err)) {
                println!("// DIFF {}: rust rc={rc} {stdout:?} {stderr:?}", v.name);
            }
            continue;
        }
        if !agrees((want.1, want.2, want.3)) {
            failures.push(format!(
                "FAIL {}\n  want rc={} {:?} {:?}\n  got  rc={rc} {stdout:?} {stderr:?}",
                v.name, want.1, want.2, want.3
            ));
        }
        if want.3 == "*" && !stderr.is_empty() {
            // a crash says something on stderr; the words are not compared
        }
        if v.name == "mp-window-over-one-page-is-walked" {
            let asked = seen.lock().unwrap().clone();
            assert_eq!(
                asked.len(),
                5,
                "two pages of one event, one request each of the other three: {asked:?}"
            );
            assert!(
                asked[1].contains("&event=injection_uptake&before_id=96&"),
                "the second page continues from the last id of the first: {}",
                asked[1]
            );
        }
        if v.name == "mp-floor-met-every-adapter" {
            let asked = seen.lock().unwrap().clone();
            let names = [
                "injection_uptake",
                "distill_resolution",
                "session_end",
                "injection_unreported",
            ];
            assert_eq!(asked.len(), 4, "one request per event name: {asked:?}");
            for (path, name) in asked.iter().zip(names) {
                assert!(
                    path.starts_with(&format!(
                        "/events?limit=1000&event={name}&before_id=4611686018427387904&since_hours="
                    )),
                    "request shape: {path}"
                );
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    println!("PASS verdict probe table: {} cases", all.len());
}

/// What `duplicate-injections` printed, `key=value` by key.
fn probe_fields(stdout: &str) -> std::collections::HashMap<String, String> {
    stdout
        .split_whitespace()
        .filter_map(|w| w.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// The verdict window's edges, asked with an injected `now` instead of the wall clock. The
/// window counts (`in_window_*`, `out_of_window_*`) do not depend on `now` at all, so they must
/// read the same on every day; `recent_*` do, and a `now` well past the window leaves only the
/// row written at `now - 60`.
///
/// (case, rows as (offset from SINCE or UNTIL in seconds, session, words),
///  in dup/rows/sessions, out dup/rows)
#[test]
fn window_edges_read_the_same_on_every_day() {
    type Edge = (
        &'static str,
        Vec<(bool, f64, &'static str, &'static str)>,
        [&'static str; 5],
        // `recent_rows`, `recent_duplicates` on 12-29.
        (&'static str, &'static str),
    );
    // `true` = measured from UNTIL, `false` = from SINCE.
    let cases: Vec<Edge> = vec![
        (
            "double-inside",
            vec![
                (false, 100.0, "w1", "a"),
                (false, 100.5, "w1", "a"),
                (false, 100.6, "w2", "b"),
                (false, 100.9, "w2", "b"),
            ],
            ["2", "4", "2", "0", "1"],
            ("5", "2"),
        ),
        (
            "since-midnight-is-inside",
            vec![(false, -0.5, "w1", "a"), (false, 0.0, "w1", "a")],
            ["1", "1", "1", "0", "2"],
            ("2", "0"),
        ),
        (
            "before-since-both-outside",
            vec![(false, -1.0, "w1", "a"), (false, -0.5, "w1", "a")],
            ["0", "0", "0", "1", "3"],
            ("1", "0"),
        ),
        (
            "until-midnight-is-outside",
            vec![(true, -0.5, "w1", "a"), (true, 0.0, "w1", "a")],
            ["0", "1", "0", "1", "2"],
            ("3", "1"),
        ),
        (
            "last-second-is-inside",
            vec![(true, -1.0, "w1", "a"), (true, -0.5, "w1", "a")],
            ["1", "2", "1", "0", "1"],
            ("3", "1"),
        ),
        (
            "exactly-one-second-apart",
            vec![(false, 500.0, "w1", "a"), (false, 501.0, "w1", "a")],
            ["1", "2", "1", "0", "1"],
            ("3", "1"),
        ),
    ];
    // 2026-12-29 and 2027-01-08, each at 00:00 +09:00. 12-29 is the day the seven-day floor sits
    // on SINCE; from 01-08 on nothing of the window is recent, so a later day (2027-03-01) is the
    // same side as 01-08 and would test nothing new.
    #[allow(clippy::cast_precision_loss)]
    let days = [1, 11].map(|d| (UNTIL + d * 86_400) as f64);
    let dir = tempfile::tempdir().unwrap();
    let env = drudge::hook::Env::from_pairs(&[]);
    let mut failures = Vec::new();
    for (name, rows, want, day0) in &cases {
        for (i, now) in days.iter().enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let (since, until) = (SINCE as f64, UNTIL as f64);
            let mut lines: Vec<String> = rows
                .iter()
                .map(|(from_until, off, sid, word)| {
                    let t = if *from_until { until } else { since } + off;
                    row(&format!("{t}"), sid, &format!("\"{word}\""))
                })
                .collect();
            lines.push(row(&format!("{}", now - 60.0), "s9", r#""q""#));
            let path = dir.path().join(format!("{name}-{i}.jsonl"));
            std::fs::write(&path, ledger(&lines)).unwrap();
            let got = drudge::ledger_probe::duplicate_injections(
                &env,
                Some(path.to_str().unwrap()),
                *now,
            );
            let f = probe_fields(&got.stdout);
            let seen = [
                "in_window_duplicates",
                "in_window_rows",
                "in_window_sessions",
                "out_of_window_duplicates",
                "out_of_window_rows",
            ]
            .map(|k| f.get(k).cloned().unwrap_or_default());
            if seen.as_slice() != want.as_slice() {
                failures.push(format!("{name} @day{i}: want {want:?} got {seen:?}"));
            }
            // From 01-08 on the window's rows are older than seven days: only the `now - 60` row
            // is recent, so nothing is a repeat and the probe is quiet.
            // On 12-29 00:00 the seven-day floor is exactly SINCE, so a row at SINCE is recent
            // (`ts >= cutoff`) and the rows at the window's end are too.
            let (recent_rows, recent_dups) = if i == 0 { *day0 } else { ("1", "0") };
            let rc = i32::from(recent_dups != "0");
            let recent = [
                f.get("recent_rows").map_or("", String::as_str),
                f.get("recent_duplicates").map_or("", String::as_str),
            ];
            if got.exit != rc || recent != [recent_rows, recent_dups] {
                failures.push(format!("{name} @day{i}: rc={} {}", got.exit, got.stdout));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// ── the window's dates: Rust holds them once, Python owns them, and this is where they meet ──

/// The value `NAME = <value>` takes in a Python source, or why it cannot be had.
fn python_value(source: &str, name: &str) -> Result<String, String> {
    let re = regex::Regex::new(&format!(r"(?m)^{name} = (.+?)\s*(?:#.*)?$")).unwrap();
    re.captures(source)
        .map(|c| c[1].to_owned())
        .ok_or_else(|| format!("{name} is not defined in the file"))
}

fn python_text(source: &str, name: &str) -> Result<String, String> {
    let value = python_value(source, name)?;
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .map(str::to_owned)
        .ok_or_else(|| format!("{name} is not a string literal: {value}"))
}

/// Every way `agents/shared/verdict_core.py` and `scripts/uptake-verdict.py` can disagree with
/// `verdict_window`, or fail to be read at all.
fn window_problems(core: &str, verdict: &str) -> Vec<String> {
    use drudge::verdict_window as w;
    let mut problems = Vec::new();
    let mut same = |name: &str, found: Result<String, String>, held: &str| match found {
        Ok(v) if v == held => {}
        Ok(v) => problems.push(format!("{name}: Python has {v:?}, Rust holds {held:?}")),
        Err(why) => problems.push(why),
    };
    same(
        "WINDOW_SINCE",
        python_text(core, "WINDOW_SINCE"),
        w::WINDOW_SINCE,
    );
    same(
        "WINDOW_UNTIL",
        python_text(core, "WINDOW_UNTIL"),
        w::WINDOW_UNTIL,
    );
    same("MIDPOINT", python_text(core, "MIDPOINT"), w::MIDPOINT);
    same(
        "LEDGER_REPAIR_AT",
        python_text(core, "LEDGER_REPAIR_AT"),
        w::LEDGER_REPAIR_AT,
    );
    same(
        "MIDPOINT_MIN_SCORED",
        python_value(core, "MIDPOINT_MIN_SCORED"),
        &w::MIDPOINT_MIN_SCORED.to_string(),
    );
    same(
        "WINDOW_TZ",
        python_value(core, "WINDOW_TZ"),
        &format!("timezone(timedelta(hours={}))", w::WINDOW_TZ_HOURS),
    );
    let names = w::VERDICT_EVENT_NAMES
        .iter()
        .map(|n| format!("\"{n}\""))
        .collect::<Vec<_>>()
        .join(", ");
    same(
        "VERDICT_EVENT_NAMES",
        python_value(verdict, "VERDICT_EVENT_NAMES"),
        &format!("({names})"),
    );
    problems
}

fn repo_file(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(rel);
    std::fs::read_to_string(&path).unwrap_or_default()
}

#[test]
fn the_window_dates_rust_holds_are_the_ones_python_registers() {
    let problems = window_problems(
        &repo_file("agents/shared/verdict_core.py"),
        &repo_file("scripts/uptake-verdict.py"),
    );
    assert!(
        problems.is_empty(),
        "register a new window in agents/shared/verdict_core.py AND drudge/src/verdict_window.rs \
         (then record the verdict probe table again):\n{}",
        problems.join("\n")
    );
}

#[test]
fn a_window_check_that_cannot_read_or_find_goes_red() {
    let core = repo_file("agents/shared/verdict_core.py");
    let verdict = repo_file("scripts/uptake-verdict.py");
    assert!(
        !core.is_empty() && !verdict.is_empty(),
        "the two sources must be readable here"
    );
    // the control: the real files are clean
    assert_eq!(window_problems(&core, &verdict), Vec::<String>::new());
    // a date changed in Python alone
    let moved = core.replace(
        "WINDOW_UNTIL = \"2026-12-28\"",
        "WINDOW_UNTIL = \"2026-12-30\"",
    );
    assert_ne!(moved, core, "the mutant must apply");
    assert_eq!(window_problems(&moved, &verdict).len(), 1);
    // each constant removed, one at a time
    for name in [
        "WINDOW_SINCE",
        "WINDOW_UNTIL",
        "MIDPOINT",
        "MIDPOINT_MIN_SCORED",
        "LEDGER_REPAIR_AT",
        "WINDOW_TZ",
    ] {
        let gone = core.replace(&format!("\n{name} = "), &format!("\nrenamed_{name} = "));
        assert_ne!(gone, core, "{name}: the mutant must apply");
        assert!(
            window_problems(&gone, &verdict)
                .iter()
                .any(|p| p.contains(name)),
            "{name} missing from the file must be red"
        );
    }
    // the event names moved in the verdict script
    let renamed = verdict.replace("\"session_end\",", "\"session_over\",");
    assert_ne!(renamed, verdict, "the mutant must apply");
    assert_eq!(window_problems(&core, &renamed).len(), 1);
    // the verdict script stops reading `injection_unreported` (C-VERDICT-UNREPORTED1): red
    let dropped = verdict.replace(", \"injection_unreported\")", ")");
    assert_ne!(dropped, verdict, "the mutant must apply");
    assert_eq!(window_problems(&core, &dropped).len(), 1);
    // a file that cannot be read at all
    assert!(window_problems("", &verdict).len() >= 6);
    assert_ne!(window_problems(&core, ""), Vec::<String>::new());
}

// ── the scorer's frozen values: Rust holds them as constants, Python owns them (C-PORT-S8-1 W10) ──

/// The quoted entries of `NAME = (` … `)` in a Python source, comments skipped.
fn python_strings(source: &str, name: &str) -> Result<Vec<String>, String> {
    let re = regex::Regex::new(&format!(r"(?ms)^{name} = \(\n(.*?)^\)")).unwrap();
    let body = re
        .captures(source)
        .map(|c| c[1].to_owned())
        .ok_or_else(|| format!("{name} is not defined in the file"))?;
    let item = regex::Regex::new(r#"^\s*"([^"]*)",?\s*$"#).unwrap();
    Ok(body
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| item.captures(l).map(|c| c[1].to_owned()))
        .collect())
}

/// The raw string literals of `NAME = re.compile(` … `re.IGNORECASE)` joined, as Python joins them.
fn python_pattern(source: &str, name: &str) -> Result<String, String> {
    let re = regex::Regex::new(&format!(
        r"(?s)(?m)^{name} = re\.compile\((.*?)re\.IGNORECASE,?\s*\)"
    ))
    .unwrap();
    let body = re
        .captures(source)
        .map(|c| c[1].to_owned())
        .ok_or_else(|| format!("{name} is not defined in the file"))?;
    let lit = regex::Regex::new(r#"r"([^"]*)""#).unwrap();
    Ok(lit.captures_iter(&body).map(|c| c[1].to_owned()).collect())
}

/// Every way the scoring constants of `uptake_core.py`, `verdict_core.py` and `distill_core.py`
/// can disagree with the ones the Rust scorer holds, or fail to be read at all.
fn scoring_problems(uptake: &str, verdict: &str, distill: &str) -> Vec<String> {
    use drudge::hook::{ledger, uptake as held};
    let mut problems = Vec::new();
    let mut same = |name: &str, found: Result<String, String>, held: String| match found {
        Ok(v) if v == held => {}
        Ok(v) => problems.push(format!("{name}: Python has {v:?}, Rust holds {held:?}")),
        Err(why) => problems.push(why),
    };
    same(
        "PHRASE_WORDS",
        python_value(uptake, "PHRASE_WORDS"),
        ledger::PHRASE_WORDS.to_string(),
    );
    same(
        "MAX_PHRASES",
        python_value(uptake, "MAX_PHRASES"),
        ledger::MAX_PHRASES.to_string(),
    );
    same(
        "NOTE_DETAIL_CAP",
        python_value(uptake, "NOTE_DETAIL_CAP"),
        held::NOTE_DETAIL_CAP.to_string(),
    );
    same(
        "REASON_SENTENCE_MAX",
        python_value(uptake, "REASON_SENTENCE_MAX"),
        held::REASON_SENTENCE_MAX.to_string(),
    );
    same(
        "LEDGER_MAX_AGE_DAYS",
        python_value(uptake, "LEDGER_MAX_AGE_DAYS"),
        held::LEDGER_MAX_AGE_DAYS.to_string(),
    );
    same(
        "SELF_CHECK_MAX_RATIO",
        python_value(verdict, "SELF_CHECK_MAX_RATIO"),
        held::SELF_CHECK_MAX_RATIO.to_string(),
    );
    same(
        "_NOTE",
        python_value(uptake, "_NOTE")
            .map(|v| v.trim_start_matches('r').trim_matches('"').to_owned()),
        held::NOTE_PATTERN.to_owned(),
    );
    same(
        "_RECORD_VERB",
        python_pattern(uptake, "_RECORD_VERB"),
        held::RECORD_VERB_PATTERN.to_owned(),
    );
    same(
        "_RECORD_TARGET",
        python_pattern(uptake, "_RECORD_TARGET"),
        held::RECORD_TARGET_PATTERN.to_owned(),
    );
    same(
        "CONTESTED_MARKERS",
        python_strings(uptake, "CONTESTED_MARKERS").map(|v| v.join("|")),
        held::CONTESTED_MARKERS.join("|"),
    );
    same(
        "AUTOMATED_RUN_OPENINGS",
        python_strings(distill, "AUTOMATED_RUN_OPENINGS").map(|v| v.join("|")),
        held::AUTOMATED_RUN_OPENINGS.join("|"),
    );
    problems
}

fn scoring_sources() -> (String, String, String) {
    (
        repo_file("agents/shared/uptake_core.py"),
        repo_file("agents/shared/verdict_core.py"),
        repo_file("agents/shared/distill_core.py"),
    )
}

#[test]
fn the_scoring_constants_rust_holds_are_the_ones_python_owns() {
    let (uptake, verdict, distill) = scoring_sources();
    let problems = scoring_problems(&uptake, &verdict, &distill);
    assert!(
        problems.is_empty(),
        "change the value in both agents/shared/*.py and drudge/src/hook/{{uptake,ledger}}.rs:\n{}",
        problems.join("\n")
    );
}

#[test]
fn a_scoring_constant_check_that_cannot_read_or_find_goes_red() {
    let (uptake, verdict, distill) = scoring_sources();
    assert!(!uptake.is_empty() && !verdict.is_empty() && !distill.is_empty());
    assert_eq!(
        scoring_problems(&uptake, &verdict, &distill),
        Vec::<String>::new()
    );
    // each value changed in Python alone
    let changed = [
        (&uptake, "PHRASE_WORDS = 8", "PHRASE_WORDS = 7"),
        (&uptake, "MAX_PHRASES = 4", "MAX_PHRASES = 5"),
        (&uptake, "NOTE_DETAIL_CAP = 50", "NOTE_DETAIL_CAP = 51"),
        (
            &uptake,
            "REASON_SENTENCE_MAX = 400",
            "REASON_SENTENCE_MAX = 399",
        ),
        (
            &uptake,
            "LEDGER_MAX_AGE_DAYS = 14",
            "LEDGER_MAX_AGE_DAYS = 15",
        ),
        (
            &verdict,
            "SELF_CHECK_MAX_RATIO = 0.5",
            "SELF_CHECK_MAX_RATIO = 0.6",
        ),
        (&uptake, "    \"contradict\",", "    \"contradicts\","),
        (&uptake, "    \"더 이상\",", "    \"더이상\","),
        (&uptake, r#"_NOTE = r"[\w-]*\d"#, r#"_NOTE = r"[\w]*\d"#),
        (&uptake, "|\\b(?:remembered|", "|\\b(?:remembers|"),
        (&uptake, "메모|볼트|", "메모|"),
        (
            &distill,
            "    \"review this change for security vulnerabilities\",",
            "    \"review this change\",",
        ),
    ];
    for (source, from, to) in changed {
        let moved = source.replace(from, to);
        assert_ne!(&moved, source, "{from}: the mutant must apply");
        let problems = if std::ptr::eq(source, &raw const uptake) {
            scoring_problems(&moved, &verdict, &distill)
        } else if std::ptr::eq(source, &raw const verdict) {
            scoring_problems(&uptake, &moved, &distill)
        } else {
            scoring_problems(&uptake, &verdict, &moved)
        };
        assert_eq!(
            problems.len(),
            1,
            "{from}: one constant differs, saw {problems:?}"
        );
    }
    // each constant removed, one at a time
    for name in [
        "PHRASE_WORDS",
        "MAX_PHRASES",
        "NOTE_DETAIL_CAP",
        "REASON_SENTENCE_MAX",
        "LEDGER_MAX_AGE_DAYS",
        "CONTESTED_MARKERS",
        "_NOTE",
        "_RECORD_VERB",
        "_RECORD_TARGET",
    ] {
        let gone = uptake.replace(&format!("\n{name} = "), &format!("\nrenamed_{name} = "));
        assert_ne!(gone, uptake, "{name}: the mutant must apply");
        assert!(
            scoring_problems(&gone, &verdict, &distill)
                .iter()
                .any(|p| p.contains(name)),
            "{name} missing from the file must be red"
        );
    }
    let gone = verdict.replace("\nSELF_CHECK_MAX_RATIO = ", "\nrenamed = ");
    assert_ne!(gone, verdict);
    assert!(
        scoring_problems(&uptake, &gone, &distill)
            .iter()
            .any(|p| p.contains("SELF_CHECK_MAX_RATIO"))
    );
    let gone = distill.replace("\nAUTOMATED_RUN_OPENINGS = ", "\nrenamed = ");
    assert_ne!(gone, distill);
    assert!(
        scoring_problems(&uptake, &verdict, &gone)
            .iter()
            .any(|p| p.contains("AUTOMATED_RUN_OPENINGS"))
    );
    // a source that cannot be read at all
    assert!(scoring_problems("", &verdict, &distill).len() >= 9);
    assert_ne!(
        scoring_problems(&uptake, "", &distill),
        Vec::<String>::new()
    );
    assert_ne!(
        scoring_problems(&uptake, &verdict, ""),
        Vec::<String>::new()
    );
}
