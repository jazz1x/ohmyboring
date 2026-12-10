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
