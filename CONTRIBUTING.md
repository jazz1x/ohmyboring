# Contributing to ohmyboring

Thanks for considering a contribution. ohmyboring is a self-hosted personal
memory RAG: your Claude Code sessions are distilled into a local, human-readable
wiki and recalled on demand. This guide covers how to build, test, and submit
changes.

## Prerequisites

- **Rust** (edition 2024) with `clippy` and `rustfmt` — the `drudge` engine.
- **Python 3** — the hook and agent adapters (`hooks/`, `agents/`).
- **Docker** + **Docker Compose** — only to run the full stack locally; not
  required to build or pass the gate.

## Build & test

The engine lives in `drudge/`. The mechanical gate is one command:

```bash
make guard
```

`make guard` runs `scripts/guard.sh` — the single source of truth CI calls
(`rust-gate` job), then runs a read-only vault hygiene pass (`scripts/data-steward.py`):

1. `cargo fmt --check` — formatting.
2. `cargo clippy --all-targets -- -D warnings` — lint, with the philosophy
   rules enforced (no `unwrap`/`expect`/`panic`, exhaustive matches, pedantic).
3. `cargo test` — the guardrail tests (stack-free).
4. `python3 -m py_compile` over `agents/`, `hooks/`, `scripts/`, and `data/eval/` —
   syntax; then `ruff` lint + format check (rules in `ruff.toml`).
5. Network-free Python unit tests, then the shell guardrail tests (restore-db,
   `doctor --strict`, verify-llm, morning-card, nightly maintenance).

Run it before every commit; the same checks run in CI, so green locally means
green on the PR.

Install the pre-commit hook to get the fast subset on every commit (fmt, clippy,
ruff, py-compile, and only the `test_*.py` / `test_*.sh` files the commit changed):

```bash
pip install pre-commit && pre-commit install
```

Heavier gates, available locally (all but `verify-llm` also run in CI; `eval` runs there as `eval-gate`):

- `make verify-llm` — provider reachability, configured model ids, and
  embedding dimension check (local only). Run this after changing `boring.json` or LLM docs.
- `make quality` — release acceptance drift gate (MCP tool contract, docs,
  removed dangerous surfaces).
- `make deny` — supply-chain gate (`cargo-deny`: vulnerabilities, licenses,
  duplicate versions).
- `make eval` — behavioral regression gate (needs the stack running).

Do **not** bypass the gate with `git commit --no-verify`. On failure, fix the
root cause rather than papering over the symptom.

## Branch & PR workflow

- **Never push directly to `main`.** Create a feature branch and open a pull
  request. `main` is protected; CI is a required check.
- Keep changes **minimal and surgical** — consistent with the surrounding code.
- Write **[Conventional Commits](https://www.conventionalcommits.org/)**:
  `type(scope): summary` (e.g. `fix(distill): …`, `feat(ingest): …`,
  `chore: …`). PRs are squash-merged, so the PR title becomes the commit.
- Fill in the PR template (background / changes / result / review points).
- A PR must be green on CI before it can merge: the structural gate (includes the
  release `quality_gate` tests), secret scan (gitleaks), supply-chain gate (cargo-deny bans · licenses · sources; RUSTSEC advisories run daily, not on PRs), and
  security scan (trivy), compose-config, docker-build, and the behavioral
  eval-gate.

## Design philosophy

Before non-trivial Rust changes, read the two documents the gate enforces:

- [`drudge/PHILOSOPHY.md`](drudge/PHILOSOPHY.md) — the "why": integrity, ADTs,
  parse-don't-validate, fail-fast, Railway-Oriented Programming, SRP.
- [`drudge/RUST-STYLE.md`](drudge/RUST-STYLE.md) — the "how": the concrete
  rules clippy and review apply.

## Reporting bugs & requesting features

Open an issue using the [bug report](.github/ISSUE_TEMPLATE/bug_report.md) or
[feature request](.github/ISSUE_TEMPLATE/feature_request.md) template. For
security issues, follow [`SECURITY.md`](SECURITY.md) instead of opening a public
issue.

By contributing, you agree that your work is licensed under the project's
[MIT License](LICENSE).
