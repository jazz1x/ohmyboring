#!/usr/bin/env python3
"""Regression tests for agent_wiring.py.

Run: python3 agents/shared/test_agent_wiring.py   (no pytest dependency)

Guards the installer surface that is otherwise only exercised at install time:
  - install() must report failures instead of swallowing them.
  - hermes-agent must not be reported as "unsupported".
"""

import importlib.util
import io
import json
import os
import plistlib
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager, redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import TestCase, mock

# Import the module under test the same way the installed script does.
HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
os.environ.pop("BORING_CONFIG", None)
os.environ.pop("BORING_HOME", None)

import agent_wiring

# wire_hermes asks `docker exec boring-agent` what it can run. No test may reach the real one:
# this fake answers for the whole file, and runs the real probe text against a folder that
# stands in for the container (HERMES_FAKE_CONTAINER; unset = there is no container).
_FAKE_BIN = tempfile.TemporaryDirectory()
(Path(_FAKE_BIN.name) / "docker").write_text(
    "#!/bin/sh\n"
    '[ -n "${HERMES_FAKE_CONTAINER:-}" ] || { echo "Error: No such container: boring-agent" >&2; exit 1; }\n'
    '[ "$1 $2 $3 $4" = "exec boring-agent sh -c" ] || exit 7\n'
    'probe=$(printf %s "$5" | sed "s#/opt/hermes#$HERMES_FAKE_CONTAINER#g; '
    's#/usr/local/bin/drudge#$HERMES_FAKE_CONTAINER/drudge#g")\n'
    'exec sh -c "$probe"\n',
    encoding="utf-8",
)
(Path(_FAKE_BIN.name) / "docker").chmod(0o755)
os.environ["PATH"] = f"{_FAKE_BIN.name}{os.pathsep}{os.environ['PATH']}"
os.environ.pop("HERMES_FAKE_CONTAINER", None)
os.environ.pop("BORING_HERMES_WIRING", None)


def test_install_reports_failure():
    with mock.patch.object(agent_wiring, "wire_claude_code", side_effect=PermissionError("denied")):
        results, failed = agent_wiring.install(["claude-code"], "ohmyboring", {})
    assert failed is True, "install() must return failed=True when a wire raises"
    assert results == [], "no successful result should be returned for a failed agent"


def test_install_returns_success_when_ok():
    with mock.patch.object(
        agent_wiring, "wire_claude_code", return_value={"agent": "claude-code", "changed": False}
    ):
        results, failed = agent_wiring.install(["claude-code"], "ohmyboring", {})
    assert failed is False
    assert len(results) == 1


def test_hermes_agent_calls_wire_hermes():
    """hermes-agent is wired via wire_hermes() (config.yaml + briefing template)."""
    with mock.patch.object(
        agent_wiring, "wire_hermes", return_value={"agent": "hermes-agent", "changed": False}
    ) as mock_wire:
        results, failed = agent_wiring.install(["hermes-agent"], "ohmyboring", {})
    assert failed is False
    assert len(results) == 1
    assert mock_wire.called is True


def test_codex_calls_wire_codex():
    """codex wiring includes MCP config plus the host collector worker."""
    with mock.patch.object(
        agent_wiring,
        "wire_codex",
        return_value={
            "agent": "codex",
            "path": "~/.codex/mcp.json",
            "changed": False,
            "worker_kind": "launchd",
            "worker_path": "~/Library/LaunchAgents/com.ohmyboring.codex-ingest.plist",
            "worker_loaded": True,
        },
    ) as mock_wire:
        results, failed = agent_wiring.install(["codex"], "ohmyboring", {})
    assert failed is False
    assert len(results) == 1
    assert mock_wire.called is True


def test_unsupported_agent_is_skipped_without_failure():
    results, failed = agent_wiring.install(["nonexistent-agent"], "ohmyboring", {})
    assert failed is False
    assert results == []


def test_kimi_in_enabled_agents_writes_nothing_and_does_not_fail():
    """A leftover "kimi" in boring.json is skipped: no ~/.kimi-code written, install not failed.
    Control: claude-code in the same call is still wired."""
    with tempfile.TemporaryDirectory() as home:
        with (
            mock.patch.dict(os.environ, {"HOME": home}),
            mock.patch.object(agent_wiring.boring_config, "load", return_value={}),
            redirect_stderr(io.StringIO()),
        ):
            results, failed = agent_wiring.install(["kimi", "claude-code"], "ohmyboring", {})
        assert failed is False
        assert [r["agent"] for r in results] == ["claude-code"]
        assert not (Path(home) / ".kimi-code").exists()
        assert (Path(home) / ".claude" / "settings.json").exists(), "claude-code must still be wired"


def test_settings_path_override():
    """boring.json settings_path wins over the hardcoded default."""
    custom = Path(os.path.expanduser("~/custom-claude-settings.json"))
    cfg = {
        "agents": [
            {
                "id": "claude-code",
                "enabled": True,
                "settings_path": str(custom),
            }
        ]
    }
    with mock.patch.object(agent_wiring.boring_config, "load", return_value=cfg):
        assert agent_wiring._agent_path("claude-code") == custom


def test_default_path_when_no_override():
    """When settings_path is absent, the per-agent default is used."""
    with mock.patch.object(agent_wiring.boring_config, "load", return_value={}):
        assert agent_wiring._agent_path("claude-code") == Path(os.path.expanduser("~/.claude/settings.json"))


def test_install_default_addresses_point_at_the_door():
    """Slice 2 — every MCP address the installer defaults to is the door (:7710), never the
    engine's direct port (:7700): the host default server and the --server-url fallback
    (hermes' own URL is pinned in test_wire_hermes_installs_the_plugins_and_enables_them)."""
    assert agent_wiring.DEFAULT_MCP_SERVER == {"type": "http", "url": "http://localhost:7710/mcp"}
    captured = {}

    def fake_install(enabled_agents, server_name, server_config, boring_home=None):
        captured["server"] = server_config
        return [], False

    with (
        mock.patch.object(agent_wiring.boring_config, "load", return_value={"agents": []}),
        mock.patch.object(agent_wiring, "install", fake_install),
        mock.patch.object(sys, "argv", ["agent_wiring.py", "--install"]),
    ):
        agent_wiring.main()
    assert captured["server"] == {"type": "http", "url": "http://localhost:7710/mcp"}


def test_wire_claude_code_adds_session_start():
    """Claude Code wiring adds a SessionStart recall hook alongside existing hooks."""
    with tempfile.TemporaryDirectory() as d:
        settings = Path(d) / "settings.json"
        # No host binary: the SessionStart hook is the Python script, whatever this machine built.
        home = _fake_checkout(Path(d) / "home")
        (home / "drudge" / "target" / "release" / "drudge").unlink()
        with mock.patch.object(agent_wiring, "BORING_HOME", str(home)), redirect_stderr(io.StringIO()):
            result = agent_wiring.wire_claude_code(settings)
        assert result["changed"] is True
        data = json.loads(settings.read_text(encoding="utf-8"))
        hooks = data.get("hooks", {})
        assert "SessionStart" in hooks
        commands = [h.get("command") for group in hooks["SessionStart"] for h in group.get("hooks", [])]
        assert any("session-start-recall.py" in c for c in commands)


def test_the_same_script_under_a_different_path_spelling_is_not_wired_twice():
    """Recall ran twice on every prompt because two spellings looked like two hooks.

    `/opt/homebrew/bin/python3 ~/oh-my-boring/hooks/recall.py` and
    `python3 <repo>/hooks/recall.py` are the same file: one goes through a symlinked install
    directory and names the interpreter by absolute path. The old substring comparison saw two
    different strings and registered both, so every prompt wrote two identical ledger rows and
    `total_prompts` -- a pre-registered sample floor -- counted double.
    """
    with tempfile.TemporaryDirectory() as d:
        repo = Path(d) / "oh-my-boring"
        (repo / "hooks").mkdir(parents=True)
        (repo / "hooks" / "recall.py").write_text("# recall\n", encoding="utf-8")
        link = Path(d) / "linked"
        link.symlink_to(repo)

        settings = {
            "hooks": {
                "UserPromptSubmit": [
                    {
                        "matcher": "",
                        "hooks": [
                            {
                                "type": "command",
                                "command": f"/opt/homebrew/bin/python3 {link}/hooks/recall.py",
                            }
                        ],
                    }
                ]
            }
        }

        assert agent_wiring._already_wired(settings, f"python3 {repo}/hooks/recall.py")
        # A different script of ours must still be seen as missing.
        assert not agent_wiring._already_wired(settings, f"python3 {repo}/hooks/distill-session.py")


def test_existing_duplicate_registrations_are_collapsed():
    """Stopping new duplicates is not enough — the machines that already have them keep them."""
    with tempfile.TemporaryDirectory() as d:
        repo = Path(d) / "oh-my-boring"
        (repo / "hooks").mkdir(parents=True)
        (repo / "hooks" / "recall.py").write_text("# recall\n", encoding="utf-8")
        link = Path(d) / "linked"
        link.symlink_to(repo)
        ours = f"python3 {repo}/hooks/recall.py"

        # The foreign hook is registered twice on purpose. Somebody else's duplicate is their
        # business; an installer that tidies the whole file would silently delete a hook it was
        # never asked about, and this is the user's live settings.json.
        settings = {
            "hooks": {
                "UserPromptSubmit": [
                    {
                        "matcher": "",
                        "hooks": [
                            {"type": "command", "command": f"python3 {link}/hooks/recall.py"},
                            {"type": "command", "command": "/other/unrelated-hook.sh"},
                        ],
                    },
                    {
                        "matcher": "",
                        "hooks": [
                            {"type": "command", "command": ours},
                            {"type": "command", "command": "/other/unrelated-hook.sh"},
                        ],
                    },
                ]
            }
        }

        removed = agent_wiring._drop_duplicate_hooks(settings, (ours,))

        assert removed == 1, removed
        commands = [h["command"] for g in settings["hooks"]["UserPromptSubmit"] for h in g["hooks"]]
        assert commands.count(f"python3 {link}/hooks/recall.py") == 1, commands
        assert ours not in commands, "the first registration wins; the later copy goes"
        assert commands.count("/other/unrelated-hook.sh") == 2, (
            "a hook we do not own keeps both registrations, duplicate or not"
        )


def test_wire_hermes_adds_hint_and_weekly():
    """Fresh Hermes wiring installs importable briefing scripts and config."""
    with (
        tempfile.TemporaryDirectory() as d,
        mock.patch.object(
            agent_wiring, "_sync_hermes_cron_jobs", return_value={"changed": False, "jobs_count": 3}
        ) as mock_cron,
    ):
        fake_home = Path(d) / "home"

        def fake_expanduser(value):
            if value == "~":
                return str(fake_home)
            if value.startswith("~/"):
                return str(fake_home / value[2:])
            return value

        home = Path(d) / "omb"
        scripts = home / "agents" / "hermes"
        scripts.mkdir(parents=True)
        (scripts / "briefing.py").write_text(
            "import slack_briefing\nDEPENDENCY_PATH = slack_briefing.__file__\n",
            encoding="utf-8",
        )
        (scripts / "slack_briefing.py").write_text('BRIEFING_DEPENDENCY = "installed"\n', encoding="utf-8")
        (scripts / "weekly-briefing.py").write_text("# stub", encoding="utf-8")
        (scripts / "codex-collect-sessions.py").write_text("# stub", encoding="utf-8")
        (scripts / "ingest-worker.py").write_text("# stub", encoding="utf-8")
        # Real shell, not valid Python: the installer must not try to read its imports.
        (scripts / "run-morning-card.sh").write_text(
            "#!/usr/bin/env bash\nexec /usr/local/bin/drudge card run morning-card\n", encoding="utf-8"
        )
        (scripts / "run-weekly-card.sh").write_text("# stub", encoding="utf-8")
        (scripts / "run-repair-judge.sh").write_text("# stub", encoding="utf-8")
        (scripts / "run-advice-write.sh").write_text("# stub", encoding="utf-8")
        (scripts / "run-curate.sh").write_text("# stub", encoding="utf-8")
        (scripts / "run-ingest-worker.sh").write_text("# stub", encoding="utf-8")
        card_plugin = scripts / "plugins" / "boring-card"
        card_plugin.mkdir(parents=True)
        (card_plugin / "plugin.yaml").write_text("name: boring-card\n", encoding="utf-8")
        (card_plugin / "__init__.py").write_text("# stub", encoding="utf-8")
        memory_plugin = scripts / "plugins" / "boring-memory"
        memory_plugin.mkdir(parents=True)
        (memory_plugin / "plugin.yaml").write_text("name: boring-memory\n", encoding="utf-8")
        (memory_plugin / "__init__.py").write_text("# stub", encoding="utf-8")
        installed_scripts = fake_home / ".hermes" / "scripts"
        installed_slack_briefing = installed_scripts / "slack_briefing.py"
        assert not installed_scripts.exists()
        cfg = Path(d) / "config.yaml"
        with mock.patch.object(agent_wiring.os.path, "expanduser", side_effect=fake_expanduser):
            result = agent_wiring.wire_hermes(cfg, boring_home=str(home))
        assert result["changed"] is True
        text = cfg.read_text(encoding="utf-8")
        assert "environment_hint:" in text
        assert "ohmyboring/context" in text
        assert installed_slack_briefing.exists()
        imported = subprocess.run(
            [
                sys.executable,
                "-I",
                "-c",
                "import sys; sys.path.insert(0, sys.argv[1]); import briefing; "
                "print(briefing.DEPENDENCY_PATH)",
                str(installed_scripts),
            ],
            capture_output=True,
            text=True,
        )
        assert imported.returncode == 0, imported.stderr
        assert imported.stderr == ""
        assert Path(imported.stdout.strip()).resolve() == installed_slack_briefing.resolve()
        assert (fake_home / ".hermes" / "scripts" / "weekly-briefing.py").exists()
        assert (fake_home / ".hermes" / "scripts" / "codex-collect-sessions.py").exists()
        assert (fake_home / ".hermes" / "scripts" / "run-morning-card.sh").exists()
        assert (fake_home / ".hermes" / "scripts" / "run-weekly-card.sh").exists()
        assert (fake_home / ".hermes" / "scripts" / "run-advice-write.sh").exists()
        assert (fake_home / ".hermes" / "scripts" / "run-repair-judge.sh").exists()
        assert mock_cron.called is True


