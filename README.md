# ohmyboring

**English** · [한국어](README.ko.md) · [日本語](README.ja.md)

[![CI](https://github.com/jazz1x/ohmyboring/actions/workflows/ci.yml/badge.svg)](https://github.com/jazz1x/ohmyboring/actions/workflows/ci.yml)
![version](https://img.shields.io/badge/version-0.2.0-blue)
[![License: MIT](https://img.shields.io/badge/license-MIT-green)](LICENSE)
![local LLM](https://img.shields.io/badge/local%20LLM-Ollama%20%7C%20LM%20Studio-000)

**ohmyboring remembers how you solved things.** It turns Claude Code sessions and eligible Codex transcripts into a local, human-readable wiki and brings them back when you ask *"how did I do this last time?"* — it captures how you solved things; recall precision is being measured in the open (`make peek`). **Zero cloud · local LLM friendly.**

```bash
# Fastest — one-liner: clones to ~/oh-my-boring, builds, wires hooks/MCP/workers.
sh -c "$(curl -fsSL https://raw.githubusercontent.com/jazz1x/ohmyboring/main/install.sh)"
```

Or step by step:

```bash
git clone https://github.com/jazz1x/ohmyboring.git ~/oh-my-boring
cd ~/oh-my-boring
make up
make verify-llm     # verify provider, chat model, embedding model, and vector dimension
make doctor         # verify stack, hooks, Codex worker/queue, and latest ingest
make readiness      # strict gate before relying on morning briefs
make collect N=20   # seed the vault from your past Claude Code sessions (fresh clone starts empty)
make ask Q="how did I fix the docker build cache problem?"
```

> A fresh clone has an **empty vault**, so day-1 `make ask` finds nothing. `make collect` backfills your Claude history; after that, Claude sessions auto-accumulate and Codex is picked up by its worker when eligible (see [Feeding it](#feeding-it-ingestion)).

> Requires **Docker**, **uv**, **jq**, **curl**, **git**, **make**, and a local LLM server — **Ollama** or **LM Studio** (or another OpenAI-compatible endpoint). uv fetches the Python version `pyproject.toml` asks for, so the system Python does not matter.
>
> A second clone on the same Mac collides with the first: container names and ports are fixed. See the [Troubleshooting](#troubleshooting) table.

**Pick a local LLM backend:**

- **Ollama** — `make up` starts and pulls models automatically when `llm.provider` is `ollama`. Use `make ollama` to check or start it manually.
- **LM Studio** — start its local server, load one chat model and one embedding model, set `llm.provider` to `lmstudio`, and run `make verify-llm`. ohmyboring checks the exact model ids and embedding dimension before it trusts the setup.

First-run success means:

- `make up` exits 0 and `http://127.0.0.1:7700/health` returns 200.
- `make verify-llm` sees both configured model ids and the actual embedding dimension matches `llm.embed_dim`.
- `make doctor` shows stack, hooks/MCP, worker/queue, and latest ingest state without hidden failures.
- `make readiness` is green before you trust a scheduled morning brief.

---

## What it does

1. **Auto-accumulate** — when a session ends, or when the Codex worker finds an eligible transcript, it becomes a curated markdown note in `vault/wiki`. No manual upkeep.
2. **Markdown-first memory** — plain, human-readable, git-diffable notes. Recall reads them directly.
3. **Local-only** — embedding and synthesis run on your machine via Ollama, LM Studio, or another OpenAI-compatible endpoint. No external APIs or tokens.

Optional **pgvector** accelerator (`BORING_VECTOR=on`) adds similarity search + GraphRAG when scale calls for it.

---

## How I use it day to day

- **Every session starts where the last one stopped.** When a session opens, the `SessionStart` hook injects a card for the project you opened: recent decisions, risks, facts and next steps. Every prompt after that gets up to three past notes that match its wording (`hooks/recall.py`).
- **Settled things are written down the moment they settle.** A decision and its reason, a cause finally named, a rule you stated: the agent saves it with `remember` as one note, and puts what was decided into `claims` (subject, predicate, value, kind) so the registers can serve it.
- **The next session reads before it re-derives.** `next_actions` answers "where were we", `decisions` is checked before deciding something that may already be decided, `recall` before solving a problem that has the shape of an old one.
- **Sessions hand work to each other through notes.** One session writes a handoff note with `remember`; another session (after `/clear`, or a different terminal) reads it back by its note id with `recall`.
- **Mornings start with a summary.** The `brief` and `weekly_brief` tools summarise recent work newest-first, and `make card` sends a morning proposal card to Slack.

---

## Connecting your agent so it improves your work

The engine serves its tools over MCP at `http://localhost:7710/mcp`. This repository's `.mcp.json` registers it for Claude Code; `install.sh` also wires the Claude hooks and the Cursor/Codex MCP entries (see [Wiring the hooks manually](#wiring-the-hooks-manually)).

The loop that makes the memory pay off:

1. **Write** — when something is settled, call `remember` with the complete note and its claims.
2. **Read before re-deriving** — before working something out again, call `recall`, `decisions` or `next_actions`.
3. **Mark what helped** — `verdict` records whether the notes handed to a session were used (`used`) or wrong (`contested`).

Three commands to try first:

```bash
make remember M="We pin the Rust toolchain because a newer clippy broke the build." T="toolchain pin"
make ask Q="why is the Rust toolchain pinned?"
make doctor     # stack, hooks/MCP, worker/queue and latest ingest in one view
```

---

## Storage: pgvector or SurrealDB

- **pgvector is the default and the source of truth** (`vector.backend` = `pgvector`) until you switch. Both need `BORING_VECTOR=on`; the steps below fail without it.
- **To switch to SurrealDB**, rebuild the engine image (`docker compose build boring-drudge`; an older one has no `--discard-surreal-writes`), start SurrealDB with `docker compose --profile surreal up -d boring-surreal`, set `vector.backend` to `surreal`, and fill it once before the engine runs on it:
  1. Stop the engine: `docker compose stop boring-drudge`. What an engine on `surreal` writes during a fill may be lost, and the fill does not always notice: changing a claim or a note that has not been copied yet is answered as a success, writes nothing, and the fill ends well.
  2. Fill: `docker compose run --rm boring-drudge drudge vector-fill`.
  3. Start the engine: `docker compose up -d boring-drudge`. From here on notes, chunks, claims and graph edges are written only to SurrealDB, not to pgvector.
- **After the engine has run on `surreal` even once, the next `vector-fill` refuses**, also when nobody wrote a note: the sync at startup rewrites edges. That is expected, and nothing is emptied. To fill again anyway: stop the engine, run `make backup-db` and then `make backup-surreal PAIR=<the .dump it printed>`, run step 2 with `--discard-surreal-writes` added, start the engine. Notes that have a file in the vault come back with the next sync; what was written only to SurrealDB (your `used`/`contested` verdicts, for one) stays only in that backup unless you first copy it to pgvector with `carry-back --apply`.
- **To go back to pgvector**, copy what only SurrealDB holds before the engine or a sync runs on pgvector:
  1. `docker compose stop boring-drudge`, then `make backup-db` and `make backup-surreal PAIR=<the .dump it printed>`. Leave SurrealDB running.
  2. Set `vector.backend` to `pgvector`.
  3. `docker compose run --rm boring-drudge drudge carry-back` counts, per kind, what it would carry, what is already the same and what it leaves with the reason, and writes nothing. Then add `--apply` to write it in one transaction.
  4. `docker compose up -d boring-drudge`.
  **Keep the engine stopped until `carry-back` ends.** It reads SurrealDB again just before it writes, but something written behind that last read is not carried and the run still ends as written.
  If pgvector was already written again, `--apply` refuses; `--over-pg-writes` leaves out the rows pgvector rewrote and the claims and derived edges of notes it reread or removed; verdict, use, handover, gap and supersedes records are carried for those notes too. Where it cannot tell whether a note was reread, it keeps what pgvector has and prints the note's path. Of the things deleted in SurrealDB, only claims removed by a name merge are deleted in pgvector: a sync keeps the pgvector rows of notes whose files are gone, and `code-sync` rebuilds the code index from disk.
- **`make restore-db` swaps, it does not overwrite**: the engine stops, the dump goes into a second database `boring_restore`, and when that ends well it shows the document counts now and in the backup, and renames it to `boring` once you confirm. A failure leaves `boring` as it was. The database from before stays as `boring_prev`, so the disk needs room for two copies. The script never deletes `boring_prev`, and refuses to restore while it exists. Once you have checked the result, free it with `docker compose --profile vector exec -T boring-postgres dropdb -U boring boring_prev`. To go back instead: `docker compose stop boring-drudge`, then `docker compose --profile vector exec -T boring-postgres psql -U boring -d postgres -1 -c "ALTER DATABASE boring RENAME TO boring_bad_$(date +%s)" -c 'ALTER DATABASE boring_prev RENAME TO boring'`, then `docker compose up -d boring-drudge`.
- **A backup is a pair**: `make backup-db`, then `make backup-surreal PAIR=<that .dump>`. A `.surql` without its `.dump` cannot be restored. To restore both: `docker compose stop boring-drudge`, then `make restore-db FILE=<the .dump>` (with `vector.backend` = `surreal` it leaves the engine stopped), then `make restore-surreal FILE=<the .surql> TARGET=boring-surreal` into an empty SurrealDB, then `docker compose up -d boring-drudge`. To empty SurrealDB: `docker compose --profile surreal stop boring-surreal && mv data/surrealdata data/surrealdata.old && mkdir data/surrealdata && docker compose --profile surreal up -d boring-surreal`.
- **The fill is a copy; step 3 is the switch.** Up to step 2 pgvector is the original. From step 3 on SurrealDB is, and pgvector stays as it was at the fill.
- The SurrealDB query candidate list `ef` defaults to **2000**.

---

## Code sync: how code is stored, linked and used

**Stored.** For each repository listed in `code_index.sources[]` (off unless you add one), `code-sync` parses Rust (`.rs`), Python (`.py`) and shell (`.sh`, `.bash`) files with Tree-sitter and writes them into four tables: repository, file, symbol and relation. Code is never copied into `vault/wiki`.

**Linked.** When a note is saved, every `path/to/file.rs:123` mention in its body becomes an anchor. A claim whose subject or value names that file gets the anchor, and the engine stores a hash of the body of the symbol covering that line (or of the whole file when no line is given). On every scheduled sync the engine hashes those symbols again: if the symbol only moved, the anchor follows it; if its body changed or it disappeared, the claim is marked **stale**.

**Used.** Agents search the code index with `code_search`, read one symbol and what it reaches with `code_symbol`, and check coverage with `code_index_status`. `corpus_status` reports `claims_stale`: how many settled facts point at code that has changed since.

**Limits.** Call, import and reference targets are kept as unresolved text; nothing resolves them to a symbol yet.

---

## Feeding it (ingestion)

Memory gets in four ways — after setup you rarely touch the automatic paths:

| How | Command | When |
| --- | --- | --- |
| **Automatic, on session end** | SessionEnd hook (wired by `install.sh`) | every Claude Code session — `hooks/distill-session.py` distills the transcript and `remember`s it. The paired `UserPromptSubmit` hook (`recall.py`) auto-injects relevant past memory into new prompts: up to three snippets, each carrying the claims its note settled (`RECALL_CLAIMS_PER_HIT`). |
| **Automatic, Codex worker** | host launchd/cron worker (wired by `install.sh`) | Codex has no SessionEnd hook. A host worker scans `~/.codex/sessions/**/*.jsonl` every 20 minutes, skips transcripts still being written, keeps true subagent rollouts out, and stores eligible transcripts through the same `remember` path. If `hermes-agent` is enabled, it also gets a `codex-memory-ingest-worker`. Check both with `make doctor`. |
| **Backfill past sessions** | `make collect [N=20]` | once after install, to seed an otherwise-empty vault from your `~/.claude/projects` history. Newest-first, idempotent (a per-session marker skips already-distilled ones), `N` per run so it never hogs CPU. |
| **Right now, mid-session** | `make distill-now` · `make remember M="…"` | capture something immediately *without* ending the session. `distill-now` queues the **current** transcript and has hermes (`boring-agent`) drain the queue right away, so it needs hermes running; the end-of-session capture still runs afterwards (you may get an early note plus the final one). `remember` saves an explicit note you write yourself. |

### Wiring the hooks manually

`install.sh` does this for you. To redo it (or if you ran with `BORING_WIRE=0`):

```bash
uv run --locked python agents/shared/agent_wiring.py --install \
  --boring-home ~/oh-my-boring --server-name ohmyboring \
  --server-url http://localhost:7710/mcp
```

This installs Claude hooks, Cursor/Codex MCP entries, the Codex host worker, and Hermes cron workers when `hermes-agent` is enabled. Or edit `~/.claude/settings.json` by hand for Claude only: a `SessionEnd` hook running `python3 ~/oh-my-boring/hooks/distill-session.py`, plus the `UserPromptSubmit` and `SessionStart` hooks below.

What the Claude Code hooks call (`agents/shared/agent_wiring.py` installs exactly these four):

| Hook event | Calls | What it does |
| --- | --- | --- |
| `SessionStart` | `agents/claude-code/session-start-recall.py` | injects the recent-context card for the project you opened (guessed from cwd / git remote) |
| `UserPromptSubmit` | `hooks/recall.py` | injects relevant past notes into the prompt |
| `UserPromptSubmit` | `hooks/rules.py` | surfaces your standing rules when their trigger words appear |
| `SessionEnd` | `hooks/distill-session.py` | distills the transcript and saves it with `remember` |

Use `remember` / `recall` as your memory instead of loose `.md` files in the agent's own memory folder: write contracts, decisions and handoffs with `remember`, read them back with `recall`. Before a session runs out of context, save a handoff note with `remember`; the next session gets it back through `SessionStart` or an explicit `recall`.

---

## Viewing your memory

The notes are just markdown, so **open the `vault/` folder as an [Obsidian](https://obsidian.md) vault** — graph view, backlinks, tags, and full-text search come for free. The compiled notes already carry Obsidian-safe `tags` and `[[wiki-00000000001]]` `relates_to` links, so the graph view draws your memory's connections directly (richest with `BORING_VECTOR=on`, which projects the GraphRAG graph into those links). No custom UI to build. Obsidian's own `.obsidian/` workspace folder is gitignored, so your layout stays local and never leaks into git.

Obsidian shows you what the corpus *holds*. To see what it actually **does** — which notes the
recall hook injected into your sessions, how far the retriever reached to find them, and whether
the measurement window is on track — run `make peek` and open <http://127.0.0.1:7788>. It is
read-only, binds to loopback with no flag to change that, never calls a generative endpoint, and
withholds the prose of company-origin notes. Press `?` in the page for the key map, `stop` to shut
it down.

`make peek` shows what the corpus does for you. `make usage` shows what it cost: token and model
usage folded out of the same local transcripts, per day, model, repo, or lane. Fan-out is its own
lane rather than part of the conversation's own total, retries are charged once, and worktrees
fold into their parent repo. It prints and exits — no screen, no network, one cached index so a
rescan is seconds rather than a pass over the whole tree.

---

## Architecture

```mermaid
flowchart LR
  subgraph SRC [sources]
    CC([Claude Code session])
  end
  subgraph WRITE [WRITE · gated]
    D["distill-session.py"] --> REM["remember via ohmyboring"]
  end
  WIKI[("vault/wiki<br/>primary memory")]
  subgraph RD [READ · open]
    ASK([make ask])
    REC([recall.py])
    MCP([MCP recall])
  end
  SRC --> WRITE --> WIKI --> RD
  WIKI -. "BORING_VECTOR=on" .-> PG[("pgvector")]
  PG -. accelerate .-> RD
```

- **Read door** — fast, no LLM. `make ask`, `recall.py`, MCP `recall` read `vault/wiki` directly.
- **Write door** — gated. `distill-session.py` calls the local LLM and writes through ohmyboring's deterministic `remember` MCP tool.
- **Duplicate gate** — duplicate notes are normally skipped; if the same session or a strong rollout copy produces a richer note, `remember` rewrites the same `wiki-00000000001.md` and re-ingests it.

**Who does what (engine, tool, agent).** The split follows `drudge/PHILOSOPHY.md`: block the most wrong states with the least structure (Layer 3, line 54), and reject bad input at the boundary, not deep inside (Layer 2, line 47).
- **Engine** (`drudge`) — deterministic, no LLM: gates, dedup, search, caps and stops live in code, not in a prompt.
- **Tool** (MCP) — the contract between the two: the 25 tools (`remember`, `recall`, …) are what an agent calls.
- **Agent** — judgment: it decides what to write and what to ask, then calls the tools; whatever it hands over is checked by the engine.

### Workflow graph contract

The ingest loop also has a Rust-side workflow graph contract in `drudge/src/workflow.rs`, documented in `drudge/WORKFLOW.md`. It is a typed state graph for session discovery, distillation, resolution verification, repair, `remember`, marker update, event logging, and readiness projection. It is not a second runtime orchestrator: Python hooks/workers still perform host I/O, while Rust owns the closed node/edge vocabulary and graph-shape tests.

---

## Configuration

Policy lives in **`boring.json`** (`make up` creates `config/boring.json` from `boring.example.json` and links it as `./boring.json`):

```json
{
  "$schema": "https://raw.githubusercontent.com/jazz1x/ohmyboring/main/boring.schema.json",
  "schema_version": 2,
  "note_lang": "auto",
  "llm": {
    "provider": "ollama",
    "base_url": "http://host.docker.internal:11434/v1",
    "model": "qwen3:14b",
    "embed_model": "bge-m3",
    "embed_dim": 1024,
    "api_key_env": "BORING_LLM_API_KEY",
    "bootstrap": "auto"
  },
  "repos": [
    {"match": "your-company", "origin": "company", "name": "your-company"},
    {"match": "~/code", "origin": "personal", "name": "mine"}
  ],
  "agents": [
    {"id": "claude-code", "enabled": true, "format": "claude-json", "paths": ["~/.claude/projects"]}
  ]
}
```

| Key | Purpose |
|---|---|
| `note_lang` | `auto` · `ko` · `en` |
| `llm.provider` | `ollama` (pulls models) · `lmstudio` (load in-app, no pull) · `openai-compatible` (vLLM / llama.cpp / remote) |
| `llm.base_url` / `llm.model` | OpenAI-compatible `/v1` endpoint + synthesis model |
| `llm.embed_model` / `llm.embed_dim` | embedding model + its vector dimension (kernel's only model) |
| `llm.bootstrap` | `auto` = bootstrap may start/pull · `manual` = health-check only (you own the server) |
| `repos[]` | path/remote rules → `origin=personal/company/mirror/community` |
| `code_index.sources[]` | explicit source roots for the separate AST code corpus; currently Rust, Python, and shell via Tree-sitter, disabled unless opted in |
| `agents[]` | agent session transcript and adapter configuration; not raw repository/codebase ingestion |
| `allow_company_origin` | boolean, default `false`. `true` = `origin:company` notes (session experience from company work) count as accepted corpus and do not flip the audit "clean" flag; `false` flags them for review. Session experience only — company KB originals stay off-policy |
| `checkout_roots` | list of directories (`~` expanded, depth ≤ 3) holding your git checkouts. The nightly hygiene pass reports projects named after a checkout folder instead of its remote repo. Unset = the check is not run (reported as not scanned, never as zero) |
| `card.note_links` | links shown beside a note id on the morning card, in order; leave a key out to hide it. `obsidian` (`vault`, optional `folder`) · `file` (`folder` = absolute host path, no `~`; `editor` URL scheme, default `vscode`) |
| `embed_model` / `embed_dim` (top level) | deprecated v1 keys (defaults `bge-m3` / `1024`), still honored as a fallback when `llm.embed_model` / `llm.embed_dim` are unset — use the `llm.*` keys |
| `vector.backend` | vector index backend of the engine: `pgvector` (default) or `surreal`. `surreal` reads vectors from the SurrealDB in `vector.surreal` (`url`, `namespace`, `database`, `user`, `password_env`, `ef` = query candidate list, default 2000; start it with `--profile surreal`, fill it with the `vector-fill` command). Fill before the engine starts on `surreal`: from then on documents, chunks, claims and edges are written only to SurrealDB. `vector-fill` empties SurrealDB first, so it refuses when SurrealDB holds what `pgvector` does not (`--discard-surreal-writes` overrides). `vector-check` and doctor compare the two until the engine has written to SurrealDB, then check SurrealDB against itself. `recurrences` stays on `pgvector`; `config_get` and the startup log say both. Any other value does not stop the engine: it runs on `pgvector`, and `config_get` and the startup log say so |

Code is never copied into `vault/wiki`. After enabling a source from `boring.example.json`, run `cargo run --manifest-path drudge/Cargo.toml -- code-sync --repository <id>` and inspect it with `code-status` or the `code_search`, `code_symbol`, and `code_index_status` MCP tools. Tree-sitter records syntax and parse errors; call/import/reference target text remains unresolved until a semantic resolver is added.

**Switching LLM backend** is one config block. `make up` dispatches to `scripts/llm-providers/<provider>.sh` for the right bootstrap.

### Local LLM backends

ohmyboring can connect to any OpenAI-compatible `/v1` server. The two officially supported backends are **Ollama** and **LM Studio**.

#### Ollama

Default in `boring.example.json`. `make up` dispatches to `scripts/llm-providers/ollama.sh`, which ensures Ollama is running and pulls `llm.model` / `llm.embed_model` if needed. Inside the Docker container, use `host.docker.internal` to reach the host Ollama; the default `boring.json` already does this.

Quick check/start:

```bash
make ollama
curl -s http://localhost:11434/api/tags
make verify-llm
```

#### LM Studio

LM Studio works through its OpenAI-compatible `/v1` server. Use `host.docker.internal` in `boring.json` because the Docker container calls back to the host; use `localhost` only for host-side checks and benchmarks.

```json
{
  "llm": {
    "provider": "lmstudio",
    "base_url": "http://host.docker.internal:1234/v1",
    "model": "<exact chat model id from /v1/models>",
    "embed_model": "<exact embedding model id from /v1/models>",
    "embed_dim": 768,
    "api_key_env": "BORING_LLM_API_KEY",
    "bootstrap": "manual"
  }
}
```

Start the LM Studio local server, load one chat model and one embedding model, then verify before `make up`:

```bash
curl -s http://localhost:1234/v1/models | jq -r '.data[].id'
make verify-llm
make up
make doctor
make readiness
```

The model ids must match what LM Studio reports. `make verify-llm` also calls `/v1/embeddings` and checks that the returned vector length matches `llm.embed_dim`. For the current 1024d release path, LM Studio is vector-ready only when it can serve `bge-m3`; `text-embedding-nomic-embed-text-v1.5` is a separate 768d reset/re-index path. See the [LM Studio runbook](docs/runbooks/lmstudio.md) for the full checklist.

`.env` is now only secrets + runtime overrides:

| Variable | Purpose |
|---|---|
| `BORING_VECTOR` | `on` enables pgvector (optional) |
| `BORING_LLM_BASE_URL` / `BORING_LLM_MODEL` | optional runtime override of `llm.base_url` / `llm.model`. Running the `drudge` binary directly on the host? Set `BORING_LLM_BASE_URL=http://localhost:11434/v1` |
| `BORING_LLM_API_KEY` | API key when `llm.api_key_env` points here (auth providers) |
| `DOCKER_BIN` | optional Docker CLI path when GUI/launchd environments do not include Docker in `PATH` |
| `BORING_DISTILL_RESOLUTION` | distillation detail contract: `compact`, `standard`, `evidence` (default), or `forensic`; verifier failures repair once, then block `remember` |
| `DISTILL_CLAMP` | max transcript characters per distill model call, read by the hermes worker; longer sessions are split at turn boundaries and merged into one note. Falls back to `INGEST_CLAMP`, then `12000` |
| `BORING_DISTILL_MAX_CHUNKS` | max chunks distilled per session (`16`); a note that skipped any says `조각 n/m 만 증류함` and why |
| `CODEX_DISTILL_CLAMP` | max characters the Codex hook keeps (head and tail); falls back to `INGEST_CLAMP`, then `12000` |
| `RECALL_CLAIMS_PER_HIT` | how many settled claims ride along with each injected snippet (`2`). A claim is what was decided, what is next, or what bit you — the snippet says what the note is about, these say what it concluded. Measured on a week of real injections: one claim costs 59 characters per hit and two cost 102, against the 840 three snippets already spend, and 54.4% of hits have a second claim to give. `0` turns the handover off |
| `RECALL_RELEVANCE_MAX_DIST` | cosine-distance ceiling used to *measure* how off-topic a recalled hit is (`0.514`). Nothing is ever discarded on it — a scalar cannot separate the two classes (the `data/eval` bands overlap, and `0.514` would have discarded 47.8% of 23 live injections), so recall reports the cost instead of paying it. Only compares `vector_cosine` distances; a `text_rank` hit or one with no distance is never judged by it |
| `BORING_EVENT_LOG` | local NDJSON fallback spool; defaults to `~/.cache/oh-my-boring/events.ndjson` |
| `BORING_EVENT_SINK` | event sink mode: `db` (default), `spool`, or `both`. `db` writes the engine DB first and spools only on failure |
| `BORING_EVENT_SPOOL` | fallback spool policy: `on_failure` (default when DB is enabled), `always`, or `off` |
| `BORING_EVENT_SINK_URL` | optional explicit DB event endpoint; defaults to the door's `/events` (`$BORING_DOOR_URL/events`) |
| `BORING_EVENT_DB_MIRROR` | legacy compatibility alias; `0`/`false`/`off` means `BORING_EVENT_SINK=spool`, `1`/`true`/`on` means `both` |
| `BORING_EVENT_RECENT_HOURS` | recent event window used by `make readiness`; defaults to `24` |
| `BORING_READINESS_NOTE_MAX_HOURS` | newest-note freshness window for briefing readiness; defaults to `48` |
| `BORING_READINESS_PENDING_TTL` | stale `.pending` marker threshold for readiness; falls back to `INGEST_PENDING_TTL`, then `1800` seconds |
| `BORING_READINESS_RETRY_TTL` | stale `.retry` marker threshold for readiness; falls back to `INGEST_RETRY_TTL`, then the pending threshold |
| `BORING_OWNER_TOKEN` | shared secret for owner calls (corrections via `supersedes`, card verdict buttons). The engine, the door, and the card must all see the same value — compose passes it to both containers. Unset = no caller can write as the owner |
| `BORING_DOOR_URL` | where the morning card, the Claude Code SessionStart hook, the event sink, and the briefing find the door. The card requires it. Without it the card refuses to start (exit 2). The hook, the event sink, and the briefing fall back to `http://localhost:7710` (`http://boring-door:7710` inside a container) |
| `SLACK_APP_TOKEN` / `SLACK_BOT_TOKEN` | optional Slack assistant (`make secretary`); the bot token needs the `message.channels` scope — thread replies are how corrections reach memory |

Structured events are emitted by distill, collectors/workers, `doctor`/`readiness`, `guard`, and `eval`. Memory-ingest events carry `workflow=memory_ingest`, `workflow_node`, and `workflow_outcome` fields that mirror the Rust workflow graph contract. Events are stored in the local engine DB first as OpenTelemetry-shaped log records; the NDJSON file is a fallback spool for engine-down cases unless you choose `BORING_EVENT_SINK=spool` or `both`. Use HTTP `/events` (or the `/otel-events` alias) or MCP `events` for the DB view; use `make events` for the DB view with automatic fallback to the file spool.

> **Swapping the embedding model means re-embedding everything.** The synthesis model (`llm.model`) is free to swap, but a new `llm.embed_model` makes every stored vector stale. Follow this procedure even when the dimension stays the same — the system does not block a same-dimension model swap. (Gemini docs, for swaps between Gemini models: "you must re-embed all of your existing data".)
> 1. `make backup-db` (to go back: `make restore-db FILE=…` restores the whole old-model state).
> 2. Change `llm.embed_model` and `llm.embed_dim` in `boring.json`.
> 3. `make reset` → `make up` (re-ingests from the vault) → `make verify-llm`.
>
> **What is lost:** the query log (`query_log`), answer labels (`recall_label`), events (`event_log`), owner-judged edges (`edge` with `judge='owner'`), and claim columns changed while running. These survive only in the step-1 backup file. Common dims: `bge-m3` = 1024 · OpenAI `text-embedding-3-small` = 1536 · `nomic-embed-text` = 768.

### Local model selection

ohmyboring runs two local models: a **synthesis model** for distillation/ask, and an **embedding model** for vector search. The synthesis model can be changed freely; the embedding model can too, but it means re-embedding everything: `make backup-db`, change `llm.embed_model` + `llm.embed_dim`, then `make reset` → `make up` → `make verify-llm` (see the warning above for what is lost).

Below is a same-scale pairing guide by MacBook RAM. If a tier has no viable model in one family, the cell is left empty.

| MacBook RAM | gemma4 (Google) | qwen3 (Alibaba) | Notes |
|------------:|-----------------|-----------------|-------|
| 8 GB | — | `qwen3:4b` | Gemma4 has no practical 8 GB option. |
| 16 GB | `gemma4:12b` | `qwen3:14b` | Closest same-scale dense pair (12B vs 14B). |
| 24 GB | `gemma4:26b-a4b` | `qwen3:30b-a3b` | Same-scale MoE pair. |
| 32 GB | `gemma4:31b` | `qwen3:32b` | Dense flagship pair. |
| 48 GB | `gemma4:31b` | `qwen3:32b` | Same models, with headroom for context/apps. |
| 64 GB+ | — | — | No practical new local pair; `qwen3:235b-a22b` needs ~142 GB disk. |

Benchmark commands:

```bash
# LLM distillation benchmark by RAM tier
make bench-llm                  # default 16 GB tier
make bench-llm-tier TIER=32gb

# Embedding model benchmark (dim / latency / sanity)
make bench-embed
```

Measured on a MacBook Pro (M5 Pro, 48 GB RAM) with local Ollama. The 16 GB tier pair (`gemma4:12b` vs `qwen3:14b`) hits 100% valid JSON, target-language title, 2+ body sections, and clean body in Korean and English; in Japanese `qwen3:14b` occasionally reverts to Korean titles (67% Japanese-title rate on 3 samples) while `gemma4:12b` and `qwen3:8b` stay at 100%. Average latency: `gemma4:12b` ~13–16 s, `qwen3:14b` ~12–18 s, `qwen3:8b` ~6–8 s. `bge-m3` embedding averaged **0.105 s** per text and passed the cosine sanity check.

See [`docs/reports/llm-pair-matrix.md`](docs/reports/llm-pair-matrix.md) for per-language tables, tag sizes, methodology, and LM Studio notes.

### Naming layers

One name per layer — the `ohmyzsh` ↔ `~/.oh-my-zsh` pattern. Only the layer changes, not the thing:

| Layer | Name | Appears in |
|---|---|---|
| Brand / repo / MCP server | `ohmyboring` | repo URL, `.mcp.json`, `--server-name` |
| Install dir / compose project | `~/oh-my-boring` | clone path, `BORING_HOME`, compose project name |
| Engine package / binary | `drudge` | `Cargo.toml`, source, the `drudge` CLI |
| Containers | `boring-*` | `boring-drudge` · `boring-postgres` · `boring-agent` |
| Env-var prefix | `BORING_*` | `BORING_VECTOR` · `BORING_URL` · `BORING_LLM_*` · `BORING_VAULT_DIR` · `BORING_HOME` |

---

## Commands

| Command | Description |
|---|---|
| `make up` | set up + start the ohmyboring engine (hermes-agent joins only if its image exists) |
| `make ollama` | ensure Ollama is running (start in background if needed) |
| `make verify-llm` | verify provider reachability, loaded model ids, and actual embedding dimension |
| `make doctor` | diagnose stack, hooks, latest ingest, and Codex worker/queue status |
| `make readiness` | strict pre-briefing gate; fails on model/embed, hook, container, worker, stale-marker, or freshness findings |
| `make self-verify-check` | evaluate the live self-verification summary against the current stage contract |
| `make ask Q="..."` | one-shot recall + synthesis |
| `make sync` | deterministic re-ingest of the vault |
| `make vault-cleanup-check` | verify vault cleanup contract without rewriting notes |
| `make vault-cleanup-fix` | backup `vault/wiki`, apply safe steward repairs, then verify |
| `make remember M="text"` | write a one-line note |
| `make collect [N=1]` | lazy backfill of past Claude Code sessions |
| `make hermes-build` | clone/build the optional hermes-agent image |
| `make smoke` | end-to-end smoke test |
| `make logs` | engine logs |
| `make events [N=20]` | show recent workflow events from the engine DB, falling back to the local spool |
| `make guard` | fmt + clippy + test + Python py-compile and unit tests + shell guard tests + vault data-steward dry-run |
| `make quality` | release acceptance drift gate |
| `make down` | stop containers |

---

## Usage examples

### Backfill all supported agents

```bash
# Claude Code (default make collect)
make collect N=20

# GitHub Codex (normally handled by the Hermes worker)
make doctor
COLLECT_LIMIT=20 uv run --locked python agents/codex/collect-sessions.py
```

### Daily/weekly consumption

```bash
# Structured context card for the start of a session (works with BORING_VECTOR=off)
curl -s -X POST http://localhost:7710/context \
  -H 'content-type: application/json' \
  -d '{"project":"omb","max_items":5}' | jq .

# Weekly brief (requires BORING_VECTOR=on)
curl -s -X POST http://localhost:7710/weekly \
  -H 'content-type: application/json' \
  -d '{"project":"omb"}' | jq .

# Preview the exact Slack-bound morning brief text
uv run --locked python agents/hermes/briefing.py

# Stalled register — things that have not moved in 7+ days (requires BORING_VECTOR=on)
curl -s -X POST http://localhost:7710/stalled \
  -H 'content-type: application/json' \
  -d '{"project":"omb","older_than_days":7}' | jq .
```

Hermes cron sends briefing script stdout as Slack `mrkdwn` text. `make eval` fixture notes are searchable during the gate but are pruned afterward and excluded from recency/claim briefing surfaces so test corpus entries do not appear in daily or weekly digests.

Keeping records (a suggestion, not a gate):

- Contracts, handoffs and verdicts: save them with `remember` instead of a local `.md` file.
- A new version points at the one before it through `supersedes`.
- If `remember` looks timed out, check the vault for the title before writing again: `rg -l --no-ignore '<part of the title>' vault/wiki`.

### PII / sensitive-data gate

Policy lives in `vault/rules/pii.yaml` and an optional gitignored `vault/rules/pii.local.yaml`:

```yaml
# vault/rules/pii.local.yaml — company-specific shapes, never commit
version: "1.0"
policy:
  default_action: flag
  exemption_marker: "<!-- pii-allow:"
rules:
  - name: internal-ticket
    regex: '\bPROJ-\d{4,}\b'
    action: flag
    severity: warning
    reason: "Internal ticket id"
  - name: staging-password
    regex: '\bstaging[_-]?pass\s*=\s*[^\s]+'
    action: redact
    replacement: "[STAGING-PASS]"
    severity: critical
    reason: "Staging credential"
```

The default policy ships as `vault/rules/pii.yaml` (national-ID numbers and similar shapes); `pii.local.yaml` is merged on top of it. If a rule has no `action` and `default_action` is omitted, the action is `flag`.

A `block` rule rejects the note at `remember` time; a `redact` rule masks matches before saving; a `flag` rule saves the note and adds a `pii-flag` tag. To let a flagged shape through on one line, add the exemption marker on that line:

```markdown
The Jira ticket PROJ-1234 <!-- pii-allow: internal-ticket --> is public.
```

**Secret scrub (no user setting).** Separately from PII rules, `remember` replaces known credential shapes in a note's title and body with `‹REDACTED›`, and the query log gets the same scrub. It covers Slack tokens, `sk-` / `sk-ant-` API keys, AWS `AKIA…` keys, GitHub tokens, Google `AIza…` keys, JWTs, `-----BEGIN … PRIVATE KEY-----` headers, and `api_key` / `secret` / `token` / `password` / `bearer` assignments with a 12+ character value. The list is a constant in the code (`drudge/src/redact.rs`), not a setting: no config key or file turns it off or extends it. To change what it masks, edit `redact.rs` and rebuild. For shapes of your own, use a PII rule above.

**Company-origin split.** `allow_company_origin` (in the gitignored `boring.json`, default `false`) decides what the audit does with `origin:company` notes — session experience from company work. `false`: they are flagged for review and the audit "clean" flag flips. `true`: they count as accepted corpus and the flag stays. With `false` (the default), `company` notes are also left out of the `decisions`, `risks`, `next_actions` and `stalled` registers. It does not block writes. Which notes are `company` comes from the `repos[]` rules in the settings table.

### MCP tool call (raw JSON-RPC)

```bash
curl -s -X POST http://localhost:7710/mcp \
  -H 'content-type: application/json' \
  -d '{
    "jsonrpc": "2.0",
    "id": 1,
    "method": "tools/call",
    "params": {
      "name": "recall",
      "arguments": {
        "query": "docker build cache fix",
        "max_tokens": 1500,
        "max_results": 3,
        "project": "omb",
        "since_hours": 168
      }
    }
  }' | jq .
```

---

## Agent adapters

`agents/` contains the **host-side adapters** that connect external agents to the ohmyboring engine. Every adapter talks to ohmyboring through the same MCP/HTTP surface; none are required.

The old `hooks/` path still works as a set of backward-compatible symlinks, so existing Claude Code `settings.json` entries and cron jobs don't break.

| Adapter | Path | Consumer | Entry point | What it does |
|---|---|---|---|---|
| Claude Code | `agents/claude-code/distill-session.py` | `SessionEnd` / `Stop` hook | Distills a session and calls `remember` |
| Claude Code | `agents/claude-code/session-start-recall.py` | `SessionStart` hook | Loads structured context (`/context`) before the first turn |
| Claude Code | `agents/claude-code/recall.py` | `UserPromptSubmit` hook | Pulls relevant snippets and injects them as prompt context |
| Cursor | `agents/cursor/README.md` | MCP only | `~/.cursor/mcp.json` | Exposes `ohmyboring` as an MCP server |
| Codex | `agents/codex/README.md` | MCP + host worker backfill | `~/.codex/mcp.json` / launchd or cron / `collect-sessions.py` | Exposes `ohmyboring` as an MCP server and backfills eligible Codex sessions; installed workers harvest stable rollout transcripts but skip true subagents |
| hermes-agent | `agents/hermes/` | `hermes cron --script` + MCP | Config-driven cron (`briefing`, `morning-card`, `weekly-card`) + serial backfill workers (`ingest-worker.py`, Codex collector). The card jobs run the cards through `drudge card run` (delivery `local` — the tools post to Slack themselves); hermes cron owns the card schedule (the launchd `com.ohmyboring.morning-card` job was removed on 2026-09-28) |
| scheduler | `agents/schedulers/collect-sessions.py` | cron / launchd / manual | Lazy backfill of older Claude Code sessions |
| shared | `src/ohmyboring/config.py` | imported by adapters | `boring.json` policy loader |
| shared | `agents/shared/agent_wiring.py` | `install.sh` | Idempotently configures hooks/MCP for enabled agents |

### Consumption endpoints

Memory can be reached through HTTP endpoints or the MCP server (`http://localhost:7710/mcp`):

| Endpoint / MCP tool | Purpose | Vector backend |
|---|---|---|
| `POST /context` / `context` | Structured context card: decisions, risks, facts, glossary | not required |
| `POST /next_actions` / `next_actions` | Next-action register: explicit next steps + active blockers | required |
| `POST /stalled` / `stalled` | Stalled register: old next steps and blockers | required |
| `POST /recurrences` / `recurrences` | Recurrence register: recent risk/blocked claims repeating an older one | required |
| `POST /status` / `project_status` | 30 days of a project's notes and nearest current claims — material, not a summary | required |
| `POST /weekly` / `weekly_brief` | Last 7 days across projects | required |
| `POST /decisions` / `decisions` | Decision claims for a project | required |
| `POST /risks` / `risks` | Risk/assumption/blocked claims for a project | required |
| `POST /ask` / `ask` | Direct question answered from memory | not required |
| `POST /search` / `recall` | Raw memory excerpts. Each hit carries `dist` and `dist_kind` (`vector_cosine` or `text_rank`) when the serving path has a comparable number; both are absent on the wiki-recall fallback rather than reporting a score from a third, incomparable scale | not required; semantic search uses vector when enabled |
| `/remember` / `remember` | Store a curated note | — |
| `POST /gap` / `gap` | Record a gap — `session_id`, `query`, `kind` (`missing`·`stale`·`broken`), `handed` (note source_paths; required for `stale`). Records only, never judges; answered by the engine when `DOOR_LINK_WRITER=engine` (the compose default), by the door when `python` | not required |

The door at `127.0.0.1:7710` relays the engine's route table (read at startup from the contract snapshot, so it follows the engine) and answers some routes itself, depending on the `DOOR_*` switches in `docker-compose.yml` (11 of them; `engine` hands a route to the engine and the door proxies it, `python` makes the door answer). With `DOOR_LINK_WRITER=engine` the engine answers `GET`/`POST /repairs/split-subjects` and `POST /gap`, and the door keeps only POST split's row check, reread, and card-row bookkeeping. `DOOR_MEMORY_READER` covers `GET /approved`, `/claim-source`, `/claim-sources`, `/rules`; `DOOR_SEARCH_READER` covers `/projects` and `/search`. `GET /projects?active_days=` is the door's own DB-backed variant. All 11 switches are `engine` in production. The door has no `/run/*` routes — hermes cron runs the card programs itself. Unregistered paths get a 404 — a door, not a catch-all proxy.

### Token budget

Automatic retrieval can explode an agent's context window, so the retrieval surface is budget-aware:

- MCP `recall` and HTTP `/search` accept `max_tokens`, `max_results`, `project`, and `since_hours`.
- MCP `ask` and HTTP `/ask` accept `project` and `since_hours` to narrow retrieval.
- `/context` caps each section at `max_items` (default 5) and needs no vector search.
- `recall.py` caps its prompt-injection context via `RECALL_MAX_TOKENS` / `RECALL_MAX_RESULTS`.
- `recall.py` also scores each hit against `RECALL_RELEVANCE_MAX_DIST` and reports what a filter
  *would* have dropped on stderr. It never discards a hit — there is no enforcement switch; see the
  variable table for why. Enforcement can only return behind a two-sided predicate that clears
  `data/eval` (false_drop 0/22, false_pass ≤ 2/6) in a commit other than the one that tuned it.
- `ask`/`brief` synthesis keeps retrieved context under a fixed character ceiling.

### Other agents

Any MCP-capable agent can use ohmyboring. The repo ships a standard **`.mcp.json`** (root key `mcpServers`) that Claude Code, Cursor, Windsurf, and Claude Desktop read when it is placed in a project directory or user config path:

```json
{ "mcpServers": { "ohmyboring": { "type": "http", "url": "http://localhost:7710/mcp" } } }
```

`install.sh` automatically wires:
- Claude Code hooks in `~/.claude/settings.json`
- Cursor's `~/.cursor/mcp.json` and Codex's `~/.codex/mcp.json` when those agents are enabled in `boring.json`

For other agents, copy the root `.mcp.json` to the appropriate location (e.g. `~/.claude/mcp.json` for Claude Desktop) or use the agent's CLI to add the HTTP MCP server.

(VS Code Copilot uses `.vscode/mcp.json` with the root key `servers`. CLI alt: `claude mcp add --transport http --scope project ohmyboring http://localhost:7710/mcp`. Compose siblings reach it at `http://boring-door:7710/mcp`.)

Available tools (27): `recall`, `neighbors`, `claims`, `entity` (memory retrieval) · `code_search`, `code_symbol`, `code_index_status` (separate AST code corpus) · `ask`, `brief`, `weekly_brief` (generative — run the LLM) · `decisions`, `risks`, `next_actions`, `stalled`, `recurrences`, `project_status` (registers — rows and material, no LLM) · `context`, `corpus_status`, `events`, `config_get` (structured / introspection) · `remember`, `forget`, `classify_repo`, `sync` (write / maintain) · `verdict` (thumbs-up/down on what a session was handed) · `gap` (report a question memory could not answer · `slice_history` (run history of one slice key).

In the default wiki-first mode (`BORING_VECTOR=off`), tools that rely on recency/vector ordering, the graph, or the local event DB return JSON-RPC `-32603` until you set `BORING_VECTOR=on`: `neighbors`, `entity`, `claims`, `corpus_status`, `events`, `brief`, `weekly_brief`, `project_status`, `decisions`, `risks`, `next_actions`, `stalled`, `recurrences`, `verdict`, `gap`, `slice_history`. `recall` and `ask` read `vault/wiki` directly; `context` is callable but returns an empty claim card without the store; `remember`, `forget`, `sync`, `config_get`, `classify_repo`, `code_search`, `code_symbol`, and `code_index_status` do not require vector mode. The three code tools require an enabled `code_index` source and a prior `code-sync`.

- `next_actions` *(requires `BORING_VECTOR=on`)* — next-action register: recent `next` claims and active `blocked` claims synthesized into a short todo/blocker list. Optionally filter by project.
- `stalled` *(requires `BORING_VECTOR=on`)* — stalled register: `next` and `blocked` claims older than `older_than_days` (default 7).
- `recurrences` *(requires `BORING_VECTOR=on`)* — recurrence register: recent `risk`/`blocked` claims whose value sits within cosine distance 0.2 of an older claim from another note, 3+ days earlier ("the same mistake again"). Rows whose predicate only labels are flagged `label_only`.
- `decisions` *(requires `BORING_VECTOR=on`)* — decision register: recent `decision` claims for a project.
- `risks` *(requires `BORING_VECTOR=on`)* — risk register: recent `risk`, `assumption`, and `blocked` claims for a project.
- `neighbors` *(requires `BORING_VECTOR=on`)* — graph traversal from a topic: starts from the note the query names by number (`wiki-NNNN`, no embedding) or else embeds the query and takes the single closest note, then returns `{hit, graph_neighbors, semantic_neighbors, linked, linked_total, linked_truncated, named_not_found}` JSON. `hit` is the entry note; `graph_neighbors` are its project/topic labels and `semantic_neighbors` its shared tool/concept labels — flat strings, not note paths. `linked` lists the notes it names, the notes that name it, and what it replaced or was replaced by (`{path, title, relation: mentions|supersedes, direction: out|in, kind, decision, handoff}`, at most 40; `linked_total` is the full count and `linked_truncated` says a cut was made). `named_not_found` lists the `wiki-NNNN` numbers in the query that no stored note answers to (`[]` when there are none), so a number that is not in the store is never answered silently by another note — `hit` is then the first number that has a note, else the closest note.
- `entity` *(requires `BORING_VECTOR=on`)* — concept lookup, no LLM, same answer on pgvector and Surreal. `name` → the `concept:<slug>` node (slug as in ingest: lowercase, `[a-z0-9]`, `c++`→`cpp`, `c#`→`csharp`, `.net`→`dotnet`) with `note_count`, `recent_notes` and `co_occurring` concepts; an unknown name returns `found:false` with up to 5 `near` names. `source_path` → up to 10 `candidates` (concepts used by ≥2 notes, not yet on the note) ranked by embedding cosine, each with `score`; the caller picks.
- `claims` *(requires `BORING_VECTOR=on`)* — top-k current (non-superseded) `{subject, predicate, value}` decisions near a query.
- `corpus_status` *(requires `BORING_VECTOR=on`)* — KB health snapshot (file/chunk counts, by origin/kind/project, contamination, graph/semantic nodes+edges).
- `events` *(requires `BORING_VECTOR=on`)* — recent workflow/adapter events stored in the DB as OpenTelemetry-shaped records. Filter by component, event, status, run_id, workflow, or since_hours.
- `ask` / `brief` / `weekly_brief` — LLM-running tools. `ask` answers a question with cited sources and works in wiki-first mode; the two briefings require `BORING_VECTOR=on`.
- `project_status` *(requires `BORING_VECTOR=on`)* — a project's last 30 days of notes plus the current claims nearest to it, laid out as-is. It is material, not a summary: the caller summarizes. Set `DOOR_REGISTER_READER=engine` to get the engine's LLM summary back.
- `decisions` / `risks` / `next_actions` / `stalled` / `recurrences` — registers. They return the claim rows themselves, with no LLM in the path: same question, same answer, measured at 0.02s against 119.6s when they still synthesised prose. They require `BORING_VECTOR=on`. When the result is cut, the response says so (`limit_applied`).
- `forget` — closed during the migration: every call is refused and nothing is deleted. Correct a note with `remember` + `supersedes` instead.
  Sync's prune and `scripts/dedup-wiki.py --apply` are stopped too.

Structured tools (`neighbors`, `entity`, `claims`, `corpus_status`, `events`, `config_get`, `code_search`, `code_symbol`, `code_index_status`, `ask`, `brief`, `weekly_brief`, `project_status`, `decisions`, `risks`, `next_actions`, `stalled`, `recurrences`, `context`) return native `structuredContent` (JSON) alongside the text block; prose/ack tools (`recall`, `remember`, `forget`, `sync`, `classify_repo`) return text.

Example MCP call (raw JSON-RPC over HTTP):

```bash
curl -s -X POST http://localhost:7710/mcp \
  -H 'content-type: application/json' \
  -d '{
    "jsonrpc": "2.0",
    "id": 1,
    "method": "tools/call",
    "params": {
      "name": "recall",
      "arguments": {
        "query": "docker build cache fix",
        "max_tokens": 1500,
        "max_results": 3,
        "project": "omb",
        "since_hours": 168
      }
    }
  }' | jq .
```

### Optional: hermes-agent

[hermes-agent](https://hermes-agent.org) is a third-party autonomous supervisor. It can drive Slack, orchestration, and cron-based backfill through ohmyboring's MCP backend. Build the image separately; `make up` picks it up automatically if it exists.

When hermes-agent is enabled in `boring.json`, `make up` wires it automatically:

- Adds `mcp_servers.ohmyboring` to `~/.hermes/config.yaml`
- Installs the canonical `~/.hermes/scripts/briefing.py` (reaches the door via `BORING_DOOR_URL`, default `http://localhost:7710`)
- Validates the connection in `make smoke`

Enable it in `boring.json`:

```json
{
  "id": "hermes-agent",
  "enabled": true,
  "adapter": "cron"
}
```

If you customized `~/.hermes/config.yaml` or `~/.hermes/scripts/briefing.py`, back them up first; `make up` preserves a `.omb-bak` copy before overwriting.

---

## Deployment

| Mode | How |
|---|---|
| **Docker** (default) | `make up` |
| **Native** | `cd drudge && BORING_VAULT_DIR="$PWD/../vault" BORING_HTTP_ADDR=127.0.0.1:7700 cargo run --release -- serve` |

> Native `serve` needs `BORING_VAULT_DIR` — without it `remember` fails with `BORING_VAULT_DIR not set`. It also binds `0.0.0.0:7700` by default; set `BORING_HTTP_ADDR=127.0.0.1:7700` to keep it loopback-only.

---

## Development · guardrails

- SSOT docs: `drudge/{PHILOSOPHY,RUST-STYLE,ENFORCEMENT}.md`
- `make guard` = `rustfmt --check` + `clippy -D warnings` + `cargo test` + Python py-compile and unit tests + shell guard tests + a vault data-steward dry-run
- `make quality` = release acceptance drift gate for MCP tools, vector-mode docs, and removed dangerous surfaces
- CI: `rust-gate` (includes `quality_gate`; unit targets and the Python DB suites against a Postgres service) · `db-gate` (the drudge `tests/` DB suites, run in parallel with `rust-gate`) · `gitleaks` · `cargo-deny` (bans · licenses · sources) · `trivy` · `compose-config` · `docker-build` (builds the image once; `eval-gate` loads it) · `release-build` · `eval-gate`
- Scheduled (not on PRs): `deny-advisories` (cargo-deny advisories, daily) · `db-tests` (the `#[ignore]` pg+surreal suites, daily)
- `unsafe_code = "forbid"`

---

## Troubleshooting

| Symptom | Fix |
|---|---|
| `make up` fails | Check Ollama: `curl -sf http://127.0.0.1:11434/api/tags` |
| LM Studio selected but `make up` fails | Start LM Studio's local server, load the exact chat and embedding model ids from `boring.json`, then run `make verify-llm` |
| Port conflict | `lsof -i :7700 -i :5432 -i :11434` |
| Second `make up` / re-clone fails | Run `make down` first — the containers use fixed names and bind `127.0.0.1:7700` / `:5432`, so a second stack collides with the running one |
| Agent not starting | `BORING_CORE_ONLY=1 make up` runs core-only; hermes image must be built separately |
| Linux: container can't reach host Ollama | On Linux, Ollama binds `127.0.0.1` by default, so the container hits a closed port even though `host.docker.internal` resolves. Bind Ollama to all interfaces (`OLLAMA_HOST=0.0.0.0:11434`, then restart it) and/or allow the docker bridge in the host firewall |
| `embedding dim mismatch` errors | Your `/v1/embeddings` output size does not match `llm.embed_dim` in `boring.json`. To change the model: `make backup-db`, change `llm.embed_model` + `llm.embed_dim` in `boring.json`, then `make reset` → `make up` → `make verify-llm` |
| Healthy? / did the last distill land? | `make doctor` — quick health + last-ingest and Codex worker/queue check |
| Can I rely on tomorrow morning's briefing? | `make readiness` — strict gate; every hook/model/container/ingest finding must pass |
| `make readiness` reports stale markers | Inspect `~/.cache/boring-distill`; stale `.pending`, `.retry`, or `.dead` markers mean autonomous ingest stopped or needs reconciliation before a scheduled briefing is trusted |
| `make readiness` reports a stale newest note | Run or verify ingestion before relying on briefing output; only widen `BORING_READINESS_NOTE_MAX_HOURS` when the briefing window is intentionally longer |
| What failed most recently? | `make events` — recent DB workflow timeline without raw transcripts |

---

## Keeping Ollama alive

`make up` starts Ollama if it isn't running, but if it stops later, the next session ingest will fail.

- Quick check/start: `make ollama`
- Keep it alive across reboots (macOS):
  ```bash
  brew services start ollama
  ```
- Or run it in a persistent terminal: `ollama serve`

## Periodic sync

The engine schedules a deterministic sync every 4 hours, but if you edit `vault/wiki/` by hand or want fresher vector/graph data, run:

```bash
make sync
```

For automatic periodic sync, add a cron job:

```bash
# Every hour
0 * * * * cd ~/oh-my-boring && make sync >/tmp/omb-sync.log 2>&1
```

---

## Directory

```text
oh-my-boring/
├─ drudge/                  # Rust engine
├─ src/ohmyboring/          # Python package (engine ports, door logic)
├─ integrations/            # LangChain · LangGraph · Deep Agents packages
├─ agents/                  # host-side agent adapters
│  ├─ claude-code/          # Claude Code hooks
│  ├─ codex/                # Codex adapter
│  ├─ cursor/               # Cursor adapter
│  ├─ door/                 # the door (:7710)
│  ├─ hermes/               # hermes-agent cron + card entries (run-*.sh)
│  ├─ memory/               # Deep Agents memory store
│  ├─ schedulers/           # cron/launchd backfill
│  ├─ shared/               # policy/config library
│  └─ slack/                # card programs
├─ hooks/                   # backward-compatible symlinks → agents/
├─ scripts/                 # guard.sh · smoke.sh · doctor.sh · …
├─ docs/                    # PRD · RUNBOOK · reports
├─ config/                  # (empty, .gitkeep)
├─ vault/                   # raw → wiki memory
├─ data/                    # Postgres persistence (gitignored)
├─ docker-compose.yml
├─ start.sh
├─ config/boring.json       # policy (created by make up)
├─ boring.json              # link to config/boring.json
└─ Makefile
```

> **Note on vault/wiki IDs:** `wiki-0000.md` is the tracked sample note (shipped with the repo) and the only note with a four-digit ID. Your own notes get eleven-digit IDs, starting at `wiki-00000000001.md`, and are gitignored, so your private content never leaks into git.
>
> **Platform note:** Tested on macOS and Linux. Windows is not officially supported yet because `hooks/` uses symlinks for backward compatibility.
