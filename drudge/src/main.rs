//! ohmyboring personal RAG — Rust (pgvector: vector + node/edge graph + audit).
//! First milestone: embed → store → vector search round-trip proof (selftest).
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use drudge::{
    ask, audit, code_index, config, entity_apply, frontmatter, graph, ingest, label_judge, llm,
    retention, retrieve, serve, steward, store, vault, vector::VectorIndex,
};
use std::path::PathBuf;

fn vault_wiki_dir(vault_dir: Option<&str>, home_dir: Option<&str>) -> Result<String> {
    let vault_root = match vault_dir {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(
            home_dir.context("BORING_VAULT_DIR and HOME are unset; cannot locate vault/wiki")?,
        )
        .join("oh-my-boring/vault"),
    };
    Ok(vault_root.join("wiki").to_string_lossy().into_owned())
}

#[derive(Parser)]
#[command(
    name = "drudge",
    about = "ohmyboring personal RAG (Rust, pgvector + graph CTE)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Stack self-test: Llm embed → pgvector store → vector search round-trip
    Selftest,
    /// Number of stored documents
    Stats,
    /// Compatibility re-ingest of curated vault/wiki notes (not session sources or raw code)
    Ingest,
    /// Ingestion audit — origin/kind/project distribution + quality warnings
    Audit,
    /// Retrieval test (vector + BM25 RRF)
    Search { query: String },
    /// Print the commit this binary was built from — the host answer to /health.build_sha
    Version,
    /// Single query — retrieval + LLM synthesis + sources
    Ask { question: String },
    /// Recency-first briefing — recency (updated_at) retrieval + supersede synthesis (morning briefing)
    Brief,
    /// Graph-expanded retrieval — vector hits → graph (edge) 1-hop neighbors
    Graph { query: String },
    /// Deterministic re-ingest: walk → embed → upsert → graph (from frontmatter) → relations
    Sync,
    /// Synchronize explicitly enabled source-code repositories into the isolated code_index corpus
    CodeSync {
        /// Stable repository id (default: every enabled code_index source)
        #[arg(long)]
        repository: Option<String>,
    },
    /// Fill anchor_hash/anchor_symbol of open claims that have an anchor but no hash (roots come from code_index.sources only)
    AnchorBackfill {
        /// Judge and print the same report, write nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Inspect the isolated source-code corpus
    CodeStatus {
        /// Stable repository id (default: every indexed repository)
        #[arg(long)]
        repository: Option<String>,
    },
    /// Empty SurrealDB (vector.surreal in boring.json) and copy pgvector into it, then print per
    /// table the row count and key-set hash of both sides. Refuses, wiping nothing, when SurrealDB
    /// holds what pgvector does not: rows of its own or anything the engine wrote there directly
    VectorFill {
        /// Wipe anyway: every write made in `SurrealDB` since the cutover is lost
        #[arg(long)]
        discard_surreal_writes: bool,
    },
    #[command(
        about = "Going back from SurrealDB to pgvector: copy what only SurrealDB holds into pg. A preview unless --apply. Run it with the engine stopped, before the first sync on pgvector"
    )]
    CarryBack {
        #[arg(long, help = "Write to pg, in one transaction")]
        apply: bool,
        #[arg(
            long,
            help = "pg was already written after the last SurrealDB write (a sync or the engine ran): carry, except rows pg rewrote and claims and derived edges of notes pg reread or removed; verdict, handover, gap and supersedes records are still carried"
        )]
        over_pg_writes: bool,
    },
    /// Read-only (the doctor line): on backend=surreal, compare pgvector and SurrealDB per table
    /// by row count and key-set hash and fail when they differ. Once the engine has written
    /// SurrealDB directly pgvector stands still, so SurrealDB is checked against itself instead.
    /// On pgvector say it does not apply
    VectorCheck,
    /// On backend=surreal: every enabled source's files on disk against the sha Surreal holds for
    /// them; fails when a file differs, is not indexed, or is indexed but gone. `code-sync` writes
    /// Surreal directly. On pgvector it does not apply
    CodeCheck,
    /// On backend=surreal: one copy pass of the four log tables (event_log, query_log,
    /// recall_label, sync_state) from pg into SurrealDB, then every pg row against Surreal's row
    /// value by value; fails when they differ. The sync loop runs the same pass. On pgvector it
    /// does not apply
    LogCopy,
    /// On backend=surreal: swap-in rebuild of every HNSW index whose rows changed since the last
    /// swap (define a new-named index, confirm it built, remove the old one); fails when any table
    /// failed, the old index staying. On pgvector it does not apply
    VectorSwap,
    /// Raw session retention: archive old transcripts, delete ancient archives and stale markers
    /// (dry-run unless --apply; the ~/.cache/boring-distill markers say what was distilled)
    Retention {
        /// actually archive/delete instead of printing the plan
        #[arg(long)]
        apply: bool,
        /// with --apply: skip the confirmation prompt
        #[arg(long)]
        yes: bool,
    },
    /// Vault note hygiene: canonical `project:` slug and no placeholder tags, each rewritten note
    /// backed up to `<note>.md.bak`; owner-written notes are only reported (dry-run unless --fix)
    Steward {
        /// vault root (default: $BORING_VAULT_DIR, then $BORING_HOME/vault, then ~/oh-my-boring/vault)
        #[arg(long)]
        vault: Option<String>,
        /// actually rewrite instead of printing the plan
        #[arg(long)]
        fix: bool,
        /// with --fix: skip the confirmation prompt
        #[arg(long)]
        yes: bool,
        /// print the folder-name check line instead (`-` = checkout roots not configured, empty =
        /// no split, else `project(n)→repo/repo, …`); non-zero exit when the scan itself failed
        #[arg(long, conflicts_with_all = ["fix", "yes"])]
        folder_splits: bool,
        /// with --folder-splits: colon-separated checkout roots (default: boring.json checkout_roots)
        #[arg(long, requires = "folder_splits")]
        checkout_roots: Option<String>,
    },
    /// Ask the local model whether each injected recall hit would have helped and store the
    /// verdicts through the door (replaces `scripts/label-recall.py --judge`)
    LabelJudge {
        /// queries to sample
        #[arg(long, default_value_t = 5)]
        queries: i64,
        /// hits per query
        #[arg(long, default_value_t = 3)]
        hits: i64,
        /// query_log rows to scan
        #[arg(long, default_value_t = 200)]
        scan: i64,
        /// judge but store nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// For each new wiki note, record which established concepts would be attached and which new
    /// names mean an existing one. Notes, graph and cards are not changed
    Curate {
        /// notes to look at in one run
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show what the engine's event rows recorded. Read-only
    Report {
        #[command(subcommand)]
        sub: ReportCmd,
    },
    /// Add the concepts a model picked (JSONL {source_path, picked:[slug]}) to each note's
    /// frontmatter `concepts:`, recording them under `concepts_proposed:`. The next sync reads the
    /// edges; the graph is not written here
    EntityApply {
        /// picks JSONL file
        picks: String,
        /// vault root (default: $BORING_VAULT_DIR, then $BORING_HOME/vault, then ~/oh-my-boring/vault);
        /// a note that does not resolve (symlinks followed) under its wiki folder is refused
        #[arg(long)]
        vault: Option<String>,
        /// count what would change, write nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Take back exactly what `concepts_proposed:` lists (a picks file names the notes, or --all
    /// walks the vault wiki folder)
    EntityRevert {
        /// picks JSONL file naming the notes
        picks: Option<String>,
        /// vault root, same default as entity-apply; its wiki folder is the guard (and what --all walks)
        #[arg(long)]
        vault: Option<String>,
        /// every note in the vault wiki folder
        #[arg(long)]
        all: bool,
        /// count what would change, write nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Delete orphan semantic nodes (remove edge-unreferenced legacy remnants)
    Gc,
    /// Delete every `mentions` edge (note -> note its body names by number); dry-run unless --apply.
    /// The revert of C-ONTO1-O2. Other edge kinds (supersedes included) are untouched. The next
    /// sync writes them again unless the binary that writes them was rolled back first
    MentionsClear {
        /// actually delete instead of only counting
        #[arg(long)]
        apply: bool,
    },
    /// Show loaded boring.json config (for debugging / migration verification)
    Config,
    /// Graph projection — write Postgres doc↔doc relations as wiki relates_to wikilinks (Obsidian)
    Link {
        /// vault root (default: $BORING_VAULT_DIR or $HOME/oh-my-boring/vault)
        #[arg(long)]
        vault: Option<String>,
        /// visit every wiki note instead of only the ones a change can reach
        #[arg(long)]
        full: bool,
    },
    /// HTTP resident daemon — ingest/ask/graph/audit API + background scheduler
    Serve,
    /// Maintenance compact — VACUUM/ANALYZE + REINDEX + prune old query_log + GC orphans
    Compact,
    /// Recent query/retrieval log (memory usage analytics)
    QueryLog {
        #[arg(short, long, default_value = "50")]
        limit: i64,
    },
    /// Personal vault lint/audit/maintenance
    Vault {
        #[command(subcommand)]
        sub: VaultCmd,
    },
    /// Claude Code UserPromptSubmit hook: payload JSON on stdin, hook output on stdout, the door
    /// (BORING_DOOR_URL) over HTTP. Opens no database and reads no boring.json config
    Hook {
        #[command(subcommand)]
        sub: HookCmd,
    },
    /// Session collectors: walk the agents' session folders and queue the sessions that have no
    /// marker yet (replace agents/codex/collect-sessions.py and
    /// agents/schedulers/collect-sessions.py). Opens no database and reads no config but
    /// boring.json's `collect`
    Collect {
        #[command(subcommand)]
        sub: CollectCmd,
    },
    /// Workflow-event probes doctor runs (replaces adapters/events.py's --record, --sink-mode,
    /// --recent-resolution-failures and --stale-gates). Opens no database
    Events {
        #[command(subcommand)]
        sub: EventsCmd,
    },
    /// The pieces scripts/doctor.sh used to run as inline Python. Opens no database
    DoctorProbe {
        #[command(subcommand)]
        sub: ProbeCmd,
    },
    /// Slack cards the engine posts (replaces agents/slack/*_card.py, one by one). Opens no database
    Card {
        #[command(subcommand)]
        sub: CardCmd,
    },
    /// Session distillation (replaces src/ohmyboring/distill). Opens no database
    Distill {
        #[command(subcommand)]
        sub: DistillCmd,
    },
}

#[derive(Subcommand)]
enum DistillCmd {
    /// Distill one queued session into a remembered note. Reads the queue item file; writes no
    /// marker and removes no file (exit 1 = the try failed; a deferred try exits 0)
    One {
        /// a queue item (the JSON file under ~/.cache/boring-distill/queue)
        file: std::path::PathBuf,
    },
    /// The 20-minute ingest worker: offer finished sessions to the queue, then drain it into notes
    /// (replaces agents/hermes/ingest-worker.py). stdout stays empty; exit 1 only when it could not
    /// start or crashed
    Worker {
        /// Only drain the queue; offer nothing
        #[arg(long)]
        drain_only: bool,
    },
}

#[derive(Subcommand)]
enum CardCmd {
    /// The weekly card: the week's daily briefs (or the engine's /weekly) as one Block Kit message
    /// to SLACK_CARD_CHANNEL (replaces agents/slack/weekly_card.py)
    Weekly(WeeklyArgs),
    /// The daily 「이름 맞추기」 judgment: a model sorts the door's candidate groups into same name,
    /// common phrase or unsure, one event per group (replaces agents/slack/card_repair_judge.py)
    RepairJudge(RepairJudgeArgs),
    /// The pre-card advice step: picks the day's proposals, rewrites each once for a first-time
    /// reader and stores them as events the card reads back (replaces agents/slack/card_advice_write.py)
    AdviceWrite(RepairJudgeArgs),
    /// The morning card (replaces agents/slack/card.py): posts today's card to SLACK_CARD_CHANNEL
    /// and leaves its ledger; with `--render-only` it draws the card from live reads and prints one
    /// JSON line, writing and posting nothing. The dry run (`CARD_DRY_RUN`) is not ported
    Morning(MorningArgs),
    /// One card button press or 💬 modal submission, from the event file `drudge hook hermes-card`
    /// wrote (replaces the hermes boring-card plugin's handlers). Started detached by the hook
    Press(PressArgs),
    /// The hermes cron entry for one card (replaces agents/hermes/card_runner.py): under the card's
    /// lock and DOOR_RUN_CARD_TIMEOUT, with SLACK_BOT_TOKEN read from $HERMES_HOME/.env, run this
    /// binary's `card <name>` and say one line. Cards: morning-card, weekly-card, repair-judge,
    /// advice-write. Exits 0 only when the card did
    Run(RunArgs),
}

#[derive(clap::Args)]
struct RunArgs {
    /// morning-card, weekly-card, repair-judge or advice-write (another name is the 404 line)
    name: String,
    /// What the line starts with (default `[run-<name>]`)
    #[arg(long)]
    label: Option<String>,
    /// Run this program (first value, then its arguments) as the card, so a test can use a fake
    #[cfg(feature = "test-knobs")]
    #[arg(long, hide = true, allow_hyphen_values = true)]
    child_arg: Vec<String>,
}

impl RunArgs {
    #[cfg(feature = "test-knobs")]
    fn child(&self) -> Option<&[String]> {
        (!self.child_arg.is_empty()).then_some(self.child_arg.as_slice())
    }

    #[cfg(not(feature = "test-knobs"))]
    #[allow(clippy::unused_self)]
    fn child(&self) -> Option<&[String]> {
        None
    }
}

/// `CARD_RENDER_ONLY=1 card.py`, as a flag.
#[derive(clap::Args)]
struct MorningArgs {
    /// Draw today's card and print `{card_chars, fit, left_out_rows, blocks}`; post nothing
    #[arg(long)]
    render_only: bool,
    /// Pin the clock (RFC 3339), so the day a test compares is the same every day
    #[cfg(feature = "test-knobs")]
    #[arg(long, hide = true, value_parser = pinned_clock)]
    now: Option<chrono::DateTime<Utc>>,
}

impl MorningArgs {
    #[cfg(feature = "test-knobs")]
    fn clock(&self) -> drudge::weekly::Clock {
        self.now
            .map_or(drudge::weekly::Clock::Real, drudge::weekly::Clock::Pinned)
    }

    #[cfg(not(feature = "test-knobs"))]
    #[allow(clippy::unused_self)]
    fn clock(&self) -> drudge::weekly::Clock {
        drudge::weekly::Clock::Real
    }
}

/// One button press or modal submission the shell hook wrote to a file.
#[derive(clap::Args)]
struct PressArgs {
    /// The event file (`drudge hook hermes-card` wrote it; it is removed once read)
    file: std::path::PathBuf,
    /// Pin the clock (RFC 3339), so the rows a test compares carry the same time
    #[cfg(feature = "test-knobs")]
    #[arg(long, hide = true, value_parser = pinned_clock)]
    now: Option<chrono::DateTime<Utc>>,
    /// A canned model seat: `reply:<text>` answers, `error:<text>` is a dead call
    #[cfg(feature = "test-knobs")]
    #[arg(long, hide = true)]
    model: Option<String>,
    /// Where the canned seat writes the prompt it was asked
    #[cfg(feature = "test-knobs")]
    #[arg(long, hide = true)]
    model_prompt_out: Option<std::path::PathBuf>,
}

impl PressArgs {
    #[cfg(feature = "test-knobs")]
    fn clock(&self) -> drudge::weekly::Clock {
        self.now
            .map_or(drudge::weekly::Clock::Real, drudge::weekly::Clock::Pinned)
    }

    #[cfg(not(feature = "test-knobs"))]
    #[allow(clippy::unused_self)]
    fn clock(&self) -> drudge::weekly::Clock {
        drudge::weekly::Clock::Real
    }

    #[cfg(feature = "test-knobs")]
    fn seat(&self, env: &drudge::hook::Env) -> drudge::card::press::delegate::Seat {
        let seat = drudge::card::press::delegate::Seat::from_env(env);
        match self.model.as_deref() {
            Some(spec) => seat.with_canned(spec, self.model_prompt_out.clone()),
            None => seat,
        }
    }

    #[cfg(not(feature = "test-knobs"))]
    #[allow(clippy::unused_self)]
    fn seat(&self, env: &drudge::hook::Env) -> drudge::card::press::delegate::Seat {
        drudge::card::press::delegate::Seat::from_env(env)
    }
}

/// Test-only knob, like [`WeeklyArgs`]: a shipped binary has none.
#[derive(clap::Args)]
struct RepairJudgeArgs {
    /// Pin the clock (RFC 3339), so the rows a test compares carry the same time
    #[cfg(feature = "test-knobs")]
    #[arg(long, hide = true, value_parser = pinned_clock)]
    now: Option<chrono::DateTime<Utc>>,
}

impl RepairJudgeArgs {
    #[cfg(feature = "test-knobs")]
    fn clock(&self) -> drudge::weekly::Clock {
        self.now
            .map_or(drudge::weekly::Clock::Real, drudge::weekly::Clock::Pinned)
    }

    #[cfg(not(feature = "test-knobs"))]
    #[allow(clippy::unused_self)]
    fn clock(&self) -> drudge::weekly::Clock {
        drudge::weekly::Clock::Real
    }
}

/// Test-only knobs ride in builds with the `test-knobs` feature; a shipped binary has none.
#[derive(clap::Args)]
struct WeeklyArgs {
    /// Pin the clock (RFC 3339), so a test sees the same ISO week every day
    #[cfg(feature = "test-knobs")]
    #[arg(long, hide = true, value_parser = pinned_clock)]
    now: Option<chrono::DateTime<Utc>>,
    /// Shorten the whole-run budget the 300 s timeout notice stands on
    #[cfg(feature = "test-knobs")]
    #[arg(long, hide = true, value_parser = positive_secs)]
    budget_secs: Option<f64>,
}

#[cfg(feature = "test-knobs")]
fn pinned_clock(raw: &str) -> Result<chrono::DateTime<Utc>, String> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|e| e.to_string())
}

#[cfg(feature = "test-knobs")]
fn positive_secs(raw: &str) -> Result<f64, String> {
    match raw.parse::<f64>() {
        Ok(secs) if secs.is_finite() && secs > 0.0 => Ok(secs),
        _ => Err("must be a positive number of seconds".to_owned()),
    }
}

impl WeeklyArgs {
    #[cfg(feature = "test-knobs")]
    fn clock(&self) -> drudge::weekly::Clock {
        self.now
            .map_or(drudge::weekly::Clock::Real, drudge::weekly::Clock::Pinned)
    }

    #[cfg(not(feature = "test-knobs"))]
    #[allow(clippy::unused_self)]
    fn clock(&self) -> drudge::weekly::Clock {
        drudge::weekly::Clock::Real
    }

    #[cfg(feature = "test-knobs")]
    fn budget(&self) -> std::time::Duration {
        self.budget_secs.map_or(
            std::time::Duration::from_secs(drudge::weekly::GENEROUS_TIMEOUT_S),
            std::time::Duration::from_secs_f64,
        )
    }

    #[cfg(not(feature = "test-knobs"))]
    #[allow(clippy::unused_self)]
    fn budget(&self) -> std::time::Duration {
        std::time::Duration::from_secs(drudge::weekly::GENEROUS_TIMEOUT_S)
    }
}

impl ProbeCmd {
    #[cfg(feature = "test-knobs")]
    fn clock(&self) -> DateTime<Utc> {
        match self {
            Self::DuplicateInjections { now, .. } | Self::Midpoint { now } => {
                now.unwrap_or_else(Utc::now)
            }
            _ => Utc::now(),
        }
    }

    #[cfg(not(feature = "test-knobs"))]
    #[allow(clippy::unused_self)]
    fn clock(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

fn field_arg(raw: &str) -> Result<(String, serde_json::Value), String> {
    drudge::events_cli::parse_field(raw)
}

#[derive(Subcommand)]
enum EventsCmd {
    /// Write one event the way the hooks do: the door's /events, and the spool when it is due
    Record {
        component: String,
        event: String,
        status: String,
        /// key=value; the value is JSON when it parses as JSON, else text
        #[arg(long = "field", value_parser = field_arg)]
        fields: Vec<(String, serde_json::Value)>,
    },
    /// Distill-resolution failures of the last hours (exit 1 when there are any)
    RecentResolutionFailures {
        #[arg(long, default_value_t = 3, allow_negative_numbers = true)]
        max: i64,
        #[arg(long, allow_negative_numbers = true)]
        hours: Option<i64>,
    },
    /// Card button presses that failed in the last hours (exit 1 when there are any, 2 when unreadable)
    RecentCardPressFailures {
        #[arg(long, default_value_t = 3, allow_negative_numbers = true)]
        max: i64,
        #[arg(long, allow_negative_numbers = true)]
        hours: Option<i64>,
    },
    /// Is the CI eval-gate job still running (reads GitHub through `gh`)
    StaleGates,
    /// db | spool | both
    SinkMode,
    /// Spool rows of the kinds the verdict reads, split by its window (reads the spool only)
    VerdictSpoolLoss,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Ttl {
    Pending,
    Retry,
}

#[derive(Subcommand)]
enum ProbeCmd {
    /// First SessionEnd command naming distill-session.py (exit 2 = settings unreadable)
    SessionEndCommand { settings: String },
    /// Marker TTL seconds from boring.json `collect`, env on top
    CollectTtl {
        #[arg(value_enum)]
        which: Ttl,
    },
    /// Id of hermes's morning-card job
    CardJob { jobs: String },
    /// stale/threshold/run lines for the newest card output
    CardJudge {
        /// output file name without .md
        stem: String,
        /// %Y-%m-%dT%H:%M:%S%z; empty or absent = the clock
        now: Option<String>,
    },
    /// Hermes jobs whose last three runs all failed
    CronFailures { jobs: String, output_dir: String },
    /// Absolute paths the Claude hook commands name
    HookPaths { settings: String },
    /// Ledger rows recorded twice: the last 7 days (the alarm) and the verdict window (the record)
    DuplicateInjections {
        /// the ledger file; default $BORING_INJECTION_LEDGER or ~/.cache/boring-distill/injections.jsonl
        ledger: Option<String>,
        /// Pin the clock (RFC 3339): the recorded answers hold only before the verdict window
        #[cfg(feature = "test-knobs")]
        #[arg(long, hide = true, value_parser = pinned_clock)]
        now: Option<DateTime<Utc>>,
    },
    /// The injection verdict's one-time progress gate (reads the engine's /events)
    Midpoint {
        /// Pin the clock (RFC 3339): the real day of `BORING_TODAY`-less cases is recorded
        #[cfg(feature = "test-knobs")]
        #[arg(long, hide = true, value_parser = pinned_clock)]
        now: Option<DateTime<Utc>>,
    },
    /// ok / failed / dead counts of the distill worker's `ingest_queue` events (reads `/events`)
    IngestQueue {
        #[arg(long)]
        url: String,
        #[arg(long)]
        hours: u32,
    },
    /// Hooks of ours registered twice in an agent config
    HookRegistrations {
        #[arg(long)]
        boring_home: String,
    },
    /// Can the uptake scorer see a phrase handed back to it (exit 1 = it is blind)
    UptakeSensitivity {
        /// the ledger file; default $BORING_INJECTION_LEDGER or ~/.cache/boring-distill/injections.jsonl
        ledger: Option<String>,
    },
    /// Does the scorer see uses that are not there (exit 1 = the cross-session rate is too high)
    UptakeSelfCheck { ledger: Option<String> },
    /// Does a phrase survive the transcript reader and the scorer (exit 1 = it does not)
    UptakePipeline { ledger: Option<String> },
}

/// Write what a probe found, as the Python it replaces did: stderr first, then stdout, then exit.
fn finish(outcome: &drudge::hook::Outcome) -> ! {
    use std::io::Write as _;
    let _ = std::io::stderr().write_all(outcome.stderr.as_bytes());
    let _ = std::io::stdout().write_all(outcome.stdout.as_bytes());
    let _ = std::io::stdout().flush();
    std::process::exit(outcome.exit);
}

#[derive(Subcommand)]
enum ReportCmd {
    /// What `drudge curate` would have attached to each new note
    Curate {
        #[arg(long)]
        since_hours: Option<i64>,
        /// engine address (env BORING_URL)
        #[arg(long)]
        url: Option<String>,
    },
    /// What the current and the candidate ranking picked for each past prompt
    RecallRanking {
        #[arg(long)]
        since_hours: Option<i64>,
        /// engine address (env BORING_URL)
        #[arg(long)]
        url: Option<String>,
    },
}

#[derive(Subcommand)]
enum CollectCmd {
    /// Codex sessions under ~/.codex/sessions → the distill queue (COLLECT_LIMIT per run, one lock)
    Codex {
        /// queue the NEWEST session now, ignoring done markers and writing none
        #[arg(long)]
        now: bool,
        /// report the queue, markers and workers instead of distilling
        #[arg(long)]
        status: bool,
        /// with --status: exit 1 unless one scheduler owns the ingestion and no marker is stuck
        #[arg(long, requires = "status")]
        strict: bool,
    },
    /// Claude Code sessions the SessionEnd hook missed → the distill queue (COLLECT_LIMIT per run)
    Claude {
        /// queue the NEWEST session now, ignoring done markers and writing none
        #[arg(long)]
        now: bool,
    },
}

#[derive(Subcommand)]
enum HookCmd {
    /// Recall notes that fit the prompt and inject them (replaces hooks/recall.py)
    Recall,
    /// Inject the standing rules whose trigger words the prompt contains (replaces hooks/rules.py)
    Rules,
    /// SessionStart: leave the repo table its answer for the cwd, then inject the project's
    /// context card and what the owner approved today (replaces
    /// agents/claude-code/session-start-recall.py)
    SessionStart,
    /// SessionEnd / PreCompact: score what the session did with its injections, queue its text
    /// for the ingest worker (replaces agents/claude-code/distill-session.py)
    Distill,
    /// Codex collector's per-session hook: queue a Codex transcript's head and tail for the
    /// ingest worker (replaces agents/codex/distill-session.py)
    CodexDistill,
    /// hermes pre_llm_call shell hook: named notes + recall for Slack turns, as {"context": …}
    /// (replaces the boring-memory plugin)
    HermesMemory,
    /// hermes gateway_platform_event shell hook: a card button or the 💬 modal's submission is
    /// written to a file and handed to a detached `drudge card press`; returns at once
    /// (replaces the boring-card plugin's entry)
    HermesCard,
}

#[derive(Subcommand)]
enum VaultCmd {
    /// vault/wiki/*.md consistency check (schema · frontmatter · wikilink · sources)
    Lint {
        /// vault root path (default: $PWD/vault)
        #[arg(long)]
        vault: Option<String>,
        /// Treat warnings as errors too (exit 2)
        #[arg(long)]
        strict: bool,
    },
    /// vault graph audit (orphan · connected components · superseded)
    Audit {
        /// vault root path (default: $PWD/vault)
        #[arg(long)]
        vault: Option<String>,
        /// Treat warnings as errors too (exit 2)
        #[arg(long)]
        strict: bool,
    },
}

/// `vector-check` on backend=surreal. Doctor reads 「못 잼」 and the exit status: a failed read is
/// an error that says so, never a verdict.
async fn vector_check(store: &store::Store, client: &store::SurrealClient) -> Result<()> {
    const UNREAD: &str = "vector-check 못 잼";
    let marks = client.engine_marks().await.context(UNREAD)?;
    // Equal rows say nothing of whether a search on them answers.
    let faults = client.index_faults().await.context(UNREAD)?;
    for fault in &faults {
        println!("검색 인덱스 어긋남: {fault}");
    }
    if marks.any() {
        let check = client.self_check().await.context(UNREAD)?;
        println!("{}", check.line());
        println!("{}", marks.line());
        anyhow::ensure!(
            !check.unfinished_fill,
            "vector-check: pg 에서 다 옮기지 못한 사본 위에서 엔진이 돎. {}",
            store::WAY_OUT
        );
        anyhow::ensure!(
            check.sound(),
            "vector-check: Surreal 이 위 줄대로 성하지 않음 — 새 기록이 Surreal 에만 있으니 vector-fill 로 덮지 말 것. \
             백업(make backup-db 뒤 make backup-surreal PAIR=<그 .dump>)부터 뜨고 고칠 것"
        );
        anyhow::ensure!(
            faults.is_empty(),
            "vector-check: 행은 맞으나 위 검색 인덱스가 답하지 못함 — 엔진의 다음 sync 가 멈춘 것을 지우고 다시 지음"
        );
        return Ok(());
    }
    let tables = client.compare(store).await.context(UNREAD)?;
    for table in &tables {
        println!("{}", table.line());
    }
    let values = client.claim_row_diff(store).await.context(UNREAD)?;
    println!("{}", values.line());
    let short = client.short_project_tables().await.context(UNREAD)?;
    for table in &short {
        println!("프로젝트 표에 빠진 chunk: {}", table.line());
    }
    // The base tables `SelfCheck::measured` asks for: two empty sides are equal and say nothing.
    let empty: Vec<&str> = tables
        .iter()
        .filter(|t| matches!(t.table, "document" | "chunk" | "claim_row(all)"))
        .filter(|t| t.pg.rows == 0 && t.surreal.rows == 0)
        .map(|t| t.table)
        .collect();
    anyhow::ensure!(
        empty.is_empty(),
        "{UNREAD}: 양쪽 다 빈 표라 견줄 것이 없음 ({})",
        empty.join(", ")
    );
    anyhow::ensure!(
        tables.iter().all(store::FillTable::same) && values.same(),
        "vector-check: pg 와 surreal 이 다름 (엔진이 Surreal 에 직접 쓴 흔적은 없음). 전환 전이면 vector-fill 로 맞춤 \
         (pg 에 없는 행이 있으면 스스로 거절함). 전환한 뒤인데 이 줄이 나오면 Surreal 을 잃은 것이니 백업에서 되살릴 것"
    );
    anyhow::ensure!(
        short.is_empty(),
        "vector-check: pg 와는 같으나 위 프로젝트 표에 행이 빠져 그 프로젝트 검색이 놓침 — vector-fill 이 채움"
    );
    anyhow::ensure!(
        faults.is_empty(),
        "vector-check: 행은 같으나 위 검색 인덱스가 답하지 못함 — vector-fill 이 새로 지음"
    );
    Ok(())
}

#[tokio::main]
#[allow(clippy::too_many_lines)]
async fn main() -> Result<()> {
    // Rejection message vector-only CLI commands return when off (not silent, ROP). The daemon (serve) runs in wiki mode when off.
    const VEC_OFF: &str = "BORING_VECTOR=off — this command requires the vector backend (pgvector). The daemon (serve) runs in wiki-recall mode when off.";

    let cli = Cli::parse();
    // A hook runs on every prompt and must not wait on (or fail with) the engine's own config.
    if let Cmd::Hook { sub } = &cli.cmd {
        use std::io::{Read as _, Write as _};
        let mut stdin = String::new();
        // Python's `json.load(sys.stdin)` failing to read is the same "invalid stdin" path.
        let _ = std::io::stdin().read_to_string(&mut stdin);
        let env = drudge::hook::Env::from_process();
        let outcome = match sub {
            HookCmd::Recall => drudge::hook::recall::run(&stdin, &env).await,
            HookCmd::Rules => drudge::hook::rules::run(&stdin, &env).await,
            HookCmd::SessionStart => drudge::hook::session_start::run(&stdin, &env).await,
            HookCmd::Distill => drudge::hook::distill::run(&stdin, &env).await,
            HookCmd::CodexDistill => drudge::hook::codex_distill::run(&stdin, &env).await,
            HookCmd::HermesMemory => drudge::hook::hermes_memory::run(&stdin, &env).await,
            HookCmd::HermesCard => drudge::hook::hermes_card::run(&stdin, &env).await,
        };
        let _ = std::io::stderr().write_all(outcome.stderr.as_bytes());
        let _ = std::io::stdout().write_all(outcome.stdout.as_bytes());
        let _ = std::io::stdout().flush();
        std::process::exit(outcome.exit);
    }
    // The collectors read boring.json's `collect` block, the session folders and the door's
    // /health; like the hook they must not wait on (or fail with) the engine's own config.
    if let Cmd::Collect { sub } = &cli.cmd {
        let env = drudge::hook::Env::from_process();
        // Each session's line reaches the terminal (or launchd's log) when it happens, so a run
        // that is killed half way has still said what it finished.
        drudge::hook::collect::set_live(true);
        let outcome = match sub {
            CollectCmd::Codex {
                now,
                status,
                strict,
            } => {
                let args = drudge::hook::collect_codex::Args {
                    now: *now,
                    status: *status,
                    strict: *strict,
                };
                drudge::hook::collect_codex::run(args, &env).await
            }
            CollectCmd::Claude { now } => {
                drudge::hook::collect_claude::run(
                    drudge::hook::collect_claude::Args { now: *now },
                    &env,
                )
                .await
            }
        };
        finish(&outcome);
    }
    if let Cmd::Report { sub } = &cli.cmd {
        let env = drudge::hook::Env::from_process();
        let outcome = match sub {
            ReportCmd::Curate { since_hours, url } => {
                drudge::report::curate(&env, url.as_deref(), *since_hours).await
            }
            ReportCmd::RecallRanking { since_hours, url } => {
                drudge::report::recall_ranking(&env, url.as_deref(), *since_hours).await
            }
        };
        finish(&outcome);
    }
    // Doctor's probes read files, the spool and `gh`; like the hook they must not wait on (or fail
    // with) the engine's own config.
    if let Cmd::Events { sub } = &cli.cmd {
        let env = drudge::hook::Env::from_process();
        let outcome = match sub {
            EventsCmd::Record {
                component,
                event,
                status,
                fields,
            } => drudge::events_cli::record(&env, component, event, status, fields).await,
            EventsCmd::RecentResolutionFailures { max, hours } => {
                drudge::events_cli::recent_resolution_failures(&env, *max, *hours).await
            }
            EventsCmd::RecentCardPressFailures { max, hours } => {
                drudge::events_cli::recent_card_press_failures(&env, *max, *hours).await
            }
            EventsCmd::StaleGates => {
                drudge::events_cli::stale_gates(&env, &drudge::events_cli::run_gh, Utc::now())
            }
            EventsCmd::SinkMode => drudge::events_cli::sink_mode(&env),
            EventsCmd::VerdictSpoolLoss => drudge::events_cli::verdict_spool_loss(&env),
        };
        finish(&outcome);
    }
    // A card posts to Slack and reads the vault and the door; like the hook it needs no config.
    if let Cmd::Card { sub } = &cli.cmd {
        let env = drudge::hook::Env::from_process();
        let outcome = match sub {
            CardCmd::Run(args) => {
                drudge::card_run::run(&env, &args.name, args.label.as_deref(), args.child())
            }
            CardCmd::Weekly(args) => drudge::weekly::run(&env, args.clock(), args.budget()).await,
            CardCmd::RepairJudge(args) => drudge::repair_judge::run(&env, args.clock()).await,
            CardCmd::AdviceWrite(args) => drudge::advice_write::run(&env, args.clock()).await,
            CardCmd::Morning(args) if args.render_only => {
                drudge::card::morning::render_only(&env, args.clock()).await
            }
            CardCmd::Morning(args) => drudge::card::post::run(&env, args.clock()).await,
            CardCmd::Press(args) => {
                drudge::card::press::flow::run(&env, &args.file, args.clock(), &args.seat(&env))
                    .await
            }
        };
        finish(&outcome);
    }
    if let Cmd::Distill { sub } = &cli.cmd {
        let env = drudge::hook::Env::from_process();
        let outcome = match sub {
            DistillCmd::One { file } => drudge::distill::one::run(&env, file).await,
            DistillCmd::Worker { drain_only } => {
                let mut out = drudge::hook::Outcome::default();
                out.exit = drudge::worker::tick(&env, *drain_only, &mut out).await;
                out
            }
        };
        finish(&outcome);
    }
    if let Cmd::DoctorProbe { sub } = &cli.cmd {
        use drudge::doctor_probe as probe;
        let env = drudge::hook::Env::from_process();
        let outcome = match sub {
            ProbeCmd::SessionEndCommand { settings } => probe::session_end_command(settings),
            ProbeCmd::CollectTtl { which } => probe::collect_ttl(
                &env,
                match which {
                    Ttl::Pending => "pending",
                    Ttl::Retry => "retry",
                },
            ),
            ProbeCmd::CardJob { jobs } => probe::card_job(jobs),
            ProbeCmd::CardJudge { stem, now } => {
                probe::card_judge(stem, now.as_deref().unwrap_or_default())
            }
            ProbeCmd::CronFailures { jobs, output_dir } => probe::cron_failures(jobs, output_dir),
            ProbeCmd::HookPaths { settings } => probe::hook_paths(settings),
            ProbeCmd::DuplicateInjections { ledger, .. } => {
                #[allow(clippy::cast_precision_loss)]
                let now = sub.clock().timestamp_micros() as f64 / 1e6;
                drudge::ledger_probe::duplicate_injections(&env, ledger.as_deref(), now)
            }
            ProbeCmd::Midpoint { .. } => drudge::midpoint_probe::midpoint(&env, sub.clock()).await,
            ProbeCmd::IngestQueue { url, hours } => {
                drudge::ingest_probe::ingest_queue(url, *hours).await
            }
            ProbeCmd::HookRegistrations { boring_home } => {
                drudge::hook_registrations::hook_registrations(&env, boring_home)
            }
            ProbeCmd::UptakeSensitivity { ledger } => {
                drudge::uptake_probe::sensitivity(&env, ledger.as_deref())
            }
            ProbeCmd::UptakeSelfCheck { ledger } => {
                drudge::uptake_probe::self_check(&env, ledger.as_deref())
            }
            ProbeCmd::UptakePipeline { ledger } => {
                drudge::uptake_probe::pipeline(&env, ledger.as_deref())
            }
        };
        finish(&outcome);
    }
    // BORING_VECTOR: default off = wiki first-class (no Postgres connection, simple). Turn on to enable pgvector (vector+graph).
    // unset/off → don't open Store → start engine/CLI without Postgres. (aligned with the wiki-primary trend)
    let cfg = config::BoringConfig::load(None)?;
    if let Some(notice) = cfg.vector.effective().backend_error {
        eprintln!("[config] {notice}");
    }

    let cmd = match cli.cmd {
        Cmd::CodeSync { repository } => {
            let selected: Vec<_> = cfg
                .code_index
                .sources
                .iter()
                .filter(|source| source.enabled())
                .filter(|source| {
                    repository
                        .as_deref()
                        .is_none_or(|requested| requested == source.id())
                })
                .collect();
            anyhow::ensure!(
                !selected.is_empty(),
                "no enabled code_index source matched{}",
                repository
                    .as_deref()
                    .map_or_else(String::new, |id| format!(" repository '{id}'"))
            );
            let dsn = config::pg_dsn();
            let surreal = match cfg.vector.effective().backend {
                config::VectorBackend::Surreal => Some(store::SurrealClient::new(
                    cfg.vector.surreal.settings(&config::env_set)?,
                )?),
                config::VectorBackend::Pgvector | config::VectorBackend::Unsupported(_) => None,
            };
            // backend=surreal: sync_repository writes Surreal directly; pg stays untouched.
            let mut code_store = code_index::CodeIndexStore::connect(&dsn)?.with_surreal(surreal);
            code_store.initialize().await?;
            for source in selected {
                let report = code_index::sync_repository(&mut code_store, source).await?;
                println!(
                    "code-sync {}: scanned={} changed={} unchanged={} deleted={} parse_errors={}",
                    report.repository_id,
                    report.scanned,
                    report.changed,
                    report.unchanged,
                    report.deleted,
                    report.parse_errors
                );
            }
            return Ok(());
        }
        Cmd::CodeCheck => {
            let surreal = match cfg.vector.effective().backend {
                config::VectorBackend::Surreal => Some(store::SurrealClient::new(
                    cfg.vector.surreal.settings(&config::env_set)?,
                )?),
                config::VectorBackend::Pgvector | config::VectorBackend::Unsupported(_) => None,
            };
            let Some(client) = surreal else {
                println!("backend=pgvector — 해당 없음 (대조는 backend=surreal 일 때만)");
                return Ok(());
            };
            let sources: Vec<_> = cfg
                .code_index
                .sources
                .iter()
                .filter(|source| source.enabled())
                .collect();
            let report = code_index::code_check(client, &config::pg_dsn(), &sources).await?;
            for line in &report.lines {
                println!("{line}");
            }
            anyhow::ensure!(
                report.same,
                "code-check: 디스크 파일과 surreal 의 sha 가 다름 — code-sync 를 다시 돌릴 것"
            );
            return Ok(());
        }
        Cmd::CodeStatus { repository } => {
            let dsn = config::pg_dsn();
            let surreal = match cfg.vector.effective().backend {
                config::VectorBackend::Surreal => Some(store::SurrealClient::new(
                    cfg.vector.surreal.settings(&config::env_set)?,
                )?),
                config::VectorBackend::Pgvector | config::VectorBackend::Unsupported(_) => None,
            };
            let code_store = code_index::CodeIndexStore::connect(&dsn)?.with_surreal(surreal);
            let statuses = code_store.status(repository.as_deref()).await?;
            if let Some(requested) = repository.as_deref() {
                anyhow::ensure!(
                    !statuses.is_empty(),
                    "repository '{requested}' is not present in the code index"
                );
            }
            for status in statuses {
                let synced = DateTime::<Utc>::from(status.last_synced_at);
                println!(
                    "{} ({}) language={} root={} files={} symbols={} relations={} error_files={} parse_errors={} synced={}",
                    status.repository_id,
                    status.name,
                    status.language,
                    status.root_path,
                    status.files,
                    status.symbols,
                    status.relations,
                    status.files_with_errors,
                    status.parse_errors,
                    synced.format("%Y-%m-%dT%H:%M:%SZ")
                );
            }
            return Ok(());
        }
        Cmd::Retention { apply, yes } => {
            let home = std::env::var("HOME").context("HOME is unset; cannot locate ~/.cache")?;
            let places = retention::Places::resolve(&cfg.session_end_source_dirs(), &home);
            let policy = retention::Policy::from_env(&|name| std::env::var(name).ok());
            return retention::run(&places, &policy, retention::Mode { apply, yes });
        }
        Cmd::Steward {
            vault,
            fix,
            yes,
            folder_splits,
            checkout_roots,
        } => {
            let wiki = steward::wiki_dir(vault.as_deref(), &|name| std::env::var(name).ok())?;
            if folder_splits {
                let home = std::env::var("HOME").unwrap_or_default();
                let roots = steward::checkout_roots(&cfg, checkout_roots.as_deref(), &home);
                println!(
                    "{}",
                    steward::folder_splits_line(&cfg, &wiki, roots.as_deref())?
                );
                return Ok(());
            }
            return steward::run(&cfg, &wiki, steward::Mode { fix, yes });
        }
        Cmd::LabelJudge {
            queries,
            hits,
            scan,
            dry_run,
        } => {
            let args = label_judge::Args {
                queries,
                hits,
                scan,
                dry_run,
            };
            let code = label_judge::run(args, &cfg, &drudge::hook::Env::from_process()).await?;
            std::process::exit(code);
        }
        Cmd::Curate { limit } => {
            let env = drudge::hook::Env::from_process();
            finish(&drudge::curate::run(&env, &cfg, limit).await);
        }
        Cmd::EntityApply {
            picks,
            vault,
            dry_run,
        } => {
            let text = std::fs::read_to_string(&picks).with_context(|| format!("read {picks}"))?;
            let parsed = entity_apply::parse_picks(&text)?;
            let wiki = steward::wiki_dir(vault.as_deref(), &|name| std::env::var(name).ok())?;
            let report = entity_apply::run(&parsed, &wiki, entity_apply::Mode::Apply, dry_run)?;
            println!("entity-apply{}", report.line(dry_run));
            anyhow::ensure!(report.failed == 0, "{} note(s) failed", report.failed);
            return Ok(());
        }
        Cmd::EntityRevert {
            picks,
            vault,
            all,
            dry_run,
        } => {
            let wiki = steward::wiki_dir(vault.as_deref(), &|name| std::env::var(name).ok())?;
            let parsed = match (picks.as_deref(), all) {
                (Some(p), false) => entity_apply::parse_picks(
                    &std::fs::read_to_string(p).with_context(|| format!("read {p}"))?,
                )?,
                (None, true) => entity_apply::notes_in(&wiki)?,
                _ => anyhow::bail!("pass either a picks file or --all"),
            };
            let report = entity_apply::run(&parsed, &wiki, entity_apply::Mode::Revert, dry_run)?;
            println!("entity-revert{}", report.line(dry_run));
            anyhow::ensure!(report.failed == 0, "{} note(s) failed", report.failed);
            return Ok(());
        }
        Cmd::Version => {
            // Empty means the build could not resolve a commit (no .git, no BUILD_SHA), which is
            // a different statement from a stale sha and must not be dressed up as one.
            let stamp = env!("BORING_BUILT_FROM");
            if stamp.is_empty() {
                println!("unstamped");
            } else {
                println!("{stamp}");
            }
            return Ok(());
        }
        command => command,
    };

    let vector_on = config::env_set("BORING_VECTOR")
        .is_some_and(|v| matches!(v.to_lowercase().as_str(), "on" | "1" | "true" | "yes"));
    let store: Option<store::Store> = if vector_on {
        let dsn = config::pg_dsn();
        // embed_dim (boring.json) sizes the vector columns — the kernel's only model knob.
        let opened = store::Store::open(&dsn, cfg.embed_dim as usize).await?;
        let route = match cfg.vector.effective().backend {
            config::VectorBackend::Surreal => {
                let settings = cfg.vector.surreal.settings(&config::env_set)?;
                eprintln!(
                    "[vector] backend=surreal ({}); {}",
                    settings.url,
                    config::SURREAL_PINNED_NOTES.join("; ")
                );
                store::VectorRoute::Surreal(store::SurrealClient::new(settings)?)
            }
            config::VectorBackend::Pgvector | config::VectorBackend::Unsupported(_) => {
                store::VectorRoute::Pgvector
            }
        };
        Some(opened.with_vector_route(route))
    } else {
        None
    };

    if matches!(cmd, Cmd::Serve | Cmd::Sync)
        && let Some(store) = &store
        && let Some(client) = store.surreal_client()
    {
        client.require_filled(store).await.context(
            "backend=surreal 의 시작 검사(SurrealDB 의 채움 표시 읽기)에서 멈춤. 아래가 연결 오류면 \
             SurrealDB 를 띄운 뒤(docker compose --profile surreal up -d boring-surreal) 다시 띄움",
        )?;
    }

    match cmd {
        Cmd::Selftest => {
            let store = store.as_ref().context(VEC_OFF)?;
            let ol = llm::Llm::from_config(&cfg);
            let docs = [
                (
                    "doc:rust",
                    "Rust is a systems programming language that delivers memory safety and performance at once.",
                ),
                (
                    "doc:coffee",
                    "Espresso is extracted by forcing hot water through finely ground beans at high pressure.",
                ),
                (
                    "doc:db",
                    "Postgres provides vector search via pgvector and graphs via node/edge tables with recursive CTEs.",
                ),
            ];
            println!("1) embed + store ({} docs)", docs.len());
            for (id, text) in docs {
                let emb = ol.embed(text).await?;
                let front = frontmatter::FrontMatter {
                    origin: "personal".to_owned(),
                    project: "oh-my-boring".to_owned(),
                    source_path: (*id).to_owned(),
                    ..Default::default()
                };
                // The ingest write path, so backend=surreal stores where vector_search reads.
                let mut conn = store.conn().await?;
                let tx = conn.transaction().await.context("begin selftest write")?;
                store
                    .write_note_on(
                        &tx,
                        &front,
                        "selftest",
                        std::time::SystemTime::now(),
                        vec![((*text).to_owned(), emb)],
                    )
                    .await?;
                tx.commit().await.context("commit selftest write")?;
            }

            let query = "how to use vectors and graphs in a database";
            println!("2) query: {query:?}");
            let qe = ol.embed(query).await?;
            let hits = store.vector_search(&qe, 3).await?;
            println!("3) vector search results (top-{}):", hits.len());
            for h in &hits {
                let snip: String = h.content.chars().take(34).collect();
                println!("   [dist={:.4}] {} ({}) — {}", h.dist, h.id, h.origin, snip);
            }
            // GOAL check: the 'db' document must rank first (semantically closest to the query)
            match hits.first() {
                Some(h) if h.id == "doc:db#0" => {
                    println!("✅ ranking correct (doc:db #1) — vector search OK");
                }
                Some(h) => println!("⚠️ #1 is not doc:db: {} — check embedding/distance", h.id),
                None => println!("❌ 0 hits — vector search still failing"),
            }
        }
        Cmd::Stats => {
            let store = store.as_ref().context(VEC_OFF)?;
            println!("knowledge docs: {}", store.count().await?);
        }
        Cmd::Ingest => {
            let store = store.as_ref().context(VEC_OFF)?;
            let ol = llm::Llm::from_config(&cfg);
            let vault_dir = config::env_set("BORING_VAULT_DIR");
            let home_dir = config::env_set("HOME");
            let corpus = [vault_wiki_dir(vault_dir.as_deref(), home_dir.as_deref())?];
            println!("sources: {corpus:?}");
            let s = ingest::run(store, &ol, &cfg, &corpus).await?;
            println!(
                "scanned={} new={} updated={} unchanged={} deleted={} kept_vanished={} skipped={} chunks={}",
                s.scanned,
                s.new,
                s.updated,
                s.unchanged,
                s.deleted,
                s.kept_vanished,
                s.skipped,
                s.chunks
            );
        }
        Cmd::Audit => {
            let store = store.as_ref().context(VEC_OFF)?;
            audit::run(store, cfg.allow_company_origin).await?;
        }
        Cmd::Search { query } => {
            let store = store.as_ref().context(VEC_OFF)?;
            let ol = llm::Llm::from_config(&cfg);
            let hits = retrieve::retrieve(store, &ol, &query, 5, &[], None, None).await?;
            println!("'{query}' → {} hits", hits.len());
            for h in &hits {
                let snip: String = h.content.chars().take(50).collect();
                let kind_label = h.dist_kind.as_str();
                println!(
                    "  [dist={:.4} {kind_label}] [{}/{}] {} — {snip}",
                    h.dist, h.origin, h.project, h.id
                );
            }
        }
        Cmd::Ask { question } => {
            let store = store.as_ref().context(VEC_OFF)?;
            let ol = llm::Llm::from_config(&cfg);
            ask::run(store, &ol, &question, &[], None, None).await?;
        }
        Cmd::Brief => {
            let store = store.as_ref().context(VEC_OFF)?;
            let ol = llm::Llm::from_config(&cfg);
            let (out, _injected) = ask::brief(store, &ol, &[], cfg.note_lang.as_str()).await?;
            println!("{}\n", out.answer);
            if !out.sources.is_empty() {
                println!("sources:");
                for src in &out.sources {
                    println!("  - {src}");
                }
            }
        }
        Cmd::Graph { query } => {
            let store = store.as_ref().context(VEC_OFF)?;
            let ol = llm::Llm::from_config(&cfg);
            graph::run(
                store,
                &ol,
                Some(std::path::Path::new(&vault_wiki_dir(
                    config::env_set("BORING_VAULT_DIR").as_deref(),
                    config::env_set("HOME").as_deref(),
                )?)),
                &query,
            )
            .await?;
        }
        Cmd::Sync => {
            let store = store.as_ref().context(VEC_OFF)?;
            let ol = llm::Llm::from_config(&cfg);
            // Kernel A corpus = the vault's wiki dir (agent-written notes), not raw transcripts.
            let vault_dir = config::env_set("BORING_VAULT_DIR");
            let home_dir = config::env_set("HOME");
            let corpus = [vault_wiki_dir(vault_dir.as_deref(), home_dir.as_deref())?];
            let is = ingest::run(store, &ol, &cfg, &corpus).await?;
            println!(
                "sync: ingest(new={} updated={} deleted={} kept_vanished={} chunks={}) graph(tools={} concepts={} claims={} claims_unchanged={} mentions={} edges={})",
                is.new,
                is.updated,
                is.deleted,
                is.kept_vanished,
                is.chunks,
                is.tools,
                is.concepts,
                is.claims,
                is.claims_unchanged,
                is.mentions,
                is.edges,
            );
            let ss = store.semantic_stats().await?;
            println!(
                "semantic audit: tool {} · concept {} · uses {} · about {}",
                ss.tools, ss.concepts, ss.uses, ss.about
            );
        }
        Cmd::VectorFill {
            discard_surreal_writes,
        } => {
            let store = store.as_ref().context(VEC_OFF)?;
            let settings = cfg.vector.surreal.settings(&config::env_set)?;
            let client = store::SurrealClient::new(settings)?;
            let wipe = if discard_surreal_writes {
                println!("vector-fill: --discard-surreal-writes — 무엇을 잃는지 보지 않고 비움");
                store::Wipe::Anyway
            } else {
                let loss = client
                    .wipe_loss(store)
                    .await
                    .context("vector-fill: 지우면 무엇을 잃는지 못 잼 — 아무것도 안 지움")?;
                println!("{}", loss.line());
                anyhow::ensure!(
                    !loss.blocks(),
                    "vector-fill 거절: Surreal 을 비우고 pg 로 채우면 아래가 사라짐 — 아무것도 안 지움. {}. {}",
                    loss.line(),
                    loss.advice()
                );
                store::Wipe::Unwritten
            };
            println!(
                "vector-fill: 채우는 동안 엔진이 Surreal 에 쓰면 그 기록이 덮임 — 엔진이 backend=surreal 로 떠 있으면 \
                 먼저 멈출 것(docker compose stop boring-drudge)"
            );
            let tables = client.fill_with(store, wipe).await?;
            for table in &tables {
                println!("{}", table.line());
            }
            anyhow::ensure!(
                tables.iter().all(store::FillTable::same),
                "vector-fill: pg 와 surreal 의 행 수 또는 id 집합 해시가 다름. 저장소는 아직 닫혀 있음(backend=surreal 의 \
                 엔진이 뜨지 않음). vector-fill 을 다시 돌리고, 거듭 다르면 설정의 vector.backend 를 pgvector 로 둘 것"
            );
        }
        Cmd::CarryBack {
            apply,
            over_pg_writes,
        } => {
            let store = store.as_ref().context(VEC_OFF)?;
            let settings = cfg.vector.surreal.settings(&config::env_set)?;
            let done = store::SurrealClient::new(settings)?
                .carry_back(
                    store,
                    store::CarryAsk {
                        apply,
                        over_pg_writes,
                    },
                )
                .await?;
            for line in done.lines() {
                println!("{line}");
            }
            if let Some(why) = &done.refused {
                anyhow::ensure!(!apply, "carry-back 거절: {why}. 아무것도 안 씀");
                println!("carry-back: --apply 는 거절됨 — {why}");
            }
        }
        Cmd::VectorCheck => match cfg.vector.effective().backend {
            config::VectorBackend::Surreal => {
                let store = store.as_ref().context(VEC_OFF)?;
                let settings = cfg.vector.surreal.settings(&config::env_set)?;
                let client = store::SurrealClient::new(settings)?;
                vector_check(store, &client).await?;
            }
            config::VectorBackend::Pgvector | config::VectorBackend::Unsupported(_) => {
                println!("backend=pgvector — 해당 없음 (대조는 backend=surreal 일 때만)");
            }
        },
        Cmd::LogCopy => match cfg.vector.effective().backend {
            config::VectorBackend::Surreal => {
                let store = store.as_ref().context(VEC_OFF)?;
                let settings = cfg.vector.surreal.settings(&config::env_set)?;
                let client = store::SurrealClient::new(settings)?;
                let started = std::time::Instant::now();
                for copied in client.copy_logs(store).await? {
                    println!("{}", copied.line());
                }
                println!("pass {} ms", started.elapsed().as_millis());
                let checks = client.check_logs(store).await?;
                for check in &checks {
                    println!("{}", check.line());
                }
                anyhow::ensure!(
                    checks.iter().all(store::LogCheck::same),
                    "log-copy: pg 와 surreal 의 행 수 또는 값이 다름"
                );
            }
            config::VectorBackend::Pgvector | config::VectorBackend::Unsupported(_) => {
                println!("backend=pgvector — 해당 없음 (사본은 backend=surreal 일 때만)");
            }
        },
        Cmd::VectorSwap => match cfg.vector.effective().backend {
            config::VectorBackend::Surreal => {
                let settings = cfg.vector.surreal.settings(&config::env_set)?;
                let swaps = store::SurrealClient::new(settings)?
                    .swap_if_changed()
                    .await?;
                for swap in &swaps {
                    println!("{}", swap.line());
                }
                anyhow::ensure!(
                    !swaps.iter().any(store::Swap::failed),
                    "vector-swap: 실패한 테이블이 있음 — 위 줄 참조"
                );
            }
            config::VectorBackend::Pgvector | config::VectorBackend::Unsupported(_) => {
                println!("backend=pgvector — 해당 없음 (swap 은 backend=surreal 일 때만)");
            }
        },
        Cmd::CodeSync { .. }
        | Cmd::CodeCheck
        | Cmd::CodeStatus { .. }
        | Cmd::Retention { .. }
        | Cmd::Steward { .. }
        | Cmd::LabelJudge { .. }
        | Cmd::Curate { .. }
        | Cmd::Report { .. }
        | Cmd::EntityApply { .. }
        | Cmd::EntityRevert { .. }
        | Cmd::Hook { .. }
        | Cmd::Collect { .. }
        | Cmd::Events { .. }
        | Cmd::Card { .. }
        | Cmd::Distill { .. }
        | Cmd::DoctorProbe { .. }
        | Cmd::Version => {}
        Cmd::Link { vault, full } => {
            let store = store.as_ref().context(VEC_OFF)?;
            let vault_root = vault
                .or_else(|| config::env_set("BORING_VAULT_DIR"))
                .unwrap_or_else(|| {
                    format!(
                        "{}/oh-my-boring/vault",
                        std::env::var("HOME").unwrap_or_default()
                    )
                });
            let n = vault::project_links(store, std::path::Path::new(&vault_root), 6, full).await?;
            println!("graph→obsidian: updated relates_to of {n} wiki notes");
        }
        Cmd::AnchorBackfill { dry_run } => {
            let store = store.as_ref().context(VEC_OFF)?;
            let sources = &cfg.code_index.sources;
            let tally = drudge::anchor_backfill::run(store, sources, dry_run).await?;
            println!("{}", tally.render(dry_run));
            println!("{}", drudge::anchor_backfill::root_line(sources));
        }
        Cmd::Gc => {
            let store = store.as_ref().context(VEC_OFF)?;
            let gc = store.gc_orphans().await?;
            println!(
                "gc orphans — tool: {} · concept: {} · claim nodes: {} · claim edges: {} · total: {}",
                gc.tool,
                gc.concept,
                gc.claim_nodes,
                gc.claim_edges,
                gc.total()
            );
        }
        Cmd::MentionsClear { apply } => {
            let store = store.as_ref().context(VEC_OFF)?;
            let held = store.mention_edge_count().await?;
            if apply {
                let removed = store.clear_mention_edges().await?;
                println!("mentions-clear: deleted {removed} of {held} mentions edges");
            } else {
                println!(
                    "mentions-clear (dry-run): {held} mentions edges would be deleted; pass --apply"
                );
            }
        }
        Cmd::Config => {
            println!(
                "{}",
                serde_json::to_string_pretty(&cfg.settings_view(&config::env_set)?)?
            );
        }
        Cmd::Serve => {
            let ol = llm::Llm::from_config(&cfg);
            // Move store ownership into serve::run — single-process DB owner pattern.
            serve::run(store, ol, cfg).await?;
        }
        Cmd::Compact => {
            let store = store.as_ref().context(VEC_OFF)?;
            let summary = store.compact().await?;
            println!(
                "compact done — vacuum {}ms, reindex {}ms, prune_query_log {}, gc(tool {} concept {} claim nodes {} claim edges {}), skipped_lock_timeout {:?}, total {}ms",
                summary.report.vacuum_ms,
                summary.report.reindex_ms,
                summary.report.prune_query_log,
                summary.report.gc_tool,
                summary.report.gc_concept,
                summary.report.gc_claim_nodes,
                summary.report.gc_claim_edges,
                summary.report.skipped_lock_timeout,
                summary.total_ms,
            );
        }
        Cmd::QueryLog { limit } => {
            let store = store.as_ref().context(VEC_OFF)?;
            let rows = store.recent_queries(limit.clamp(1, 1000)).await?;
            for r in rows {
                let ts = format!("{:?}", r.created_at);
                println!(
                    "[{}] {:<10} {:>5}ms  q={:?}  hits={:?}",
                    ts,
                    r.endpoint,
                    r.latency_ms
                        .map_or_else(|| "?".to_string(), |n| n.to_string()),
                    r.query,
                    if r.hit_paths.is_empty() {
                        r.sources
                    } else {
                        r.hit_paths
                    }
                );
            }
        }
        Cmd::Vault { sub } => {
            let default_vault = format!(
                "{}/oh-my-boring/vault",
                std::env::var("HOME").unwrap_or_default()
            );
            match sub {
                VaultCmd::Lint { vault, strict } => {
                    // Lint does not need Postgres — release the connection.
                    drop(store);
                    let vault_root = std::path::PathBuf::from(vault.unwrap_or(default_vault));
                    let code = vault::run_lint(&vault_root, strict)?;
                    std::process::exit(code);
                }
                VaultCmd::Audit { vault, strict } => {
                    // Audit does not need Postgres either.
                    drop(store);
                    let vault_root = std::path::PathBuf::from(vault.unwrap_or(default_vault));
                    let code = vault::run_audit(&vault_root, strict)?;
                    std::process::exit(code);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use clap::Parser;

    use super::{Cli, Cmd, vault_wiki_dir};

    #[test]
    fn code_index_subcommands_parse_repository_selection() {
        let sync = Cli::try_parse_from(["drudge", "code-sync", "--repository", "widget"]).unwrap();
        assert!(matches!(
            sync.cmd,
            Cmd::CodeSync { repository } if repository.as_deref() == Some("widget")
        ));

        let status = Cli::try_parse_from(["drudge", "code-status"]).unwrap();
        assert!(matches!(status.cmd, Cmd::CodeStatus { repository: None }));
    }

    #[test]
    fn vault_wiki_dir_prefers_explicit_vault() {
        let path = vault_wiki_dir(Some("/srv/boring-vault"), Some("/home/user")).unwrap();
        assert_eq!(path, "/srv/boring-vault/wiki");
    }

    #[test]
    fn vault_wiki_dir_uses_home_default() {
        let path = vault_wiki_dir(None, Some("/home/user")).unwrap();
        assert_eq!(path, "/home/user/oh-my-boring/vault/wiki");
    }

    #[test]
    fn vault_wiki_dir_requires_vault_or_home() {
        let error = vault_wiki_dir(None, None).unwrap_err();
        assert_eq!(
            error.to_string(),
            "BORING_VAULT_DIR and HOME are unset; cannot locate vault/wiki"
        );
    }
}