def test_install_hermes_briefing_backs_up_existing_scripts():
    """Briefing installation preserves the prior scripts as backups."""
    with tempfile.TemporaryDirectory() as d:
        fake_home = Path(d) / "home"
        source_dir = Path(d) / "omb" / "agents" / "hermes"
        source_dir.mkdir(parents=True)
        for name in agent_wiring._HERMES_ENTRY_SCRIPT_NAMES:
            (source_dir / name).write_text(f"# new {name}\n", encoding="utf-8")

        installed_scripts = fake_home / ".hermes" / "scripts"
        installed_scripts.mkdir(parents=True)
        for name in agent_wiring._HERMES_ENTRY_SCRIPT_NAMES:
            (installed_scripts / name).write_text(f"# old {name}\n", encoding="utf-8")

        def fake_expanduser(value):
            if value.startswith("~/"):
                return str(fake_home / value[2:])
            return value

        sources = agent_wiring._hermes_briefing_sources(str(Path(d) / "omb"))
        with mock.patch.object(agent_wiring.os.path, "expanduser", side_effect=fake_expanduser):
            agent_wiring._install_hermes_briefing(sources)

        assert sources, "installer resolved nothing to copy"
        for src in sources:
            installed = installed_scripts / src.name
            assert installed.read_text(encoding="utf-8") == f"# new {src.name}\n"
            assert Path(str(installed) + ".omb-bak").read_text(encoding="utf-8") == f"# old {src.name}\n"


def test_real_hermes_entry_scripts_ship_every_module_they_import():
    """The shipped scripts must not import a sibling the installer leaves behind.

    Deliberately run against the repo's own files rather than stubs. The defect this guards
    against was invisible to the stub fixtures: `weekly-briefing.py` imported `weekly_trend`,
    the installer copied neither, and the fixture wrote `# stub` in place of the real file, so
    the import that would have failed in production was never in the test's reach.
    """
    repo = HERE.parent.parent
    src_dir = repo / "agents" / "hermes"
    shared_dir = repo / "agents" / "shared"
    installed = {src.name for src in agent_wiring._hermes_briefing_sources(str(repo))}
    installed |= set(agent_wiring._HERMES_SEPARATELY_INSTALLED)

    for name in agent_wiring._HERMES_ENTRY_SCRIPT_NAMES:
        assert name in installed, f"{name} is an entry the installer never copies"
        if not name.endswith(".py"):
            continue
        for dep in agent_wiring._local_module_deps(src_dir / name, (shared_dir,)):
            assert dep.name in installed, (
                f"{name} imports {dep.name}, which the installer never copies to ~/.hermes/scripts"
            )


def test_hermes_scripts_ship_the_measurement_modules_the_briefing_notices_import_lazily():
    """ohmyboring.briefing.notices imports label_core and verdict_core inside its functions, and the
    dependency scan skips the ohmyboring package — so a briefing entry that stops naming them
    would ship a ~/.hermes/scripts where the morning notice dies on ImportError."""
    repo = HERE.parent.parent
    shipped = {src.name for src in agent_wiring._hermes_briefing_sources(str(repo))}
    assert {"label_core.py", "verdict_core.py", "vault_note.py"} <= shipped, shipped
    assert not {"slack_briefing.py", "weekly_trend.py", "slack_post.py"} & shipped, shipped


def test_local_deps_are_transitive_and_reach_the_shared_dir():
    """Deps of deps ship; a shared-dir module ships; stdlib does not; a vanished one raises."""
    with tempfile.TemporaryDirectory() as d:
        src_dir = Path(d) / "hermes"
        shared_dir = Path(d) / "shared"
        src_dir.mkdir()
        shared_dir.mkdir()
        (src_dir / "entry.py").write_text(
            "import json\nfrom middle import thing\nimport floors\n", encoding="utf-8"
        )
        (src_dir / "middle.py").write_text("import leaf\nthing = leaf\n", encoding="utf-8")
        (src_dir / "leaf.py").write_text("value = 1\n", encoding="utf-8")
        # Lives beside the host tooling, not the briefing -- a measurement floor must not be
        # copied into the renderer just because the two sit in different folders.
        (shared_dir / "floors.py").write_text("MIN_COMPARED = 20\n", encoding="utf-8")

        deps = agent_wiring._local_module_deps(src_dir / "entry.py", (shared_dir,))

        assert deps == {
            src_dir / "middle.py",
            src_dir / "leaf.py",
            shared_dir / "floors.py",
        }, deps

        (shared_dir / "floors.py").unlink()
        try:
            agent_wiring._local_module_deps(src_dir / "entry.py", (shared_dir,))
        except FileNotFoundError as exc:
            assert "floors.py" in str(exc), exc
        else:
            raise AssertionError("a missing module must abort the install")


def test_local_deps_skip_the_ohmyboring_package_but_still_raise_for_missing_flat_modules():
    """hermes scripts reach the engine client through the ohmyboring package now: the container's
    PYTHONPATH provides it, so the collector must not try to copy it flat — while a genuinely
    missing flat module still aborts the install (the control the old guarantee depends on)."""
    with tempfile.TemporaryDirectory() as d:
        src_dir = Path(d) / "hermes"
        shared_dir = Path(d) / "shared"
        src_dir.mkdir()
        shared_dir.mkdir()
        (src_dir / "entry.py").write_text(
            "import json\nfrom ohmyboring.adapters.engine import DrudgeClient\n",
            encoding="utf-8",
        )

        assert agent_wiring._local_module_deps(src_dir / "entry.py", (shared_dir,)) == set()

        (src_dir / "entry.py").write_text("import vanished\n", encoding="utf-8")
        try:
            agent_wiring._local_module_deps(src_dir / "entry.py", (shared_dir,))
        except FileNotFoundError as exc:
            assert "vanished.py" in str(exc), exc
        else:
            raise AssertionError("a missing flat module must still abort the install")


def test_wire_hermes_missing_slack_briefing_has_no_side_effects():
    """Missing slack_briefing aborts before config backup or script installation."""
    with tempfile.TemporaryDirectory() as d:
        fake_home = Path(d) / "home"
        source_dir = Path(d) / "omb" / "agents" / "hermes"
        source_dir.mkdir(parents=True)
        # The entry points are all present; the module one of them imports is not.
        (source_dir / "briefing.py").write_text("import slack_briefing\n", encoding="utf-8")
        (source_dir / "weekly-briefing.py").write_text("# stub\n", encoding="utf-8")
        (source_dir / "codex-collect-sessions.py").write_text("# stub\n", encoding="utf-8")
        (source_dir / "ingest-worker.py").write_text("# stub\n", encoding="utf-8")
        (source_dir / "run-morning-card.sh").write_text("# stub\n", encoding="utf-8")
        (source_dir / "run-weekly-card.sh").write_text("# stub\n", encoding="utf-8")
        (source_dir / "run-repair-judge.sh").write_text("# stub\n", encoding="utf-8")
        (source_dir / "run-advice-write.sh").write_text("# stub\n", encoding="utf-8")
        (source_dir / "run-curate.sh").write_text("# stub\n", encoding="utf-8")
        (source_dir / "run-ingest-worker.sh").write_text("# stub\n", encoding="utf-8")
        card_plugin = source_dir / "plugins" / "boring-card"
        card_plugin.mkdir(parents=True)
        (card_plugin / "plugin.yaml").write_text("name: boring-card\n", encoding="utf-8")
        (card_plugin / "__init__.py").write_text("# stub\n", encoding="utf-8")
        cfg = Path(d) / "config.yaml"
        original = b"agent:\n  environment_hint: 'keep exactly'\n"
        cfg.write_bytes(original)

        def fake_expanduser(value):
            if value.startswith("~/"):
                return str(fake_home / value[2:])
            return value

        with (
            mock.patch.object(agent_wiring.os.path, "expanduser", side_effect=fake_expanduser),
            TestCase().assertRaisesRegex(FileNotFoundError, "slack_briefing.py"),
        ):
            agent_wiring.wire_hermes(cfg, boring_home=str(Path(d) / "omb"))

        assert cfg.read_bytes() == original
        assert not Path(str(cfg) + ".omb-bak").exists()
        assert not (fake_home / ".hermes" / "scripts").exists()


def test_enable_hermes_plugin_appends_to_the_enabled_list():
    """boring-card lands in plugins.enabled next to the plugins already there."""
    text = "plugins:\n  enabled:\n    - orca-status\nmcp_servers:\n  ohmyboring:\n    url: http://x\n"
    out, changed = agent_wiring._enable_hermes_plugin(text, "boring-card")
    assert changed is True
    assert "    - orca-status\n    - boring-card\n" in out


def test_enable_hermes_plugin_is_idempotent():
    text = "plugins:\n  enabled:\n    - orca-status\n    - boring-card\n"
    out, changed = agent_wiring._enable_hermes_plugin(text, "boring-card")
    assert changed is False
    assert out == text


def test_enable_hermes_plugin_leaves_everything_outside_the_list_byte_identical():
    """This installer once round-tripped config.yaml through a YAML library and rewrapped the
    file's multi-line scalars — so the enabled list is edited as text and the rest of the
    file must survive byte-for-byte."""
    text = (
        "agent:\n"
        "  personalities:\n"
        "    shakespeare: 'Hark! Thou speakest with an assistant most versed\n"
        "      in the elegant manner of the bardic arts.'\n"
        "  environment_hint: 'At the start of each task,\n"
        "    call ohmyboring/context.'\n"
        "plugins:\n"
        "  enabled:\n"
        "    - orca-status\n"
        "mcp_servers:\n"
        "  ohmyboring:\n"
        "    url: http://boring-drudge:7700/mcp\n"
        "    transport: http\n"
    )
    out, changed = agent_wiring._enable_hermes_plugin(text, "boring-card")
    assert changed is True
    assert "    - orca-status\n    - boring-card\n" in out
    # remove exactly the inserted line and the file must be the original again
    assert out.replace("    - boring-card\n", "", 1) == text


def test_enable_hermes_plugin_creates_the_block_when_absent():
    text = "model:\n  default: gemma4:12b\n"
    out, changed = agent_wiring._enable_hermes_plugin(text, "boring-card")
    assert changed is True
    assert out == text + "plugins:\n  enabled:\n    - boring-card\n"


def test_enable_hermes_plugin_replaces_an_inline_empty_list():
    text = "plugins:\n  enabled: []\n"
    out, changed = agent_wiring._enable_hermes_plugin(text, "boring-card")
    assert changed is True
    assert out == "plugins:\n  enabled:\n    - boring-card\n"


def test_wire_hermes_installs_the_plugins_and_enables_them():
    """wire_hermes copies every plugin in HERMES_PLUGINS into ~/.hermes/plugins and flips
    plugins.enabled for each — a press the owner already trusted card.py with must reach
    the same effects, and a DM must arrive carrying the owner's notes."""
    with (
        tempfile.TemporaryDirectory() as d,
        mock.patch.object(
            agent_wiring, "_sync_hermes_cron_jobs", return_value={"changed": False, "jobs_count": 0}
        ),
    ):
        fake_home = Path(d) / "home"

        def fake_expanduser(value):
            if value == "~":
                return str(fake_home)
            if value.startswith("~/"):
                return str(fake_home / value[2:])
            return value

        home = Path(d) / "omb"
        scripts = home / "agents" / "hermes"
        scripts.mkdir(parents=True)
        for name in agent_wiring._HERMES_ENTRY_SCRIPT_NAMES:
            (scripts / name).write_text("# stub\n", encoding="utf-8")
        for plugin_name in agent_wiring.HERMES_PLUGINS:
            plugin_dir = scripts / "plugins" / plugin_name
            plugin_dir.mkdir(parents=True)
            (plugin_dir / "plugin.yaml").write_text(f"name: {plugin_name}\n", encoding="utf-8")
            (plugin_dir / "__init__.py").write_text("# stub\n", encoding="utf-8")
            # the checkout also carries the plugin's test — the installer must not ship it
            (plugin_dir / f"test_{plugin_name.replace('-', '_')}.py").write_text("# test\n", encoding="utf-8")
        cfg = Path(d) / "config.yaml"
        cfg.write_text(
            "plugins:\n  enabled:\n    - orca-status\nagent:\n  personalities:\n    pirate: 'Arrr!'\n",
            encoding="utf-8",
        )

        with mock.patch.object(agent_wiring.os.path, "expanduser", side_effect=fake_expanduser):
            result = agent_wiring.wire_hermes(cfg, boring_home=str(home))

        assert result["changed"] is True
        text = cfg.read_text(encoding="utf-8")
        for plugin_name in agent_wiring.HERMES_PLUGINS:
            installed = fake_home / ".hermes" / "plugins" / plugin_name
            assert (installed / "plugin.yaml").read_text(encoding="utf-8") == f"name: {plugin_name}\n"
            assert (installed / "__init__.py").exists()
            # the installed directory is a deployment target, not a checkout: only the two
            # files hermes loads, and no .omb-bak backups left inside it
            assert sorted(p.name for p in installed.iterdir()) == ["__init__.py", "plugin.yaml"]
        # both plugins land in the enabled list, in HERMES_PLUGINS order after what was there
        assert "    - orca-status\n    - boring-card\n    - boring-memory\n" in text
        assert "pirate: 'Arrr!'" in text
        # the MCP address this config gains is the door's, not the engine's direct port
        assert "    url: http://boring-door:7710/mcp\n" in text


