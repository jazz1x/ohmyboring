ARG HERMES_BASE
# The engine image the cron cards' binary comes from (same Debian 13 / glibc 2.41 as the base, so
# the copy runs). `make build` makes boring-drudge first; a test build names its own tag.
ARG DRUDGE_IMAGE=boring-drudge
FROM ${DRUDGE_IMAGE} AS drudge

FROM ${HERMES_BASE}

# ~/.hermes is owned by the host user; the base image remaps hermes to HERMES_UID at boot as
# root. Baking the remap in lets the container start as hermes (the base image's supported
# non-root start: uid == id -u hermes), so nothing runs as root (trivy DS-0002).
ARG HERMES_UID=501
ARG HERMES_GID=20

# The v0.23 base no longer ships uv on PATH and its venv has no pip; bring the same uv the base
# pins (pm/lock.json "uv" 0.13.5), fixed by index digest.
COPY --from=ghcr.io/astral-sh/uv:0.13.5@sha256:32a7bb39b496babbd997b0a39a4d66c126bdaf5661b302bf6f06abda8deca6ff /uv /usr/local/bin/uv
# hermes cron runs the cards as `drudge card run <name>` (agents/hermes/run-*.sh).
COPY --from=drudge /usr/local/bin/drudge /usr/local/bin/drudge
# A drudge image built before `card run` existed would copy fine and fail only when cron fires
# (clap rc 2): fail the build instead.
RUN /usr/local/bin/drudge card run --help >/dev/null
COPY pyproject.toml /tmp/ohmyboring/pyproject.toml
RUN cd /opt/hermes && uv pip install --python /opt/hermes/.venv/bin/python3 -r /tmp/ohmyboring/pyproject.toml
# The v0.23 launcher replaces PYTHONPATH with REPO:SITE (scripts/build/launchers.py:66-67), so the
# compose PYTHONPATH=/host/oh-my-boring/src never reaches gateway or its cron scripts (card_door.py
# looks for <scripts>/../../src, which is /src here). A .pth in the venv puts src on every venv python.
RUN /opt/hermes/.venv/bin/python3 -c "import pathlib, sysconfig; pathlib.Path(sysconfig.get_path('purelib'), 'ohmyboring-src.pth').write_text('/host/oh-my-boring/src\n')"
RUN groupmod -o -g "${HERMES_GID}" hermes && usermod -u "${HERMES_UID}" -g "${HERMES_GID}" hermes

# Our patches on top of the pinned hermes tree (agents/hermes/patches/). A patch that does not
# apply FAILS the build (git apply exits non-zero, `set -e`): no silent skip. `patch` is not in the
# image, git is; /opt/hermes is not a git checkout, so git apply works on the plain tree.
COPY agents/hermes/patches/ /tmp/ohmyboring-patches/
RUN set -eu; cd /opt/hermes; \
    for p in /tmp/ohmyboring-patches/*.patch; do echo "applying $p"; git apply --verbose "$p"; done; \
    rm -rf /tmp/ohmyboring-patches

USER hermes