def test_install_hermes_plugin_sweeps_the_first_generation_leftovers():
    """The first installer copied the plugin's test file and kept .omb-bak copies in the
    plugin directory — reinstalling any plugin must leave exactly the two files hermes
    loads, and a plugin whose checkout dir is missing must abort the install."""
    with tempfile.TemporaryDirectory() as d:
        fake_home = Path(d) / "home"
        omb = Path(d) / "omb"
        for plugin_name in agent_wiring.HERMES_PLUGINS:
            src = omb / "agents" / "hermes" / "plugins" / plugin_name
            src.mkdir(parents=True)
            (src / "plugin.yaml").write_text(f"name: {plugin_name}\n", encoding="utf-8")
            (src / "__init__.py").write_text(f"# new {plugin_name}\n", encoding="utf-8")
            (src / f"test_{plugin_name.replace('-', '_')}.py").write_text(
                "# stays in the checkout\n", encoding="utf-8"
            )

            dst = fake_home / ".hermes" / "plugins" / plugin_name
            dst.mkdir(parents=True)
            (dst / f"test_{plugin_name.replace('-', '_')}.py").write_text(
                "# old generation\n", encoding="utf-8"
            )
            (dst / "plugin.yaml.omb-bak").write_text("backup\n", encoding="utf-8")
            (dst / "__init__.py").write_text("# old\n", encoding="utf-8")

        def fake_expanduser(value):
            if value == "~":
                return str(fake_home)
            if value.startswith("~/"):
                return str(fake_home / value[2:])
            return value

        with mock.patch.object(agent_wiring.os.path, "expanduser", side_effect=fake_expanduser):
            agent_wiring._install_hermes_plugins(str(omb))
            try:
                agent_wiring._install_hermes_plugin("boring-missing", str(omb))
            except FileNotFoundError as exc:
                assert "boring-missing" in str(exc), exc
            else:
                raise AssertionError("a plugin missing from the checkout must abort the install")

        for plugin_name in agent_wiring.HERMES_PLUGINS:
            dst = fake_home / ".hermes" / "plugins" / plugin_name
            assert sorted(p.name for p in dst.iterdir()) == ["__init__.py", "plugin.yaml"]
            assert (dst / "__init__.py").read_text(encoding="utf-8") == f"# new {plugin_name}\n"
            assert (dst / "plugin.yaml").read_text(encoding="utf-8") == f"name: {plugin_name}\n"


_CARD_HOOK = "/usr/local/bin/drudge hook hermes-card"
_MEMORY_HOOK = "/usr/local/bin/drudge hook hermes-memory"
_OUR_PAIRS = [("gateway_platform_event", _CARD_HOOK), ("pre_llm_call", _MEMORY_HOOK)]
_HOOKS_BLOCK = (
    "hooks:\n"
    "  gateway_platform_event:\n"
    f"    - command: {_CARD_HOOK}\n"
    "      timeout: 30\n"
    "  pre_llm_call:\n"
    f"    - command: {_MEMORY_HOOK}\n"
    "      timeout: 60\n"
)


def _live_config(enabled: str = "    - orca-status\n    - boring-card\n    - boring-memory\n") -> str:
    return (
        "mcp_servers:\n"
        "  ohmyboring:\n"
        "    url: http://boring-door:7710/mcp\n"
        "    transport: http\n"
        "plugins:\n"
        "  enabled:\n"
        f"{enabled}"
        "agent:\n"
        f"  environment_hint: {agent_wiring._HERMES_HINT!r}\n"
        "  personalities:\n"
        "    pirate: 'Arrr!\n"
        "\n"
        "      second   line'\n"
        "  note: |\n"
        "    - boring-card\n"
        "    hooks:   # kept   \n"
        "hooks_auto_accept: false\n"
    )


_SWITCHED = _live_config("    - orca-status\n") + _HOOKS_BLOCK


@contextmanager
def _hermes(config: str | None, container: str | None = "ready", forced: str = ""):
    """A temporary HOME and checkout, and a boring-agent that is `ready`, `no-patch`,
    `old-binary` or (None) not there. Yields (config path, run, allowlist path)."""
    with tempfile.TemporaryDirectory() as d:
        root = Path(d)
        fake_home = root / "home"
        scripts = root / "omb" / "agents" / "hermes"
        scripts.mkdir(parents=True)
        for name in agent_wiring._HERMES_ENTRY_SCRIPT_NAMES:
            (scripts / name).write_text("# stub\n", encoding="utf-8")
        for plugin_name in agent_wiring.HERMES_PLUGINS:
            (scripts / "plugins" / plugin_name).mkdir(parents=True)
            for name in ("plugin.yaml", "__init__.py"):
                (scripts / "plugins" / plugin_name / name).write_text("# stub\n", encoding="utf-8")
        env = {"BORING_HERMES_WIRING": forced}
        if container is not None:
            box = root / "container"
            adapter = box / "plugins" / "platforms" / "slack" / "adapter.py"
            adapter.parent.mkdir(parents=True)
            patched = "def _handle_block_action_event(self):\n" if container != "no-patch" else "# stock\n"
            adapter.write_text(patched, encoding="utf-8")
            known = "hermes-card" if container == "old-binary" else "hermes-card|hermes-memory"
            (box / "drudge").write_text(
                f'#!/bin/sh\ncase "$2" in {known}) exit 0 ;; esac\nexit 2\n', encoding="utf-8"
            )
            (box / "drudge").chmod(0o755)
            env["HERMES_FAKE_CONTAINER"] = str(box)

        def expand(value):
            return str(fake_home) + value[1:] if value == "~" or value.startswith("~/") else value

        cfg = fake_home / ".hermes" / "config.yaml"
        cfg.parent.mkdir(parents=True)
        if config is not None:
            cfg.write_text(config, encoding="utf-8")

        def run() -> str:
            out = io.StringIO()
            with redirect_stdout(out):
                agent_wiring.wire_hermes(cfg, boring_home=str(root / "omb"))
            return out.getvalue()

        with (
            mock.patch.dict(os.environ, env),
            mock.patch.object(agent_wiring.os.path, "expanduser", side_effect=expand),
            mock.patch.object(
                agent_wiring, "_sync_hermes_cron_jobs", return_value={"changed": False, "jobs_count": 0}
            ),
        ):
            yield cfg, run, fake_home / ".hermes" / "shell-hooks-allowlist.json"


def _pairs(allowlist: Path) -> list:
    approvals = json.loads(allowlist.read_text(encoding="utf-8"))["approvals"]
    return [(a["event"], a["command"]) for a in approvals]


def _check(cfg: Path) -> str:
    out = io.StringIO()
    with redirect_stdout(out):
        code = agent_wiring._check_hermes_wiring()
    line = out.getvalue().strip()
    assert code == (0 if line in ("plugins", "hooks") else 1), (code, line)
    return line


def test_hermes_hooks_replace_the_plugins_when_the_agent_can_run_them():
    with _hermes(_live_config()) as (cfg, run, allowlist):
        said = run()
        assert cfg.read_text(encoding="utf-8") == _SWITCHED
        assert _pairs(allowlist) == _OUR_PAIRS
        approval = json.loads(allowlist.read_text(encoding="utf-8"))["approvals"][0]
        assert sorted(approval) == ["approved_at", "command", "event", "script_mtime_at_approval"]
        assert allowlist.stat().st_mode & 0o777 == 0o600
        assert "restart boring-agent" in said
        for plugin_name in agent_wiring.HERMES_PLUGINS:  # the way back stays installed
            assert (cfg.parent / "plugins" / plugin_name / "__init__.py").exists()
        assert _check(cfg) == "hooks"


def test_hermes_approvals_are_written_before_the_config_that_needs_them():
    seen = []
    real = agent_wiring._write_text_atomic
    with _hermes(_live_config()) as (_cfg, run, allowlist):

        def spy(path, text):
            seen.append(allowlist.exists() and _pairs(allowlist) == _OUR_PAIRS)
            real(path, text)

        with mock.patch.object(agent_wiring, "_write_text_atomic", side_effect=spy):
            run()
    assert seen == [True], seen


def _assert_plugins_stay(container: str | None, reason: str):
    with _hermes(_live_config(), container) as (cfg, run, allowlist):
        said = run()
        assert cfg.read_text(encoding="utf-8") == _live_config()
        assert not allowlist.exists()
        assert reason in said and len(said.splitlines()) == 1, said
        assert _check(cfg) == "plugins"


def test_hermes_keeps_the_plugins_on_an_agent_without_the_patch():
    _assert_plugins_stay("no-patch", "no block_action patch")


def test_hermes_keeps_the_plugins_on_an_agent_with_an_old_binary():
    _assert_plugins_stay("old-binary", "does not know the hermes hooks")


def test_hermes_keeps_the_plugins_when_there_is_no_container():
    _assert_plugins_stay(None, "No such container")


def test_hermes_wiring_of_an_empty_config_goes_through_the_same_judgement():
    for container, hooked in (("ready", True), ("no-patch", False)):
        with _hermes(None, container) as (cfg, run, allowlist):
            run()
            text = cfg.read_text(encoding="utf-8")
            assert (_HOOKS_BLOCK in text) is hooked, text
            assert ("    - boring-card\n" in text) is not hooked, text
            assert allowlist.exists() is hooked
            assert _check(cfg) == ("hooks" if hooked else "plugins")


def test_hermes_wiring_twice_changes_nothing():
    with _hermes(_live_config()) as (cfg, run, allowlist):
        run()
        first = (cfg.read_bytes(), allowlist.read_bytes())
        said = run()
        assert (cfg.read_bytes(), allowlist.read_bytes()) == first
        assert "restart" not in said, said


def test_hermes_rollback_takes_out_only_ours():
    with _hermes(_live_config()) as (cfg, run, allowlist):
        theirs = {"event": "pre_llm_call", "command": "/opt/data/theirs.sh", "approved_at": "x"}
        allowlist.write_text(json.dumps({"approvals": [theirs]}), encoding="utf-8")
        run()
        with mock.patch.dict(os.environ, {"BORING_HERMES_WIRING": "plugins"}):
            run()
            assert cfg.read_text(encoding="utf-8") == _live_config()
            assert json.loads(allowlist.read_text(encoding="utf-8"))["approvals"] == [theirs]
            assert _check(cfg) == "plugins"


def test_hermes_hooks_of_others_stay_byte_for_byte():
    hooks = (
        "hooks:\n"
        "    pre_llm_call:\n"
        "    # theirs\n"
        "    - command: /opt/data/theirs.sh\n"
        "      timeout: 5\n"
        "    post_tool_call:\n"
        "    - command: /opt/data/other.sh\n"
    )
    for before in (_live_config() + hooks, _live_config() + "hooks: {}\n"):
        with _hermes(before) as (cfg, run, _allowlist):
            run()
            after = cfg.read_text(encoding="utf-8")
            assert after.startswith(_live_config("    - orca-status\n")), after
            if "theirs" in before:
                for line in hooks.splitlines():
                    assert line in after.splitlines(), line
            assert _check(cfg) == "hooks", after
            with mock.patch.dict(os.environ, {"BORING_HERMES_WIRING": "plugins"}):
                run()
            assert cfg.read_text(encoding="utf-8") == (before if "theirs" in before else _live_config())


def test_hermes_hooked_config_is_left_alone_when_the_container_cannot_be_asked():
    with _hermes(_SWITCHED, None) as (cfg, run, allowlist):
        said = run()
        assert cfg.read_text(encoding="utf-8") == _SWITCHED
        assert not allowlist.exists()
        assert "left as it is" in said, said


def test_hermes_plugins_come_back_when_the_agent_lost_the_patch():
    with _hermes(_SWITCHED, "no-patch") as (cfg, run, _allowlist):
        run()
        assert cfg.read_text(encoding="utf-8") == _live_config()


def test_hermes_indentless_enabled_list_survives_both_ways():
    listed = "  - orca-status\n  - boring-card\n  - boring-memory\n"
    with _hermes(_live_config(listed)) as (cfg, run, _allowlist):
        run()
        assert cfg.read_text(encoding="utf-8") == _live_config("  - orca-status\n") + _HOOKS_BLOCK
        with mock.patch.dict(os.environ, {"BORING_HERMES_WIRING": "plugins"}):
            run()
        assert cfg.read_text(encoding="utf-8") == _live_config(listed)


def test_hermes_stays_on_plugins_when_the_layout_cannot_be_edited():
    one_line = _live_config().replace(
        "  enabled:\n    - orca-status\n    - boring-card\n    - boring-memory\n",
        "  enabled:\n    [orca-status, boring-card, boring-memory]\n",
    )
    with _hermes(_live_config() + "hooks: {pre_llm_call: [{command: x}]}\n") as (cfg, run, allowlist):
        said = run()
        assert "boring-card\n    - boring-memory\n" in cfg.read_text(encoding="utf-8")
        assert not allowlist.exists() and "stay on the Python plugins" in said, said
    with _hermes(one_line, forced="") as (cfg, run, allowlist):
        try:
            run()
        except ValueError:
            pass
        assert not allowlist.exists()
        assert "gateway_platform_event" not in cfg.read_text(encoding="utf-8")


def test_hermes_broken_allowlist_stops_before_the_config_changes():
    with _hermes(_live_config()) as (cfg, run, allowlist):
        allowlist.write_text("not json", encoding="utf-8")
        try:
            run()
        except ValueError:
            pass
        else:
            raise AssertionError("an unreadable allowlist must fail the install")
        assert cfg.read_text(encoding="utf-8") == _live_config()
        assert allowlist.read_text(encoding="utf-8") == "not json"


def test_hermes_wiring_check_names_double_half_and_unreadable():
    approvals = {"approvals": [{"event": e, "command": c} for e, c in _OUR_PAIRS]}
    one_hook = _live_config("    - orca-status\n") + _HOOKS_BLOCK.split("  pre_llm_call:")[0]
    cases = [
        (_live_config() + _HOOKS_BLOCK, approvals, "broken handled twice"),
        (_SWITCHED, None, "broken not approved"),
        (_SWITCHED, {"approvals": approvals["approvals"][:1]}, "broken not approved"),
        (one_hook, approvals, "broken hooks:"),
        (_SWITCHED + f"    - command: {_MEMORY_HOOK}\n", approvals, "broken hooks:"),
        (_live_config("    - orca-status\n"), None, "broken no shell hooks"),
        (_live_config("    - boring-card\n"), None, "broken no shell hooks"),
        ("plugins: [\n", None, "unmeasured "),
        (_SWITCHED, "not json", "unmeasured "),
        (_SWITCHED, approvals, "hooks"),
        (_live_config(), None, "plugins"),
    ]
    for config, allowed, expected in cases:
        with _hermes(config) as (cfg, _run, allowlist):
            if allowed is not None:
                allowlist.write_text(
                    allowed if isinstance(allowed, str) else json.dumps(allowed), encoding="utf-8"
                )
            line = _check(cfg)
            assert line.startswith(expected), (expected, line)


def test_hermes_wiring_check_asks_the_agent_before_it_calls_the_hooks_healthy():
    approvals = json.dumps({"approvals": [{"event": e, "command": c} for e, c in _OUR_PAIRS]})
    for container, expected in (
        ("ready", "hooks"),
        ("no-patch", "broken boring-agent has no block_action patch"),
        ("old-binary", "broken boring-agent's /usr/local/bin/drudge does not know"),
        (None, "unmeasured cannot ask boring-agent"),
    ):
        with _hermes(_SWITCHED, container) as (cfg, _run, allowlist):
            allowlist.write_text(approvals, encoding="utf-8")
            line = _check(cfg)
            assert line.startswith(expected), (container, line)


def test_hermes_wiring_check_does_not_ask_the_agent_about_the_plugins():
    with (
        _hermes(_live_config(), None) as (cfg, _run, _allowlist),
        mock.patch.object(agent_wiring, "_probe_hermes_hook_support", side_effect=AssertionError("asked")),
    ):
        assert _check(cfg) == "plugins"


def test_hermes_rollback_works_on_commented_and_one_line_lists():
    ours = "    - boring-card\n    - boring-memory\n"
    cases = [
        ("plugins:  # mine\n  enabled:\n    - orca\n", "plugins:  # mine\n  enabled:\n    - orca\n" + ours),
        ("plugins:\n  enabled:  # mine\n    - orca\n", "plugins:\n  enabled:  # mine\n    - orca\n" + ours),
        ("plugins:\n  enabled: [orca]\n", "plugins:\n  enabled:\n    - orca\n" + ours),
        (
            "plugins:\n  enabled: ['a b', orca]  # mine\n",
            "plugins:\n  enabled:  # mine\n    - 'a b'\n    - orca\n" + ours,
        ),
        ("plugins:\n  enabled: []  # mine\n", "plugins:\n  enabled:  # mine\n" + ours),
    ]
    for before, after in cases:
        with _hermes(before + _HOOKS_BLOCK, forced="plugins") as (cfg, run, _allowlist):
            run()
            text = cfg.read_text(encoding="utf-8")
            assert text.startswith(after), (before, text)
            assert _HOOKS_BLOCK not in text and _check(cfg) == "plugins", text


def test_enable_hermes_plugin_knows_a_quoted_name():
    for listed in ("    - 'boring-card'\n", '    - "boring-card"  # x\n'):
        text = "plugins:\n  enabled:\n" + listed
        assert agent_wiring._enable_hermes_plugin(text, "boring-card") == (text, False)


def test_hermes_rollback_says_what_to_fix_on_a_one_line_plugins_mapping():
    config = "plugins: {enabled: [orca]}\n" + _HOOKS_BLOCK
    with _hermes(config, forced="plugins") as (cfg, run, _allowlist):
        try:
            run()
        except ValueError as exc:
            assert "make it an indented block" in str(exc), exc
        else:
            raise AssertionError("a one-line plugins mapping cannot be edited")
        assert cfg.read_text(encoding="utf-8") == config


def test_hermes_document_end_marker_falls_back_to_the_plugins():
    config = _live_config() + "...\n"
    with _hermes(config) as (cfg, run, allowlist):
        said = run()
        assert cfg.read_text(encoding="utf-8") == config
        assert not allowlist.exists() and "stay on the Python plugins" in said, said


def test_hermes_edit_that_would_change_the_meaning_is_not_written():
    # The name sits on the line under its dash: dropping that line would leave a null item.
    config = _live_config("    - orca-status\n    -\n      boring-card\n    - boring-memory\n")
    with _hermes(config) as (cfg, run, allowlist):
        try:
            run()
        except ValueError:
            pass
        else:
            raise AssertionError("neither wiring can edit this layout, so the install must fail")
        assert cfg.read_text(encoding="utf-8") == config
        assert not allowlist.exists()


def test_hermes_hooked_config_that_cannot_be_completed_fails_instead_of_switching_back():
    config = (
        _live_config("    - orca-status\n")
        + _HOOKS_BLOCK.split("  pre_llm_call:")[0]
        + "  pre_llm_call: [{command: /opt/data/theirs.sh}]\n"
    )
    with _hermes(config) as (cfg, run, allowlist):
        try:
            run()
        except ValueError as exc:
            assert "pre_llm_call" in str(exc), exc
        else:
            raise AssertionError("a half-wired config the installer cannot complete must fail")
        assert cfg.read_text(encoding="utf-8") == config
        assert not allowlist.exists()


def _stub_host_binary(omb):
    binary = omb / "drudge" / "target" / "release" / "drudge"
    binary.parent.mkdir(parents=True)
    binary.write_text("#!/bin/sh\n", encoding="utf-8")
    binary.chmod(0o755)
    return binary


def test_install_codex_host_worker_macos_writes_launch_agent():
    """The default codex adapter creates a visible host-side collector schedule."""
    with tempfile.TemporaryDirectory() as d:
        fake_home = Path(d) / "home"
        omb = Path(d) / "omb"
        collector = _stub_host_binary(omb)

        def fake_expanduser(value):
            if value == "~":
                return str(fake_home)
            if value.startswith("~/"):
                return str(fake_home / value[2:])
            return value

        completed = mock.Mock(returncode=0)
        with (
            mock.patch.object(agent_wiring.os.path, "expanduser", side_effect=fake_expanduser),
            mock.patch.object(agent_wiring.subprocess, "run", return_value=completed),
        ):
            result = agent_wiring._install_codex_host_worker_macos(str(omb))

        plist = fake_home / "Library" / "LaunchAgents" / "com.ohmyboring.codex-ingest.plist"
        text = plist.read_text(encoding="utf-8")
        assert result["kind"] == "launchd"
        assert result["loaded"] is True
        assert str(collector) in text
        assert "<integer>1200</integer>" in text
        assert "CODEX_INCLUDE_ROLLOUTS=1" in text
        assert "COLLECT_STABLE_AGE_SECONDS" not in text
        assert text == agent_wiring._codex_host_worker_plist(str(omb))


def test_codex_host_worker_runs_the_engine_collector_and_no_python():
    with tempfile.TemporaryDirectory() as d:
        omb = Path(d) / "omb"
        collector = _stub_host_binary(omb)

        program = plistlib.loads(agent_wiring._codex_host_worker_plist(str(omb)).encode())["ProgramArguments"]

        assert program[-3:] == [str(collector), "collect", "codex"]
        assert not any("python" in part for part in program)


def test_codex_host_worker_keeps_python_when_the_binary_cannot_collect():
    """launchd's PATH is empty, so a bare `python3` resolves to Xcode's 3.9 and dies on import."""
    for older_binary in (False, True):
        with tempfile.TemporaryDirectory() as d:
            omb = Path(d) / "omb"
            collector = omb / "agents" / "codex" / "collect-sessions.py"
            collector.parent.mkdir(parents=True)
            collector.write_text("# stub", encoding="utf-8")
            if older_binary:
                _stub_host_binary(omb).write_text("#!/bin/sh\nexit 2\n", encoding="utf-8")

            text = agent_wiring._codex_host_worker_plist(str(omb))
            program = plistlib.loads(text.encode())["ProgramArguments"]

            assert os.path.isabs(sys.executable)
            assert program[-2:] == [sys.executable, str(collector)]


def test_next_cron_run_finds_next_monday():
    tz = agent_wiring.datetime.timezone(agent_wiring.datetime.timedelta(hours=9))
    now = agent_wiring.datetime.datetime(2026, 6, 29, 10, 0, 0, tzinfo=tz)  # Monday 10:00
    nxt = agent_wiring._next_cron_run("0 9 * * 1", tz, now)
    assert nxt.weekday() == 0  # Monday
    assert nxt.hour == 9
    assert nxt > now


def test_sync_hermes_cron_jobs_adds_managed_job():
    """_sync_hermes_cron_jobs creates missing managed jobs without touching others."""
    with (
        tempfile.TemporaryDirectory() as d,
        mock.patch.object(
            agent_wiring.boring_config,
            "hermes_cron_jobs",
            return_value={
                "weekly-briefing": {"enabled": True, "schedule": "0 9 * * 1", "script": "weekly-briefing.py"}
            },
        ),
        mock.patch.object(
            agent_wiring,
            "_load_json",
            return_value={"jobs": [{"name": "morning-briefing", "deliver": "slack:test"}]},
        ),
        mock.patch.object(agent_wiring, "_save_json") as mock_save,
    ):
        jobs_path = Path(d) / "jobs.json"
        with mock.patch.object(Path, "expanduser", return_value=jobs_path):
            result = agent_wiring._sync_hermes_cron_jobs()
        assert result["changed"] is True
        saved = mock_save.call_args[0][1]
        # weekly-briefing (managed from config) + morning-briefing (preserved) + memory-ingest-worker
        # + memory-curate. No codex job: the host worker (launchd/crontab) owns that schedule — see below.
        assert len(saved["jobs"]) == 4
        weekly = next(j for j in saved["jobs"] if j["name"] == "weekly-briefing")
        assert weekly["script"] == "weekly-briefing.py"
        assert weekly["enabled"] is True
        assert weekly["deliver"] == "slack:test"
        worker = next(j for j in saved["jobs"] if j["name"] == "memory-ingest-worker")
        assert worker["script"] == "run-ingest-worker.sh"
        assert worker["schedule"] == {"kind": "interval", "minutes": 20, "display": "every 20m"}
        assert worker["skill"] is None
        assert worker["skills"] == []
        assert worker["no_agent"] is True, (
            "the script drives the engine queue itself; hermes must never call a model for it"
        )
        assert [j for j in saved["jobs"] if j["name"] == "codex-memory-ingest-worker"] == [], (
            "the host worker already runs the collector every 20m; a hermes job is a second owner"
        )


def test_sync_hermes_cron_jobs_a_declared_deliver_sticks_and_repairs_drift():
    """The card jobs deliver themselves (deliver local in boring.json). A deliver declared in
    the spec is set at creation and repaired on every sync — a job the config says is local
    cannot drift back to a wrapped delivery."""
    with (
        tempfile.TemporaryDirectory() as d,
        mock.patch.object(
            agent_wiring.boring_config,
            "hermes_cron_jobs",
            return_value={
                "morning-card": {
                    "enabled": True,
                    "schedule": "0 8 * * *",
                    "script": "run-morning-card.sh",
                    "deliver": "local",
                }
            },
        ),
        mock.patch.object(
            agent_wiring,
            "_load_json",
            return_value={
                "jobs": [
                    {
                        "name": "morning-card",
                        "script": "weekly-briefing.py",
                        "schedule": {"kind": "cron", "expr": "0 9 * * 1"},
                        "enabled": True,
                        "state": "scheduled",
                        "deliver": "slack:test",
                    }
                ]
            },
        ),
        mock.patch.object(agent_wiring, "_save_json") as mock_save,
    ):
        jobs_path = Path(d) / "jobs.json"
        with mock.patch.object(Path, "expanduser", return_value=jobs_path):
            result = agent_wiring._sync_hermes_cron_jobs()
        assert result["changed"] is True
        saved = mock_save.call_args[0][1]
        job = next(j for j in saved["jobs"] if j["name"] == "morning-card")
        assert job["deliver"] == "local"
        assert job["script"] == "run-morning-card.sh"
        assert job["schedule"]["expr"] == "0 8 * * *"


def test_sync_hermes_cron_jobs_creates_with_the_declared_deliver():
    with (
        tempfile.TemporaryDirectory() as d,
        mock.patch.object(
            agent_wiring.boring_config,
            "hermes_cron_jobs",
            return_value={
                "weekly-card": {
                    "enabled": True,
                    "schedule": "0 9 * * 1",
                    "script": "run-weekly-card.sh",
                    "deliver": "local",
                    "failure_deliver": "slack:D1",
                }
            },
        ),
        mock.patch.object(agent_wiring, "_load_json", return_value={"jobs": []}),
        mock.patch.object(agent_wiring, "_save_json") as mock_save,
    ):
        jobs_path = Path(d) / "jobs.json"
        with mock.patch.object(Path, "expanduser", return_value=jobs_path):
            result = agent_wiring._sync_hermes_cron_jobs()
        assert result["changed"] is True
        saved = mock_save.call_args[0][1]
        job = next(j for j in saved["jobs"] if j["name"] == "weekly-card")
        assert job["deliver"] == "local"
        assert job["failure_deliver"] == "slack:D1", "a local job must still send its failures somewhere"
        assert job["enabled"] is True


def test_install_removes_a_hermes_codex_job_left_by_an_older_install():
    """An install that ran before this change left the duplicate behind, and disabling it by hand
    did not survive the next install. The removal has to happen on the way through, or the two
    schedulers stay and `doctor` keeps reporting `dual codex scheduler active`."""
    jobs = [
        {"name": "morning-briefing", "deliver": "slack:test"},
        {"name": "codex-memory-ingest-worker", "script": "codex-collect-sessions.py", "enabled": True},
    ]
    assert agent_wiring._retire_codex_memory_ingest_worker(jobs) is True
    assert [j["name"] for j in jobs] == ["morning-briefing"]
    assert agent_wiring._retire_codex_memory_ingest_worker(jobs) is False, (
        "nothing to remove is not a change — an install that changes nothing must not rewrite the file"
    )


def test_install_places_ingest_worker_and_job_uses_relative_script():
    """--install must place ingest-worker.py in ~/.hermes/scripts AND point the job at the
    relative name — either alone leaves the job blocked with 'script path resolves outside
    the scripts directory' on every tick."""
    repo = HERE.parent.parent
    with (
        tempfile.TemporaryDirectory() as d,
        mock.patch.object(agent_wiring.boring_config, "hermes_cron_jobs", return_value={}),
    ):
        fake_home = Path(d) / "home"

        def fake_expanduser(value):
            if value == "~":
                return str(fake_home)
            if value.startswith("~/"):
                return str(fake_home / value[2:])
            return value

        cfg = Path(d) / "config.yaml"
        with mock.patch.object(agent_wiring.os.path, "expanduser", side_effect=fake_expanduser):
            agent_wiring.wire_hermes(cfg, boring_home=str(repo))

        installed = fake_home / ".hermes" / "scripts" / "ingest-worker.py"
        assert installed.exists(), "the worker must be installed where hermes resolves scripts"

        data = json.loads((fake_home / ".hermes" / "cron" / "jobs.json").read_text(encoding="utf-8"))
        worker = next(j for j in data["jobs"] if j["name"] == "memory-ingest-worker")
        assert worker["script"] == "run-ingest-worker.sh"
        assert (installed.parent / worker["script"]).exists()
        assert not os.path.isabs(worker["script"])


def test_installed_ingest_worker_imports_resolve_from_the_scripts_dir():
    """Whatever the worker imports at runtime must be present beside the installed copy —
    asserted by importing, the way the briefing install's test does. The engine client
    moved into the ohmyboring package with this migration: hermes provides it on PYTHONPATH
    (the container mounts the repo root), so the subprocess runs under the same contract
    while the flat shared modules must still resolve beside the installed copy."""
    repo = HERE.parent.parent
    with (
        tempfile.TemporaryDirectory() as d,
        mock.patch.object(agent_wiring.boring_config, "hermes_cron_jobs", return_value={}),
    ):
        fake_home = Path(d) / "home"

        def fake_expanduser(value):
            if value == "~":
                return str(fake_home)
            if value.startswith("~/"):
                return str(fake_home / value[2:])
            return value

        cfg = Path(d) / "config.yaml"
        with mock.patch.object(agent_wiring.os.path, "expanduser", side_effect=fake_expanduser):
            agent_wiring.wire_hermes(cfg, boring_home=str(repo))

        installed_scripts = (fake_home / ".hermes" / "scripts").resolve()
        imported = subprocess.run(
            [
                sys.executable,
                "-c",
                "import pathlib, runpy, sys; "
                "ns = runpy.run_path(sys.argv[1], run_name='ingest_worker'); "
                "print(pathlib.Path(ns['distill_core'].__file__).resolve())",
                str(installed_scripts / "ingest-worker.py"),
            ],
            capture_output=True,
            text=True,
            # The container contract this worker ships under: the repo root on PYTHONPATH
            # (hermes sets it), cwd somewhere neutral. -I 는 PYTHONPATH 까지 무시해 빼고,
            # 대신 cwd 를 tmp 로 옮겨 체크아웃에서 우연히 풀리는 import 를 막는다.
            cwd=str(Path(d)),
            env={
                **os.environ,
                "BORING_HOME": str(repo),
                "BORING_IN_CONTAINER": "0",
                "PYTHONPATH": str(repo / "src"),
            },
        )
        assert imported.returncode == 0, imported.stderr
        assert Path(imported.stdout.strip()) == installed_scripts / "distill_core.py"


def _load_ingest_worker():
    """Import agents/hermes/ingest-worker.py (hyphenated name) for direct unit tests."""
    src = HERE.parent / "hermes" / "ingest-worker.py"
    spec = importlib.util.spec_from_file_location("omb_ingest_worker_test", src)
    worker = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(worker)
    return worker


def test_ingest_worker_skips_session_inside_stability_window():
    """A transcript modified within COLLECT_STABLE_AGE_SECONDS is still open — offering it
    would pay for a note the SessionEnd hook is about to write itself."""
    worker = _load_ingest_worker()
    original_mark_dir = worker.markers.MARK_DIR
    try:
        with tempfile.TemporaryDirectory() as d:
            worker.markers.set_mark_dir(str(Path(d) / "markers"))
            fresh = Path(d) / "s-fresh.jsonl"
            fresh.write_text("{}\n", encoding="utf-8")
            settled = Path(d) / "s-settled.jsonl"
            settled.write_text("{}\n", encoding="utf-8")
            old = time.time() - 2 * worker.STABLE_AGE_S
            os.utime(settled, (old, old))
            assert worker._eligible(str(fresh)) is False
            assert worker._eligible(str(settled)) is True
    finally:
        worker.markers.set_mark_dir(original_mark_dir)


def test_sync_hermes_cron_jobs_keeps_the_curate_job_on_its_script():
    existing = {
        "jobs": [
            {
                "name": "memory-curate",
                "script": "somewhere-else.sh",
                "schedule": {"kind": "interval", "minutes": 5, "display": "every 5m"},
                "enabled": False,
                "skill": "x",
                "skills": ["x"],
                "no_agent": False,
            }
        ]
    }
    with (
        tempfile.TemporaryDirectory() as d,
        mock.patch.object(agent_wiring.boring_config, "hermes_cron_jobs", return_value={}),
        mock.patch.object(agent_wiring, "_load_json", return_value=existing),
        mock.patch.object(agent_wiring, "_save_json") as mock_save,
    ):
        jobs_path = Path(d) / "jobs.json"
        with mock.patch.object(Path, "expanduser", return_value=jobs_path):
            agent_wiring._sync_hermes_cron_jobs()
        saved = mock_save.call_args[0][1]
        [job] = [j for j in saved["jobs"] if j["name"] == "memory-curate"]
        assert job["script"] == "run-curate.sh"
        assert job["schedule"] == {"kind": "interval", "minutes": 20, "display": "every 20m"}
        assert job["enabled"] is True
        assert job["no_agent"] is True
        assert job["skills"] == []
    assert "run-curate.sh" in agent_wiring._HERMES_ENTRY_SCRIPT_NAMES


def test_sync_hermes_cron_jobs_repairs_blocked_absolute_worker_path():
    """The job as installed until now points at a /host absolute path hermes refuses; the next
    --install must rewrite it to the relative name rather than re-assert the blocked path."""
    existing = {
        "jobs": [
            {
                "name": "memory-ingest-worker",
                "script": "/host/oh-my-boring/agents/hermes/ingest-worker.py",
                "schedule": {"kind": "interval", "minutes": 20, "display": "every 20m"},
                "schedule_display": "every 20m",
                "enabled": True,
                "state": "scheduled",
                "skill": "memory-ingest",
                "skills": ["memory-ingest"],
                "no_agent": False,
            }
        ]
    }
    with (
        tempfile.TemporaryDirectory() as d,
        mock.patch.object(agent_wiring.boring_config, "hermes_cron_jobs", return_value={}),
        mock.patch.object(agent_wiring, "_load_json", return_value=existing),
        mock.patch.object(agent_wiring, "_save_json") as mock_save,
    ):
        jobs_path = Path(d) / "jobs.json"
        with mock.patch.object(Path, "expanduser", return_value=jobs_path):
            result = agent_wiring._sync_hermes_cron_jobs()
        assert result["changed"] is True
        saved = mock_save.call_args[0][1]
        worker = next(j for j in saved["jobs"] if j["name"] == "memory-ingest-worker")
        assert worker["script"] == "run-ingest-worker.sh"
        assert worker["schedule"] == {"kind": "interval", "minutes": 20, "display": "every 20m"}
        assert worker["skill"] is None
        assert worker["skills"] == []
        assert worker["no_agent"] is True
        assert worker["enabled"] is True


def test_claude_code_hook_commands_pin_the_installing_interpreter():
    """The hook shell's PATH may front /usr/bin, where bare `python3` is Xcode's 3.9."""
    with (
        tempfile.TemporaryDirectory() as d,
        mock.patch.object(agent_wiring, "BORING_HOME", str(_with_binary(Path(d) / "home"))),
    ):
        settings = Path(d) / "settings.json"
        agent_wiring.wire_claude_code(settings)
        data = json.loads(settings.read_text(encoding="utf-8"))
        commands = [
            h["command"] for groups in data["hooks"].values() for group in groups for h in group["hooks"]
        ]
        assert len(commands) == 4
        # With the binary running every hook, all four are `drudge hook`; no script is left.
        assert all("drudge hook" in c for c in commands), commands

    # Without the binary the Python scripts are what runs, and each one is pinned.
    with (
        tempfile.TemporaryDirectory() as d,
        mock.patch.object(agent_wiring, "BORING_HOME", str(_with_binary(Path(d) / "home"))),
        redirect_stderr(io.StringIO()),
    ):
        (Path(d) / "home" / "drudge" / "target" / "release" / "drudge").unlink()
        settings = Path(d) / "settings.json"
        agent_wiring.wire_claude_code(settings)
        data = json.loads(settings.read_text(encoding="utf-8"))
        commands = [
            h["command"] for groups in data["hooks"].values() for group in groups for h in group["hooks"]
        ]
        scripts = [c for c in commands if "drudge hook" not in c]
        assert len(scripts) == 4
        for command in scripts:
            assert command.split(" ", 1)[0] == sys.executable
        assert os.path.isabs(sys.executable)
        assert not any(command.startswith("python3 ") for command in commands)


def test_wire_claude_code_adds_the_rules_hook_beside_recall():
    """The rules hook rides UserPromptSubmit in its own entry, idempotently."""
    with (
        tempfile.TemporaryDirectory() as d,
        mock.patch.object(agent_wiring, "BORING_HOME", str(_with_binary(Path(d) / "home"))),
    ):
        settings = Path(d) / "settings.json"
        result = agent_wiring.wire_claude_code(settings)
        assert result["changed"] is True
        data = json.loads(settings.read_text(encoding="utf-8"))
        commands = [h["command"] for group in data["hooks"]["UserPromptSubmit"] for h in group["hooks"]]
        assert len(commands) == 2
        assert any(c.endswith("/drudge/target/release/drudge hook rules") for c in commands)
        assert any(c.endswith("/drudge/target/release/drudge hook recall") for c in commands)
        second = agent_wiring.wire_claude_code(settings)
        assert second["changed"] is False, "a second run must add nothing"
        data = json.loads(settings.read_text(encoding="utf-8"))
        commands = [h["command"] for group in data["hooks"]["UserPromptSubmit"] for h in group["hooks"]]
        assert len(commands) == 2


def test_without_the_host_binary_recall_and_rules_stay_python_and_install_warns():
    """No `drudge` binary → a registered `drudge hook` would exit 127 on every prompt. The install
    registers the Python hooks instead (and leaves an existing Python registration alone), says how
    to build the binary on stderr, and registers the drudge command only once the binary runs."""
    with tempfile.TemporaryDirectory() as d:
        home = _fake_checkout(Path(d) / "home")
        (home / "drudge" / "target" / "release" / "drudge").unlink()
        settings = Path(d) / "settings.json"
        existing = f"python3 {home}/hooks/rules.py"
        settings.write_text(
            json.dumps(
                {
                    "hooks": {
                        "UserPromptSubmit": [
                            {
                                "matcher": "",
                                "hooks": [{"type": "command", "command": existing, "timeout": 10}],
                            }
                        ]
                    }
                }
            ),
            encoding="utf-8",
        )
        err = io.StringIO()
        with mock.patch.object(agent_wiring, "BORING_HOME", str(home)), redirect_stderr(err):
            agent_wiring.wire_claude_code(settings)
        commands = [
            h["command"]
            for g in json.loads(settings.read_text())["hooks"]["UserPromptSubmit"]
            for h in g["hooks"]
        ]
        assert not any("drudge hook" in c for c in commands), commands
        assert existing in commands
        assert any(c.endswith("/hooks/recall.py") for c in commands), commands
        assert "cargo build --release --manifest-path" in err.getvalue(), err.getvalue()

        # The binary appears: the next install moves both registrations to it.
        _with_binary(home)
        with mock.patch.object(agent_wiring, "BORING_HOME", str(home)):
            agent_wiring.wire_claude_code(settings)
        commands = [
            h["command"]
            for g in json.loads(settings.read_text())["hooks"]["UserPromptSubmit"]
            for h in g["hooks"]
        ]
        assert sorted(c.rsplit(" ", 1)[-1] for c in commands) == ["recall", "rules"], commands
        assert all("drudge hook" in c for c in commands), commands


def _session_start_commands(settings: Path) -> list[tuple[str, dict]]:
    data = json.loads(settings.read_text(encoding="utf-8"))
    return [(h["command"], h) for g in data["hooks"].get("SessionStart", []) for h in g["hooks"]]


def test_session_start_is_a_drudge_hook_when_the_binary_knows_it():
    """The installed binary runs `hook session-start --help` (exit 0): SessionStart registers
    `drudge hook session-start`, keeps the async flag and timeout, and a second install is a no-op."""
    with tempfile.TemporaryDirectory() as d:
        home = _fake_checkout(Path(d) / "home")
        settings = Path(d) / "settings.json"
        with mock.patch.object(agent_wiring, "BORING_HOME", str(home)):
            agent_wiring.wire_claude_code(settings)
            again = agent_wiring.wire_claude_code(settings)
        assert again["changed"] is False
        [(command, entry)] = _session_start_commands(settings)
        assert command == f"{home}/drudge/target/release/drudge hook session-start"
        assert entry["timeout"] == 15 and entry["async"] is True


def test_session_start_stays_python_when_the_binary_does_not_know_it():
    """An older build exits 2 on `hook session-start`: registering it would fail every session
    start. The Python script is registered, the other hooks still move to the binary, and the
    warning names the hook."""
    with tempfile.TemporaryDirectory() as d:
        home = _fake_checkout(Path(d) / "home")
        binary = home / "drudge" / "target" / "release" / "drudge"
        binary.write_text('#!/bin/sh\n[ "${2:-}" = session-start ] && exit 2\nexit 0\n', encoding="utf-8")
        settings = Path(d) / "settings.json"
        err = io.StringIO()
        with mock.patch.object(agent_wiring, "BORING_HOME", str(home)), redirect_stderr(err):
            agent_wiring.wire_claude_code(settings)
        [(command, _)] = _session_start_commands(settings)
        assert command.endswith(f"{home}/agents/claude-code/session-start-recall.py"), command
        assert "hook session-start" in err.getvalue(), err.getvalue()
        prompts = [
            h["command"]
            for g in json.loads(settings.read_text())["hooks"]["UserPromptSubmit"]
            for h in g["hooks"]
        ]
        assert all("drudge hook" in c for c in prompts), prompts

        # The binary is rebuilt: the next install moves the Python entry in place, not beside it.
        binary.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        with mock.patch.object(agent_wiring, "BORING_HOME", str(home)):
            agent_wiring.wire_claude_code(settings)
        [(command, entry)] = _session_start_commands(settings)
        assert command == f"{home}/drudge/target/release/drudge hook session-start"
        assert entry["timeout"] == 15 and entry["async"] is True


def test_a_binary_rolled_back_to_an_old_build_moves_all_four_hooks_back_to_python():
    """Installed with a new binary, then the binary goes back to a build that exits 2 on every
    hook: the next install puts this checkout's four registrations back on the Python scripts in
    place (timeout and async kept, a foreign hook and another checkout's distill untouched) and
    the warning is true."""
    with tempfile.TemporaryDirectory() as d:
        home = _fake_checkout(Path(d) / "home")
        other = _fake_checkout(Path(d) / "other")
        settings = Path(d) / "settings.json"
        with mock.patch.object(agent_wiring, "BORING_HOME", str(home)):
            agent_wiring.wire_claude_code(settings)
        data = json.loads(settings.read_text(encoding="utf-8"))
        foreign = {"type": "command", "command": "/usr/local/bin/their-hook", "timeout": 3}
        data["hooks"]["UserPromptSubmit"].append({"matcher": "", "hooks": [foreign]})
        data["hooks"]["PreCompact"] = [
            {
                "matcher": "",
                "hooks": [
                    {
                        "type": "command",
                        "command": f"{other}/drudge/target/release/drudge hook distill",
                        "timeout": 130,
                    }
                ],
            }
        ]
        settings.write_text(json.dumps(data), encoding="utf-8")
        before = json.loads(settings.read_text(encoding="utf-8"))
        assert sum("drudge hook" in c for c, _ in _all_commands(before)) == 5

        (home / "drudge" / "target" / "release" / "drudge").write_text(
            "#!/bin/sh\nexit 2\n", encoding="utf-8"
        )
        err = io.StringIO()
        out = io.StringIO()
        with (
            mock.patch.object(agent_wiring, "BORING_HOME", str(home)),
            redirect_stderr(err),
            redirect_stdout(out),
        ):
            result = agent_wiring.wire_claude_code(settings)
            again = agent_wiring.wire_claude_code(settings)
        assert result["changed"] is True and again["changed"] is False
        after = json.loads(settings.read_text(encoding="utf-8"))
        commands = dict(_all_commands(after))
        for role in (
            "hooks/distill-session.py",
            "hooks/recall.py",
            "hooks/rules.py",
            "agents/claude-code/session-start-recall.py",
        ):
            [(c, h)] = [(c, h) for c, h in _all_commands(after) if c.endswith(f"{home}/{role}")]
            assert not c.startswith(str(home / "drudge")), c
        assert not any(c.startswith(f"{home}/drudge") for c in commands), commands
        assert commands["/usr/local/bin/their-hook"]["timeout"] == 3
        assert commands[f"{other}/drudge/target/release/drudge hook distill"]["timeout"] == 130
        start = next(h for c, h in _all_commands(after) if c.endswith("session-start-recall.py"))
        assert start["timeout"] == 15 and start["async"] is True
        recall = next(h for c, h in _all_commands(after) if c.endswith("/hooks/recall.py"))
        assert recall["timeout"] == 10
        assert "moved 4 `drudge hook` registration(s) back" in out.getvalue(), out.getvalue()


def _all_commands(data: dict) -> list[tuple[str, dict]]:
    return [(h["command"], h) for groups in data["hooks"].values() for g in groups for h in g["hooks"]]


def test_the_duplicate_check_sees_both_forms_of_session_start():
    """Python script and `drudge hook session-start` side by side inject the card twice; a
    registration whose binary is gone exits 127 at every session start."""
    with tempfile.TemporaryDirectory() as d:
        home = _fake_checkout(Path(d) / "home")
        settings = Path(d) / "settings.json"
        binary_cmd = f"{home}/drudge/target/release/drudge hook session-start"
        python_cmd = f"python3 {home}/agents/claude-code/session-start-recall.py"
        settings.write_text(
            json.dumps(
                {
                    "hooks": {
                        "SessionStart": [
                            {"matcher": "", "hooks": [{"type": "command", "command": c}]}
                            for c in (binary_cmd, python_cmd)
                        ]
                    }
                }
            ),
            encoding="utf-8",
        )

        def check() -> tuple[int, str]:
            err = io.StringIO()
            with (
                mock.patch.object(agent_wiring, "BORING_HOME", str(home)),
                mock.patch.object(agent_wiring, "_REGISTRATION_FILES", (("claude-code", str(settings)),)),
                redirect_stdout(io.StringIO()),
                redirect_stderr(err),
            ):
                return agent_wiring._report_duplicate_registrations(), err.getvalue()

        rc, err = check()
        assert rc != 0 and "hook_registered_twice" in err and "session-start" in err, err
        (home / "drudge" / "target" / "release" / "drudge").unlink()
        rc, err = check()
        assert "hook_binary_missing agent=claude-code hook=session-start" in err, err


def test_registration_check_flags_a_drudge_hook_whose_binary_is_missing():
    """Wired on paper, exit 127 in practice: --check-registrations must not be green."""
    with tempfile.TemporaryDirectory() as d:
        home = _fake_checkout(Path(d) / "home")
        settings = Path(d) / "settings.json"
        command = f"{home}/drudge/target/release/drudge hook recall"
        settings.write_text(
            json.dumps(
                {
                    "hooks": {
                        "UserPromptSubmit": [
                            {"matcher": "", "hooks": [{"type": "command", "command": command}]}
                        ]
                    }
                }
            ),
            encoding="utf-8",
        )

        def check() -> tuple[int, str]:
            err = io.StringIO()
            with (
                mock.patch.object(agent_wiring, "BORING_HOME", str(home)),
                mock.patch.object(agent_wiring, "_REGISTRATION_FILES", (("claude-code", str(settings)),)),
                redirect_stdout(io.StringIO()),
                redirect_stderr(err),
            ):
                return agent_wiring._report_duplicate_registrations(), err.getvalue()

        assert check() == (0, "")
        (home / "drudge" / "target" / "release" / "drudge").unlink()
        rc, err = check()
        assert rc != 0
        assert "hook_binary_missing" in err, err


def test_pinning_does_not_re_register_a_hook_already_wired_with_bare_python3():
    with tempfile.TemporaryDirectory() as d:
        home = Path(d) / "oh-my-boring"
        (home / "hooks").mkdir(parents=True)
        (home / "hooks" / "recall.py").write_text("# recall\n", encoding="utf-8")
        _with_binary(home)

        settings = Path(d) / "settings.json"
        original = f"python3 {home}/hooks/recall.py"
        settings.write_text(
            json.dumps(
                {
                    "hooks": {
                        "UserPromptSubmit": [
                            {
                                "matcher": "",
                                "hooks": [{"type": "command", "command": original}],
                            }
                        ]
                    }
                }
            ),
            encoding="utf-8",
        )

        with mock.patch.object(agent_wiring, "BORING_HOME", str(home)):
            agent_wiring.wire_claude_code(settings)

        data = json.loads(settings.read_text(encoding="utf-8"))
        recall_commands = [
            h["command"]
            for groups in data["hooks"].values()
            for group in groups
            for h in group["hooks"]
            if "recall" in h["command"] and "session-start" not in h["command"]
        ]
        # The bare-python3 entry is this checkout's recall: it becomes the drudge hook (one
        # entry, not the old one plus a new one).
        assert recall_commands == [f"{home}/drudge/target/release/drudge hook recall"]
        assert original not in recall_commands


def _fake_checkout(root: Path) -> Path:
    """A fake oh-my-boring checkout mirroring the real repo's layout.

    hooks/distill-session.py, hooks/recall.py and hooks/rules.py are symlinks into
    agents/claude-code/ (real files there); agents/claude-code/session-start-recall.py is a
    real file. The old fixture wrote real files at hooks/*.py, which is exactly why the
    resolved-path detection passed its test while failing on the real repo.
    """
    claude_dir = root / "agents" / "claude-code"
    claude_dir.mkdir(parents=True, exist_ok=True)
    hooks_dir = root / "hooks"
    hooks_dir.mkdir(parents=True, exist_ok=True)
    for name in ("distill-session.py", "recall.py", "rules.py"):
        (claude_dir / name).write_text("# stub\n", encoding="utf-8")
        (hooks_dir / name).symlink_to(Path("..") / "agents" / "claude-code" / name)
    (claude_dir / "session-start-recall.py").write_text("# stub\n", encoding="utf-8")
    marker = root / "agents" / "shared" / "agent_wiring.py"
    marker.parent.mkdir(parents=True, exist_ok=True)
    marker.write_text("# stub\n", encoding="utf-8")
    return _with_binary(root)


def _with_binary(root: Path) -> Path:
    """The host `drudge` binary the recall/rules hooks run, as an executable stub."""
    binary = root / "drudge" / "target" / "release" / "drudge"
    binary.parent.mkdir(parents=True, exist_ok=True)
    binary.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    binary.chmod(0o755)
    return root


def test_wire_claude_code_repoints_roles_registered_from_another_checkout():
    """Every role registered once, pointing at the current checkout — the other checkout's
    registrations go, however their commands spell the script.

    Measured 2026-10-01: ~/.claude/settings.json carried all four roles from both the main
    checkout and this one, so every session got recall injected twice and was distilled twice
    (2026-09-30 e1c7377b). Two checkouts are two files, so the old resolved-file comparison
    never saw the duplication — and the first fix still missed the three symlinked roles,
    because resolving hooks/recall.py lands on agents/claude-code/recall.py, which matches no
    role; only the real file session-start-recall.py was repointed (independent verification,
    2026-10-01). Here checkout B's distill rides in the nohup shell wrapper the old installer
    wrote, through a `~` symlink, so the wrapper's script token has to count.
    """
    with tempfile.TemporaryDirectory() as d:
        base = Path(d)
        checkout_a = _fake_checkout(base / "a")
        checkout_b = _fake_checkout(base / "b")
        fake_home = base / "home"
        fake_home.mkdir()
        (fake_home / "oh-my-boring").symlink_to(checkout_b)

        py = sys.executable

        def cmd(root: Path, role: str) -> str:
            return f"{py} {root}/{role}"

        wrapped_distill = (
            'f=$(mktemp); cat >"$f"; nohup sh -c \''
            'python3 ~/oh-my-boring/hooks/distill-session.py < "$0"; '
            'rm -f "$0"\' "$f" >/dev/null 2>&1 &'
        )

        settings = Path(d) / "settings.json"
        settings.write_text(
            json.dumps(
                {
                    "hooks": {
                        "SessionEnd": [
                            {
                                "matcher": "",
                                "hooks": [
                                    {
                                        "type": "command",
                                        "command": cmd(checkout_a, "hooks/distill-session.py"),
                                        "timeout": 130,
                                        "async": True,
                                    }
                                ],
                            },
                            {"matcher": "", "hooks": [{"type": "command", "command": wrapped_distill}]},
                        ],
                        "UserPromptSubmit": [
                            {
                                "matcher": "",
                                "hooks": [{"type": "command", "command": cmd(r, role), "timeout": 10}],
                            }
                            for r in (checkout_a, checkout_b)
                            for role in ("hooks/recall.py", "hooks/rules.py")
                        ],
                        "SessionStart": [
                            {
                                "matcher": "",
                                "hooks": [
                                    {
                                        "type": "command",
                                        "command": cmd(r, "agents/claude-code/session-start-recall.py"),
                                        "timeout": 15,
                                        "async": True,
                                    }
                                ],
                            }
                            for r in (checkout_a, checkout_b)
                        ],
                    }
                }
            ),
            encoding="utf-8",
        )

        with (
            mock.patch.object(agent_wiring, "BORING_HOME", str(checkout_a)),
            mock.patch.dict(os.environ, {"HOME": str(fake_home)}),
        ):
            result = agent_wiring.wire_claude_code(settings)
            second = agent_wiring.wire_claude_code(settings)

        assert result["changed"] is True
        assert second["changed"] is False, "a second run must add nothing"
        data = json.loads(settings.read_text(encoding="utf-8"))
        commands = [
            h["command"] for groups in data["hooks"].values() for group in groups for h in group["hooks"]
        ]
        assert len(commands) == 4, commands
        for role in agent_wiring._CLAUDE_CODE_ROLE_SCRIPTS:
            if role in agent_wiring._DRUDGE_HOOK_ROLES.values():
                name = {r: n for n, r in agent_wiring._DRUDGE_HOOK_ROLES.items()}[role]
                want = f"{checkout_a}/drudge/target/release/drudge hook {name}"
                assert [c for c in commands if c.endswith(f"drudge hook {name}")] == [want], (role, commands)
                assert not [c for c in commands if c.endswith(f"/{role}")], (role, commands)
                continue
            assert [c for c in commands if c.endswith(f"/{role}")] == [cmd(checkout_a, role)], (
                role,
                commands,
            )


def test_wire_claude_code_leaves_a_strangers_recall_hook_untouched():
    """Role matching must not claim a hooks/recall.py that is not inside a checkout.

    The checkout test for "ours" is the agent_wiring.py beside the scripts; a directory that
    lacks it is a stranger's, and its registrations — even of a path that spells like our
    role — survive the drop pass and do not satisfy _already_wired.
    """
    with tempfile.TemporaryDirectory() as d:
        checkout_a = _fake_checkout(Path(d) / "a")
        stranger = Path(d) / "stranger"
        (stranger / "hooks").mkdir(parents=True)
        (stranger / "hooks" / "recall.py").write_text("# not ours\n", encoding="utf-8")
        original = f"{sys.executable} {stranger}/hooks/recall.py"

        settings = Path(d) / "settings.json"
        settings.write_text(
            json.dumps(
                {
                    "hooks": {
                        "UserPromptSubmit": [
                            {"matcher": "", "hooks": [{"type": "command", "command": original}]}
                        ]
                    }
                }
            ),
            encoding="utf-8",
        )

        with mock.patch.object(agent_wiring, "BORING_HOME", str(checkout_a)):
            agent_wiring.wire_claude_code(settings)

        data = json.loads(settings.read_text(encoding="utf-8"))
        commands = [h["command"] for group in data["hooks"]["UserPromptSubmit"] for h in group["hooks"]]
        assert commands.count(original) == 1, commands
        assert f"{checkout_a}/drudge/target/release/drudge hook recall" in commands


def test_install_moves_this_checkouts_python_recall_and_rules_to_drudge_hook():
    """An install over a settings.json that still runs hooks/recall.py rewrites that entry in
    place (timeout kept) instead of adding the drudge hook beside it — both would recall on every
    prompt. Rerunning changes nothing."""
    with tempfile.TemporaryDirectory() as d:
        checkout = _fake_checkout(Path(d) / "a")
        settings = Path(d) / "settings.json"
        old = {
            "UserPromptSubmit": [
                {
                    "matcher": "",
                    "hooks": [
                        {"type": "command", "command": f"python3 {checkout}/hooks/{name}.py", "timeout": 10}
                    ],
                }
                for name in ("recall", "rules")
            ]
        }
        settings.write_text(json.dumps({"hooks": old}), encoding="utf-8")

        with mock.patch.object(agent_wiring, "BORING_HOME", str(checkout)):
            agent_wiring.wire_claude_code(settings)
            second = agent_wiring.wire_claude_code(settings)

        assert second["changed"] is False
        data = json.loads(settings.read_text(encoding="utf-8"))
        entries = [h for g in data["hooks"]["UserPromptSubmit"] for h in g["hooks"]]
        assert [h["command"] for h in entries] == [
            f"{checkout}/drudge/target/release/drudge hook recall",
            f"{checkout}/drudge/target/release/drudge hook rules",
        ]
        assert all(h["timeout"] == 10 for h in entries)


def test_duplicate_check_sees_the_python_and_drudge_form_of_one_hook_side_by_side():
    """The per-script count cannot see a drudge hook (no script file) nor the old and the new form
    of one role together, and that pair recalls twice on every prompt."""
    with tempfile.TemporaryDirectory() as d:
        checkout = _fake_checkout(Path(d) / "a")
        settings = Path(d) / "settings.json"
        commands = [
            f"python3 {checkout}/hooks/recall.py",
            f"{checkout}/drudge/target/release/drudge hook recall",
        ]
        settings.write_text(
            json.dumps(
                {
                    "hooks": {
                        "UserPromptSubmit": [
                            {"matcher": "", "hooks": [{"type": "command", "command": c} for c in commands]}
                        ]
                    }
                }
            ),
            encoding="utf-8",
        )
        err = io.StringIO()
        with (
            mock.patch.object(agent_wiring, "BORING_HOME", str(checkout)),
            mock.patch.object(agent_wiring, "_REGISTRATION_FILES", (("claude-code", str(settings)),)),
            redirect_stdout(io.StringIO()),
            redirect_stderr(err),
        ):
            rc = agent_wiring._report_duplicate_registrations()
        assert rc != 0
        assert "drudge hook recall" in err.getvalue(), err.getvalue()


def test_duplicate_registrations_count_the_same_role_from_two_checkouts():
    """A role registered once per checkout is invisible to the per-script count: the two
    commands resolve to different files, and only files under BORING_HOME are counted anyway,
    so every role sat in ~/.claude/settings.json twice (main and migration) while doctor (d5e)
    printed duplicates=0. The role pass has to see it — this test dies on a scratch copy
    without the role counting.
    """
    with tempfile.TemporaryDirectory() as d:
        base = Path(d)
        checkout_a = _fake_checkout(base / "a")
        checkout_b = _fake_checkout(base / "b")

        settings = base / "settings.json"
        settings.write_text(
            json.dumps(
                {
                    "hooks": {
                        "UserPromptSubmit": [
                            {
                                "matcher": "",
                                "hooks": [
                                    {
                                        "type": "command",
                                        "command": f"{sys.executable} {root}/hooks/recall.py",
                                    }
                                    for root in (checkout_a, checkout_b)
                                ],
                            }
                        ]
                    }
                }
            ),
            encoding="utf-8",
        )

        out = io.StringIO()
        err = io.StringIO()
        with (
            mock.patch.object(agent_wiring, "BORING_HOME", str(checkout_a)),
            mock.patch.object(agent_wiring, "_REGISTRATION_FILES", (("claude-code", str(settings)),)),
            redirect_stdout(out),
            redirect_stderr(err),
        ):
            rc = agent_wiring._report_duplicate_registrations()

        assert rc != 0
        assert "role=hooks/recall.py" in err.getvalue(), err.getvalue()
        assert str(checkout_a.resolve()) in err.getvalue()
        assert str(checkout_b.resolve()) in err.getvalue()


def test_duplicate_registrations_pass_when_every_role_is_registered_once():
    with tempfile.TemporaryDirectory() as d:
        checkout_a = _fake_checkout(Path(d) / "a")

        settings = Path(d) / "settings.json"
        settings.write_text(
            json.dumps(
                {
                    "hooks": {
                        "UserPromptSubmit": [
                            {
                                "matcher": "",
                                "hooks": [
                                    {
                                        "type": "command",
                                        "command": f"{sys.executable} {checkout_a}/{role}",
                                    }
                                    for role in agent_wiring._CLAUDE_CODE_ROLE_SCRIPTS
                                ],
                            }
                        ]
                    }
                }
            ),
            encoding="utf-8",
        )

        out = io.StringIO()
        err = io.StringIO()
        with (
            mock.patch.object(agent_wiring, "BORING_HOME", str(checkout_a)),
            mock.patch.object(agent_wiring, "_REGISTRATION_FILES", (("claude-code", str(settings)),)),
            redirect_stdout(out),
            redirect_stderr(err),
        ):
            rc = agent_wiring._report_duplicate_registrations()

        assert rc == 0, err.getvalue()


def _report_for_events(checkout: Path, base: Path, events: list):
    """Run the registration check on a settings file that registers distill-session.py once
    under each listed event name (repeat a name to register it twice under that event)."""
    command = f"{sys.executable} {checkout}/agents/claude-code/distill-session.py"
    hooks = {}
    for event in events:
        hooks.setdefault(event, [{"matcher": "", "hooks": []}])[0]["hooks"].append(
            {"type": "command", "command": command}
        )
    settings = base / "settings.json"
    settings.write_text(json.dumps({"hooks": hooks}), encoding="utf-8")
    err = io.StringIO()
    with (
        mock.patch.object(agent_wiring, "BORING_HOME", str(checkout)),
        mock.patch.object(agent_wiring, "_REGISTRATION_FILES", (("claude-code", str(settings)),)),
        redirect_stdout(io.StringIO()),
        redirect_stderr(err),
    ):
        rc = agent_wiring._report_duplicate_registrations()
    return rc, err.getvalue()


def test_same_script_under_two_different_events_is_not_a_duplicate():
    """Control: SessionEnd + PreCompact each run distill-session.py once. The count used to be
    per script across events, so this read as 'registered twice' (doctor d5e false alarm)."""
    with tempfile.TemporaryDirectory() as d:
        checkout = _fake_checkout(Path(d) / "a")
        rc, err = _report_for_events(checkout, Path(d), ["SessionEnd", "PreCompact"])
        assert rc == 0, err


def test_same_script_twice_under_one_event_is_still_a_duplicate():
    """Mutant: the same event registered twice must still go red, with the event named."""
    with tempfile.TemporaryDirectory() as d:
        checkout = _fake_checkout(Path(d) / "a")
        rc, err = _report_for_events(checkout, Path(d), ["PreCompact", "PreCompact"])
        assert rc != 0
        assert "event=PreCompact" in err and "count=2" in err, err


def test_drop_duplicate_hooks_removes_a_role_registered_from_a_deleted_checkout():
    """Claude settings have the same hole: a role rooted at a checkout that no longer
    exists matched no role at all, so it survived every install."""
    with tempfile.TemporaryDirectory() as d:
        base = Path(d)
        checkout_a = _fake_checkout(base / "a")
        gone = base / "deleted-checkout"  # never created
        dead = f"{sys.executable} {gone}/hooks/recall.py"
        settings = {
            "hooks": {
                "UserPromptSubmit": [
                    {"matcher": "", "hooks": [{"type": "command", "command": dead, "timeout": 10}]}
                ]
            }
        }

        ours = f"{sys.executable} {checkout_a}/hooks/recall.py"
        with mock.patch.object(agent_wiring, "BORING_HOME", str(checkout_a)):
            removed = agent_wiring._drop_duplicate_hooks(settings, (ours,))

        assert removed == 1, removed
        commands = [h["command"] for g in settings["hooks"]["UserPromptSubmit"] for h in g["hooks"]]
        assert dead not in commands, commands


def _python_distill_settings(checkout: Path, events=("SessionEnd", "PreCompact")) -> dict:
    """What a machine installed before the port has: the Python distill under each event, with the
    timeout and async the installer wrote."""
    command = f"{sys.executable} {checkout}/hooks/distill-session.py"
    return {
        "hooks": {
            event: [
                {
                    "matcher": "",
                    "hooks": [{"type": "command", "command": command, "timeout": 130, "async": True}],
                }
            ]
            for event in events
        }
    }


def _distill_commands(settings_file: Path) -> dict:
    data = json.loads(settings_file.read_text(encoding="utf-8"))
    return {
        event: [h["command"] for g in groups for h in g["hooks"] if "distill" in h["command"]]
        for event, groups in data["hooks"].items()
        if any("distill" in h["command"] for g in groups for h in g["hooks"])
    }


def test_install_twice_moves_distill_under_both_events_to_drudge_in_place():
    """SessionEnd and PreCompact each run the Python distill; the install rewrites both in place
    (timeout 130 and async stay), adds nothing beside them, and a second run changes nothing."""
    with tempfile.TemporaryDirectory() as d:
        checkout = _fake_checkout(Path(d) / "a")
        settings = Path(d) / "settings.json"
        settings.write_text(json.dumps(_python_distill_settings(checkout)), encoding="utf-8")
        with mock.patch.object(agent_wiring, "BORING_HOME", str(checkout)):
            first = agent_wiring.wire_claude_code(settings)
            second = agent_wiring.wire_claude_code(settings)
        assert first["changed"] is True
        assert second["changed"] is False, "a second run must add nothing"
        want = f"{checkout}/drudge/target/release/drudge hook distill"
        assert _distill_commands(settings) == {"SessionEnd": [want], "PreCompact": [want]}
        data = json.loads(settings.read_text(encoding="utf-8"))
        for event in ("SessionEnd", "PreCompact"):
            entry = next(h for g in data["hooks"][event] for h in g["hooks"])
            assert (entry["timeout"], entry["async"]) == (130, True), (event, entry)
        assert "distill-session.py" not in settings.read_text(encoding="utf-8")


def test_install_from_another_checkout_repoints_distill_in_place_and_keeps_precompact():
    """The registration is in checkout A while the install runs from B: both events end up on B's
    command, and PreCompact, which the installer never creates, does not disappear."""
    with tempfile.TemporaryDirectory() as d:
        checkout_a = _fake_checkout(Path(d) / "a")
        checkout_b = _fake_checkout(Path(d) / "b")
        settings = Path(d) / "settings.json"
        settings.write_text(json.dumps(_python_distill_settings(checkout_a)), encoding="utf-8")
        with mock.patch.object(agent_wiring, "BORING_HOME", str(checkout_b)):
            agent_wiring.wire_claude_code(settings)
            second = agent_wiring.wire_claude_code(settings)
        assert second["changed"] is False
        want = f"{checkout_b}/drudge/target/release/drudge hook distill"
        assert _distill_commands(settings) == {"SessionEnd": [want], "PreCompact": [want]}


def test_install_with_a_drudge_distill_of_another_checkout_repoints_it_in_place():
    with tempfile.TemporaryDirectory() as d:
        checkout_a = _fake_checkout(Path(d) / "a")
        checkout_b = _fake_checkout(Path(d) / "b")
        settings = Path(d) / "settings.json"
        old = f"{checkout_a}/drudge/target/release/drudge hook distill"
        settings.write_text(
            json.dumps(
                {
                    "hooks": {
                        event: [
                            {"matcher": "", "hooks": [{"type": "command", "command": old, "timeout": 130}]}
                        ]
                        for event in ("SessionEnd", "PreCompact")
                    }
                }
            ),
            encoding="utf-8",
        )
        with mock.patch.object(agent_wiring, "BORING_HOME", str(checkout_b)):
            agent_wiring.wire_claude_code(settings)
        want = f"{checkout_b}/drudge/target/release/drudge hook distill"
        assert _distill_commands(settings) == {"SessionEnd": [want], "PreCompact": [want]}


def test_a_binary_that_does_not_know_hook_distill_leaves_settings_alone_and_warns():
    """An older build has the file and exits 2 on `hook distill`; registering it would lose every
    session end silently. Settings stay byte for byte, and the install says why."""
    with tempfile.TemporaryDirectory() as d:
        checkout = _fake_checkout(Path(d) / "a")
        binary = checkout / "drudge" / "target" / "release" / "drudge"
        binary.write_text('#!/bin/sh\n[ "${2:-}" = distill ] && exit 2\nexit 0\n', encoding="utf-8")
        binary.chmod(0o755)
        settings = Path(d) / "settings.json"
        with mock.patch.object(agent_wiring, "BORING_HOME", str(checkout)):
            agent_wiring.wire_claude_code(settings)
        # A settled install first (recall, rules and the session-start hook as the installer writes
        # them); then the Python distill under both events, which must survive the second run.
        data = json.loads(settings.read_text(encoding="utf-8"))
        assert _distill_commands(settings) == {
            "SessionEnd": [f"{sys.executable} {checkout}/hooks/distill-session.py"]
        }
        data["hooks"]["PreCompact"] = _python_distill_settings(checkout, ("PreCompact",))["hooks"][
            "PreCompact"
        ]
        settings.write_text(json.dumps(data), encoding="utf-8")
        before = settings.read_bytes()
        err = io.StringIO()
        with mock.patch.object(agent_wiring, "BORING_HOME", str(checkout)), redirect_stderr(err):
            result = agent_wiring.wire_claude_code(settings)
        assert result["changed"] is False
        assert settings.read_bytes() == before
        assert "does not know `hook distill`" in err.getvalue(), err.getvalue()


def test_registered_in_one_checkout_installed_from_another_whose_binary_cannot_run_distill():
    """The two conditions together: registrations point at checkout A, the install runs from B, and
    B's binary is old (rc 2 on `hook distill`), absent, or the registration is already drudge form.
    Both events keep A's command, nothing is dropped or added for distill, and the install warns."""
    old_binary = '#!/bin/sh\n[ "${2:-}" = distill ] && exit 2\nexit 0\n'
    for label, body, drudge_form in (
        ("old binary", old_binary, False),
        ("no binary", None, False),
        ("old binary, drudge-form registration", old_binary, True),
    ):
        with tempfile.TemporaryDirectory() as d:
            checkout_a = _fake_checkout(Path(d) / "a")
            checkout_b = _fake_checkout(Path(d) / "b")
            binary = checkout_b / "drudge" / "target" / "release" / "drudge"
            if body is None:
                binary.unlink()
            else:
                binary.write_text(body, encoding="utf-8")
                binary.chmod(0o755)
            settings = Path(d) / "settings.json"
            doc = _python_distill_settings(checkout_a)
            if drudge_form:
                command = f"{checkout_a}/drudge/target/release/drudge hook distill"
                for groups in doc["hooks"].values():
                    groups[0]["hooks"][0]["command"] = command
            settings.write_text(json.dumps(doc), encoding="utf-8")
            want = _distill_commands(settings)
            err = io.StringIO()
            out = io.StringIO()
            with (
                mock.patch.object(agent_wiring, "BORING_HOME", str(checkout_b)),
                redirect_stderr(err),
                redirect_stdout(out),
            ):
                agent_wiring.wire_claude_code(settings)
                settled = settings.read_bytes()
                again = agent_wiring.wire_claude_code(settings)
            assert _distill_commands(settings) == want, (label, _distill_commands(settings))
            assert again["changed"] is False and settings.read_bytes() == settled, label
            assert "removed" not in out.getvalue(), (label, out.getvalue())
            assert "distill" in err.getvalue() and "WARNING" in err.getvalue(), (label, err.getvalue())


def _install_with_old_binary(d: str, doc_for, label: str):
    """Install from checkout B whose binary exits 2 on `hook distill`, over the settings `doc_for`
    builds from (a checkout A path, B). Returns (settings file, B, output, error text)."""
    checkout_a = Path(d) / "a"
    checkout_b = _fake_checkout(Path(d) / "b")
    binary = checkout_b / "drudge" / "target" / "release" / "drudge"
    binary.write_text('#!/bin/sh\n[ "${2:-}" = distill ] && exit 2\nexit 0\n', encoding="utf-8")
    binary.chmod(0o755)
    settings = Path(d) / "settings.json"
    settings.write_text(json.dumps(doc_for(checkout_a, checkout_b)), encoding="utf-8")
    err, out = io.StringIO(), io.StringIO()
    with (
        mock.patch.object(agent_wiring, "BORING_HOME", str(checkout_b)),
        redirect_stderr(err),
        redirect_stdout(out),
    ):
        agent_wiring.wire_claude_code(settings)
        settled = settings.read_bytes()
        again = agent_wiring.wire_claude_code(settings)
    assert again["changed"] is False and settings.read_bytes() == settled, label
    return settings, checkout_b, out.getvalue(), err.getvalue()


def test_a_distill_registered_in_a_deleted_checkout_becomes_this_checkouts_python_hook_in_place():
    """A is gone, B's binary cannot run distill: the dead registration (either form) must not be the
    only one left. Each event gets exactly one, this checkout's Python distill."""
    for label, drudge_form in (("python form", False), ("drudge form", True)):
        with tempfile.TemporaryDirectory() as d:

            def doc_for(a, b, drudge_form=drudge_form):
                doc = _python_distill_settings(a)  # `a` was never created: a deleted checkout
                if drudge_form:
                    for groups in doc["hooks"].values():
                        groups[0]["hooks"][0]["command"] = f"{a}/drudge/target/release/drudge hook distill"
                return doc

            settings, b, _, err = _install_with_old_binary(d, doc_for, label)
            want = f"{sys.executable} {b}/hooks/distill-session.py"
            assert _distill_commands(settings) == {"SessionEnd": [want], "PreCompact": [want]}, (
                label,
                _distill_commands(settings),
            )
            assert "WARNING" in err, label


def test_the_same_python_distill_twice_under_one_event_is_cut_to_one_when_the_binary_is_old():
    """Same checkout, same script, twice under SessionEnd: one stays, PreCompact is untouched.
    Checked for this checkout's own registration and for a live other checkout's."""
    for label, owner in (("this checkout", "b"), ("another live checkout", "a")):
        with tempfile.TemporaryDirectory() as d:

            def doc_for(a, b, owner=owner):
                _fake_checkout(a)  # A exists, so its registration is left alone
                doc = _python_distill_settings(a if owner == "a" else b)
                doc["hooks"]["SessionEnd"].append(json.loads(json.dumps(doc["hooks"]["SessionEnd"][0])))
                return doc

            settings, b, out, _ = _install_with_old_binary(d, doc_for, label)
            root = Path(d) / owner
            want = f"{sys.executable} {root}/hooks/distill-session.py"
            assert _distill_commands(settings) == {"SessionEnd": [want], "PreCompact": [want]}, (
                label,
                _distill_commands(settings),
            )
            assert "removed 1 duplicate" in out, (label, out)


def test_registration_check_counts_distill_per_event_not_across_events():
    with tempfile.TemporaryDirectory() as d:
        checkout = _fake_checkout(Path(d) / "a")
        settings = Path(d) / "settings.json"
        command = f"{checkout}/drudge/target/release/drudge hook distill"

        def report(events: list) -> tuple:
            doc = {"hooks": {}}
            for event in events:
                doc["hooks"].setdefault(event, [{"matcher": "", "hooks": []}])[0]["hooks"].append(
                    {"type": "command", "command": command}
                )
            settings.write_text(json.dumps(doc), encoding="utf-8")
            err = io.StringIO()
            with (
                mock.patch.object(agent_wiring, "BORING_HOME", str(checkout)),
                mock.patch.object(agent_wiring, "_REGISTRATION_FILES", (("claude-code", str(settings)),)),
                redirect_stdout(io.StringIO()),
                redirect_stderr(err),
            ):
                return agent_wiring._report_duplicate_registrations(), err.getvalue()

        rc, err = report(["SessionEnd", "PreCompact"])
        assert rc == 0, err
        rc, err = report(["PreCompact", "PreCompact"])
        assert rc != 0 and "drudge hook distill" in err, err


if __name__ == "__main__":
    # Every test_* function in this file runs, in definition order: a hand-kept list left four
    # of them (three of the session-start ones among them) out of guard.sh. Zero found fails.
    from ohmyboring.run_tests import run_all

    run_all(globals(), "agent_wiring")
