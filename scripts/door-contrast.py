#!/usr/bin/env python3
"""문 퇴역 대조 — 옛(Python 문 + 트렁크 엔진) 과 새(엔진 직결) 가 같은 요청에 같은 답을 하는지 44 방법+경로로 본다.

한 줄로 돌린다:

    python3 scripts/door-contrast.py            # pg 길 + Surreal 길, 둘 다
    python3 scripts/door-contrast.py --mode pg  # 한 길만

세우는 것 (전부 scratch 포트·scratch 컨테이너, 운영 5432/7700/7710·boring-* 는 안 건드린다):

    fake LLM + 임베딩        127.0.0.1:55750   (해시 기반 결정적 벡터 1024차원, 고정 채팅 답)
    OLD  엔진(트렁크)         127.0.0.1:55751   --pg 55541 / surreal 55542
    OLD  Python 문 → OLD 엔진 127.0.0.1:55752   (옛 클라이언트가 보던 7710 의 자리)
    NEW  엔진(이 브랜치)      127.0.0.1:55753   --pg 55543 / surreal 55544  (문 없이 직접 답)

양쪽은 같은 시료 볼트(복사본 둘)를 각자 `drudge sync` 로 읽어 같은 씨앗에서 시작한다. POST 가 쓰기를
하므로 DB·볼트가 한 쌍씩 따로다. 같은 요청 목록을 옛 문과 새 엔진에 한 줄씩 번갈아 쏘고
상태·content-type·x-boring-search·본문을 비교한다. 줄마다 PASS / DIFF / CANNOT.

정규화는 NORMALIZED_KEYS · 경로 접두 치환 두 가지뿐이고, 실행 끝에 쓰인 것을 전부 찍는다.
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import json
import math
import os
import re
import shutil
import signal
import subprocess
import sys
import threading
import time
import urllib.parse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SEED_DIR = ROOT / "scripts" / "door-contrast" / "seed"
CONTRACT = ROOT / "data" / "contract" / "engine-contract.json"

LLM_PORT = 55750
OLD_ENGINE_PORT = 55751
OLD_DOOR_PORT = 55752
NEW_ENGINE_PORT = 55753
EMBED_DIM = 1024
OWNER_TOKEN = "contrast-owner-token"
OLD_REF_DEFAULT = (
    "b0c5101"  # 트렁크(feat/migration-python) — S1 이전, 문이 slice_history·recall 덧붙임을 하던 때
)

# 스위치가 전부 engine 인 문 — docker-compose.yml boring-door 의 기본값과 같다.
DOOR_SWITCHES = {
    "DOOR_REMEMBER_WRITER": "engine",
    "DOOR_REGISTER_READER": "engine",
    "DOOR_RECALL_READER": "engine",
    "DOOR_VERDICT_WRITER": "engine",
    "DOOR_MEMORY_READER": "engine",
    "DOOR_SEARCH_READER": "engine",
    "DOOR_LINK_WRITER": "engine",
    "DOOR_REREAD_IMPL": "engine",
    "DOOR_EVENTS_OWNER": "engine",
    "DOOR_SYNC_OWNER": "engine",
    "DOOR_COMPACT_OWNER": "engine",
    "DOOR_BRIEF_OWNER": "engine",
}

# ── 정규화 (이것이 전부다 — 끝에 쓰인 것만 찍는다) ────────────────────────────────────────
# 값이 실행 시각·소요 시간·생성 식별자라서 두 번 돌리면 어차피 달라지는 키. 키 이름으로만 건다 —
# 값 모양으로 짐작해 지우지 않는다.
NORMALIZED_KEYS = {
    "latency_ms": "소요 시간",
    "total_ms": "소요 시간",
    "elapsed_ms": "소요 시간",
    "created_at": "행 생성 시각",
    "updated_at": "행 갱신 시각",
    "ts": "사건 시각",
    "uptime_s": "가동 시간",
    "uptime_secs": "가동 시간",
    "build_sha": "빌드 식별자 (옛·새 바이너리가 다름)",
    "version": "빌드 버전 문자열 (옛·새 바이너리가 다름)",
    "reindex_ms": "소요 시간",
    "vacuum_ms": "소요 시간",
    "observed_at": "사건을 받은 시각",
    "observed_timestamp": "사건을 받은 시각",
    "time_unix_nano": "사건을 받은 시각",
    "valid_from": "claim 효력 시작 — 날짜 없는 합성 노트는 두 쪽이 각자 sync 한 시각을 받는다",
}
# SQL 에 ORDER BY 가 없어 DB 가 주는 순서가 곧 답인 목록 — 씨앗은 같아도 물리 행 순서가 DB 마다 달라
# 순서만 갈린다. 이 두 키의 문자열 목록만 정렬해서 비교한다.
UNORDERED_LIST_KEYS = {"graph_neighbors", "semantic_neighbors"}
USED_NORMALIZATIONS: dict[str, int] = {}


def log(message: str) -> None:
    print(f"[contrast] {message}", flush=True)


def fail(message: str) -> None:
    print(f"[contrast] FAIL: {message}", flush=True)
    raise SystemExit(1)


# ── fake LLM + 임베딩 ───────────────────────────────────────────────────────────────────


def fake_embedding(text: str) -> list[float]:
    """토큰 해시를 1024 칸에 ±1 로 더해 정규화한다 — 같은 글은 같은 벡터, 겹치는 말이 많으면 가깝다."""
    vec = [0.0] * EMBED_DIM
    for token in re.findall(r"\w+", text.lower()):
        digest = hashlib.sha256(token.encode("utf-8")).digest()
        vec[int.from_bytes(digest[:4], "big") % EMBED_DIM] += 1.0 if digest[4] & 1 else -1.0
    vec[0] += 0.25  # 빈 글도 영벡터가 되지 않게
    norm = math.sqrt(sum(x * x for x in vec))
    return [x / norm for x in vec]


class FakeLlm(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, roots: list[str]) -> None:
        super().__init__(("127.0.0.1", LLM_PORT), _FakeLlmHandler)
        self.roots = roots
        self.prompt_log: Path | None = None
        self.chat_calls = 0
        self.embed_calls = 0


class _FakeLlmHandler(BaseHTTPRequestHandler):
    server: FakeLlm

    def log_message(self, *_args) -> None:  # noqa: D102
        pass

    def _send(self, payload: dict) -> None:
        body = json.dumps(payload).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self) -> None:  # noqa: N802
        length = int(self.headers.get("content-length") or 0)
        req = json.loads(self.rfile.read(length) or b"{}")
        if self.path.endswith("/embeddings"):
            self.server.embed_calls += 1
            text = req.get("input")
            texts = text if isinstance(text, list) else [text]
            self._send(
                {
                    "object": "list",
                    "data": [
                        {"object": "embedding", "index": i, "embedding": fake_embedding(str(t))}
                        for i, t in enumerate(texts)
                    ],
                    "model": req.get("model", "stub-embed"),
                }
            )
        elif self.path.endswith("/chat/completions"):
            self.server.chat_calls += 1
            prompt = json.dumps(req.get("messages"), ensure_ascii=False, sort_keys=True)
            for root in self.server.roots:  # 양쪽 볼트 경로 차이는 프롬프트 해시에서 뺀다
                prompt = prompt.replace(root, "<VAULT>")
            # 엔진이 호출마다 새로 뽑는 인젝션 울타리 nonce(UNTRUSTED-DATA <16진 16자>)는 두 쪽이 같을 수 없다
            prompt = re.sub(r"(UNTRUSTED-DATA )[0-9a-f]{16}", r"\1<NONCE>", prompt)
            digest = hashlib.sha1(prompt.encode("utf-8")).hexdigest()[:10]
            if self.server.prompt_log is not None:  # 답이 갈리면 이 파일에서 프롬프트 두 개를 대조한다
                with open(self.server.prompt_log, "a", encoding="utf-8") as fh:
                    fh.write(
                        json.dumps(
                            {"digest": digest, "port": self.client_address[1], "prompt": prompt},
                            ensure_ascii=False,
                        )
                        + "\n"
                    )
            self._send(
                {
                    "id": "stub",
                    "object": "chat.completion",
                    "choices": [
                        {
                            "index": 0,
                            "message": {"role": "assistant", "content": f"스텁 답변 {digest}"},
                            "finish_reason": "stop",
                        }
                    ],
                }
            )
        else:
            self.send_response(404)
            self.end_headers()


# ── 환경 한 쪽 (DB + 볼트 + 설정) ───────────────────────────────────────────────────────


@dataclass
class Side:
    name: str  # old | new
    work: Path
    mode: str  # pg | surreal
    pg_container: str
    pg_port: int
    surreal_port: int
    engine_bin: Path
    engine_port: int
    base: Path = field(init=False)
    vault: Path = field(init=False)
    config: Path = field(init=False)
    pg_db: str = field(init=False)
    procs: list[subprocess.Popen] = field(default_factory=list)

    def __post_init__(self) -> None:
        self.base = (
            self.work / self.name
        )  # 이 쪽 전용 폴더 — 볼트·설정이 여기 안에 있어 한 접두만 치환하면 된다
        self.vault = self.base / "vault"
        self.config = self.base / "boring.json"
        self.pg_db = f"contrast_{self.mode}"

    @property
    def pg_dsn(self) -> str:
        return f"postgresql://boring:boring@127.0.0.1:{self.pg_port}/{self.pg_db}"

    @property
    def surreal_url(self) -> str:
        return f"http://127.0.0.1:{self.surreal_port}"

    def write_config(self, *, final: bool = True) -> None:
        """씨앗을 심는 동안(final=False)은 pg 설정 — 엔진이 Surreal 로 넘어가는 길(운영과 같다)은
        pg 로 sync 한 뒤 `vector-fill` 로 한 번 채우는 것이고, 빈 Surreal 에 바로 sync 하면 네임스페이스가 없다고 거절한다."""
        cfg = {
            "schema_version": 2,
            "note_lang": "auto",
            "llm": {
                "base_url": f"http://127.0.0.1:{LLM_PORT}/v1",
                "model": "stub-chat",
                "embed_model": "stub-embed",
                "embed_dim": EMBED_DIM,
                "bootstrap": "manual",
            },
            "repos": [],
            "code_index": {"sources": []},
        }
        if self.mode == "surreal" and final:
            cfg["vector"] = {
                "backend": "surreal",
                "surreal": {
                    "url": self.surreal_url,
                    "user": "root",
                    "password_env": "BORING_SURREAL_PASSWORD",
                },
            }
        self.config.write_text(json.dumps(cfg, ensure_ascii=False, indent=2), encoding="utf-8")

    def engine_env(self) -> dict[str, str]:
        env = os.environ.copy()
        for key in [k for k in env if k.startswith(("BORING_", "DOOR_", "DRUDGE_", "PG_"))]:
            del env[key]
        env.update(
            {
                "PG_DSN": self.pg_dsn,
                "BORING_VECTOR": "on",
                "BORING_HTTP_ADDR": f"127.0.0.1:{self.engine_port}",
                "BORING_VAULT_DIR": str(self.vault),
                "BORING_CONFIG": str(self.config),
                "BORING_LLM_BASE_URL": f"http://127.0.0.1:{LLM_PORT}/v1",
                "BORING_OWNER_TOKEN": OWNER_TOKEN,
                "BORING_SYNC_DISABLED": "1",
                "BORING_COMPACT_DISABLED": "1",
                "BORING_BRIEF_HOUR": "off",
                "BORING_SPLIT_SETTLE": "on",  # compose 가 새 엔진에 주는 값 — 문이 하던 카드 행 정산을 엔진이 맡는다 (옛 엔진은 모르는 변수)
                "BORING_SURREAL_PASSWORD": "root",
                "BORING_SURREAL_URL": self.surreal_url,
                "TZ": "Asia/Seoul",
            }
        )
        return env

    def reset_stores(self, pg_admin_ports: dict[str, int]) -> None:
        del pg_admin_ports
        for stmt in (
            f'drop database if exists "{self.pg_db}" with (force)',
            f'create database "{self.pg_db}"',
        ):
            run = subprocess.run(
                ["docker", "exec", self.pg_container, "psql", "-U", "boring", "-d", "postgres", "-c", stmt],
                capture_output=True,
                text=True,
            )
            if run.returncode != 0:
                fail(f"{self.pg_container}: {stmt}: {run.stderr.strip()}")
        if self.mode == "surreal":
            conn = http.client.HTTPConnection("127.0.0.1", self.surreal_port, timeout=30)
            import base64

            auth = base64.b64encode(b"root:root").decode()
            conn.request(
                "POST",
                "/sql",
                body="REMOVE NAMESPACE IF EXISTS boring;",
                headers={"accept": "application/json", "authorization": f"Basic {auth}"},
            )
            resp = conn.getresponse()
            data = resp.read()
            if resp.status != 200:
                fail(f"surreal {self.surreal_port} 비우기 실패: {resp.status} {data[:200]!r}")

    def seed_sync(self) -> str:
        run = subprocess.run(
            [str(self.engine_bin), "sync"],
            env=self.engine_env(),
            capture_output=True,
            text=True,
            timeout=900,
        )
        if run.returncode != 0:
            fail(f"{self.name} drudge sync 실패 (rc={run.returncode}): {run.stderr[-600:]}")
        return run.stdout.strip().splitlines()[0] if run.stdout.strip() else ""

    def add_split_variants(self) -> str:
        """엔진의 수집은 주제를 canon 으로 접어 써서 새로 sync 한 DB 에는 철자만 다른 주제 묶음이 없다
        (옛 행에만 남아 있다). split-subjects 의 묶음·합침을 재려면 옛 모양의 행이 있어야 해서, 양쪽에
        같은 두 행(`Door_Retire Plan`, `door retire plan`)을 직접 넣는다 — 이 하네스가 DB 에 쓰는 유일한 곳."""
        path = f"{self.vault}/wiki/wiki-99000002.md"
        rows = [
            ("Door_Retire Plan", "decided", "대조용 옛 철자 하나"),
            ("door retire plan", "next", "대조용 옛 철자 둘"),
            ("Contrast_Second Plan", "decided", "두 번째 묶음 하나"),
            ("contrast second plan", "next", "두 번째 묶음 둘"),
        ]
        values = ", ".join(
            f"('{s}', '{p}', '{v}', '{path}', timestamp with time zone '2026-12-02 00:00:00+00', 'decision', 'certain')"
            for s, p, v in rows
        )
        sql = f"insert into claim (subject, predicate, value, source_path, valid_from, kind, confidence) values {values}"
        run = subprocess.run(
            ["docker", "exec", self.pg_container, "psql", "-U", "boring", "-d", self.pg_db, "-c", sql],
            capture_output=True,
            text=True,
        )
        if run.returncode != 0:
            fail(f"{self.name} 철자 변이 행 넣기 실패: {run.stderr.strip()}")
        return run.stdout.strip()

    def vector_fill(self) -> str:
        """Surreal 길: pg 에 심은 씨앗(변이 행 포함)을 Surreal 로 한 번 채운다 — 운영의 전환 절차와 같다."""
        run = subprocess.run(
            [str(self.engine_bin), "vector-fill"],
            env=self.engine_env(),
            capture_output=True,
            text=True,
            timeout=1800,
        )
        if run.returncode != 0:
            fail(f"{self.name} vector-fill 실패 (rc={run.returncode}): {(run.stdout + run.stderr)[-600:]}")
        return " | ".join(line for line in run.stdout.strip().splitlines()[:3])

    def start_engine(self, logdir: Path) -> None:
        logfile = open(logdir / f"engine-{self.name}-{self.mode}.log", "w", encoding="utf-8")
        proc = subprocess.Popen(
            [str(self.engine_bin), "serve"],
            env=self.engine_env(),
            stdout=logfile,
            stderr=logfile,
            cwd=self.work,
        )
        self.procs.append(proc)
        wait_health(self.engine_port, proc)

    def stop(self) -> None:
        for proc in self.procs:
            if proc.poll() is None:
                proc.send_signal(signal.SIGTERM)
        for proc in self.procs:
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
        self.procs.clear()


def wait_health(port: int, proc: subprocess.Popen | None = None, timeout: float = 90.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc is not None and proc.poll() is not None:
            fail(f"포트 {port} 의 프로세스가 죽었다 (rc={proc.returncode})")
        try:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=3)
            conn.request("GET", "/health")
            resp = conn.getresponse()
            resp.read()
            if resp.status == 200:
                return
        except OSError:
            pass
        time.sleep(0.3)
    fail(f"포트 {port} 가 {timeout:.0f}초 안에 안 떴다")


# ── 시료 볼트 ───────────────────────────────────────────────────────────────────────────


def build_seed_vault(dst: Path, vault_src: Path | None, notes: int) -> dict[str, int]:
    """data/eval/fixtures + 저장소의 합성 시료 + 실제 볼트에서 결정적으로 고른 노트(읽기만)."""
    if dst.exists():
        shutil.rmtree(dst)
    wiki = dst / "wiki"
    wiki.mkdir(parents=True)
    counts = {"fixtures": 0, "synthetic": 0, "sampled": 0}
    for src in sorted((ROOT / "data" / "eval" / "fixtures").glob("*.md")):
        shutil.copy2(src, wiki / src.name)
        counts["fixtures"] += 1
    for src in sorted(SEED_DIR.glob("*.md")):
        shutil.copy2(src, wiki / src.name)
        counts["synthetic"] += 1
    sample_dir = vault_src / "wiki" if vault_src is not None else None
    if sample_dir is not None and sample_dir.is_dir() and notes > 0:
        names = sorted(p for p in os.listdir(sample_dir) if re.fullmatch(r"wiki-\d+\.md", p))
        stride = max(1, len(names) // (notes * 3))  # 후보를 넉넉히 훑고 조건 맞는 것만 받는다
        for name in names[::stride]:
            if counts["sampled"] >= notes:
                break
            path = sample_dir / name
            if path.stat().st_size > 24_000:
                continue
            with open(path, "rb") as fh:
                head = fh.read(4096)
            if b"\nclaims:" not in head:
                continue
            shutil.copy2(path, wiki / name)
            counts["sampled"] += 1
    return counts


def copy_vault(seed: Path, dst: Path) -> None:
    if dst.parent.exists():
        shutil.rmtree(dst.parent)
    dst.parent.mkdir(parents=True)
    shutil.copytree(seed, dst, copy_function=shutil.copy2)


# ── 요청 · 응답 ─────────────────────────────────────────────────────────────────────────


@dataclass
class Req:
    route: str  # "GET /health" — 44 개 키
    label: str
    method: str
    path: str
    body: object | None = None  # dict → JSON, bytes → 그대로, None → 본문 없음
    headers: dict[str, str] = field(default_factory=dict)
    read_cap: int | None = None  # 스트림 응답은 앞 N 바이트만 읽는다


@dataclass
class Answer:
    status: int
    content_type: str | None
    search_header: str | None
    other_headers: list[str]
    body: bytes


def send(port: int, req: Req) -> Answer:
    # 부하가 큰 맥에서 Surreal 쪽 sync·reread 가 60초를 넘겼다 (CANNOT 2건) — 넉넉히 둔다
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=300)
    headers = dict(req.headers)
    data: bytes | None
    if req.body is None:
        data = None
    elif isinstance(req.body, bytes):
        data = req.body
    else:
        data = json.dumps(req.body, ensure_ascii=False).encode("utf-8")
        headers.setdefault("content-type", "application/json")
    try:
        conn.request(req.method, req.path, body=data, headers=headers)
        resp = conn.getresponse()
        if req.read_cap is not None:
            conn.sock.settimeout(3)
            try:
                body = resp.read(req.read_cap)
            except OSError:
                body = b""
        else:
            body = resp.read()
    except OSError as exc:
        return Answer(0, None, None, [], f"<연결 실패 {exc}>".encode())
    finally:
        conn.close()
    names = sorted(h.lower() for h, _ in resp.getheaders())
    return Answer(
        resp.status,
        resp.getheader("content-type"),
        resp.getheader("x-boring-search"),
        [
            n
            for n in names
            if n not in ("content-type", "x-boring-search", "date", "server", "content-length")
        ],
        body,
    )


def normalize(value: object, roots: list[str]) -> object:
    if isinstance(value, dict):
        out = {}
        for key, item in value.items():
            if key in NORMALIZED_KEYS and item is not None:
                USED_NORMALIZATIONS[key] = USED_NORMALIZATIONS.get(key, 0) + 1
                out[key] = f"<{key}>"
            elif key in UNORDERED_LIST_KEYS and isinstance(item, list):
                USED_NORMALIZATIONS[f"{key}(정렬)"] = USED_NORMALIZATIONS.get(f"{key}(정렬)", 0) + 1
                out[key] = sorted(normalize(item, roots), key=str)
            else:
                out[key] = normalize(item, roots)
        return out
    if isinstance(value, list):
        return [normalize(item, roots) for item in value]
    if isinstance(value, str):
        text = value
        if text[:1] in (
            "{",
            "[",
        ):  # MCP 도구 답은 JSON 을 글로 싣는다 — 안쪽도 같은 규칙으로, 글자 순서는 그대로 보존
            try:
                inner = json.loads(text)
            except ValueError:
                inner = None
            if isinstance(inner, (dict, list)):
                compact = (",", ":")
                normalized = json.dumps(normalize(inner, roots), ensure_ascii=False, separators=compact)
                if normalized == json.dumps(inner, ensure_ascii=False, separators=compact):
                    return text  # 바꿀 게 없었으면 원문 그대로 — 공백·키 순서까지 비교된다
                return normalized
        for root in roots:
            if root in text:
                USED_NORMALIZATIONS["<볼트 경로>"] = USED_NORMALIZATIONS.get("<볼트 경로>", 0) + 1
                text = text.replace(root, "<VAULT>")
        return text
    return value


def decode(answer: Answer, roots: list[str]) -> tuple[object, str]:
    text = answer.body.decode("utf-8", errors="replace")
    ctype = answer.content_type or ""
    if ctype.startswith("application/json"):
        try:
            return normalize(json.loads(text), roots), "json"
        except ValueError:
            pass
    for root in roots:
        text = text.replace(root, "<VAULT>")
    return text, "text"


def first_difference(old: object, new: object, path: str = "$") -> str:
    if type(old) is not type(new):
        return f"{path}: 형 {type(old).__name__} != {type(new).__name__} ({_short(old)} / {_short(new)})"
    if isinstance(old, dict):
        for key in sorted(set(old) | set(new)):
            if key not in old:
                return f"{path}.{key}: 새쪽에만 있음 = {_short(new[key])}"
            if key not in new:
                return f"{path}.{key}: 옛쪽에만 있음 = {_short(old[key])}"
            if old[key] != new[key]:
                return first_difference(old[key], new[key], f"{path}.{key}")
        if list(old) != list(new):
            return f"{path}: 키 순서가 다름 {list(old)[:6]} / {list(new)[:6]}"
        return f"{path}: 같음?"
    if isinstance(old, list):
        if len(old) != len(new):
            return f"{path}: 길이 {len(old)} != {len(new)}"
        for i, (a, b) in enumerate(zip(old, new, strict=True)):
            if a != b:
                return first_difference(a, b, f"{path}[{i}]")
        return f"{path}: 같음?"
    if isinstance(old, str) and isinstance(new, str) and (len(old) > 140 or len(new) > 140):
        at = next(
            (i for i, (a, b) in enumerate(zip(old, new, strict=False)) if a != b), min(len(old), len(new))
        )
        return f"{path}: 길이 {len(old)}/{len(new)}, {at}번째 글자부터 다름 {old[max(0, at - 30) : at + 60]!r} != {new[max(0, at - 30) : at + 60]!r}"
    return f"{path}: {_short(old)} != {_short(new)}"


def _short(value: object, limit: int = 140) -> str:
    text = json.dumps(value, ensure_ascii=False) if not isinstance(value, str) else repr(value)
    return text if len(text) <= limit else text[: limit - 1] + "…"


@dataclass
class Verdict:
    route: str
    label: str
    kind: str  # PASS | DIFF | CANNOT
    detail: str = ""


def compare(req: Req, old: Answer, new: Answer, roots: list[str]) -> Verdict:
    if old.status == 0 or new.status == 0:
        who = "옛 문" if old.status == 0 else "새 엔진"
        return Verdict(
            req.route,
            req.label,
            "CANNOT",
            f"{who} 이 답하지 않음: {(old if old.status == 0 else new).body[:120]!r}",
        )
    problems = []
    if old.status != new.status:
        problems.append(f"상태 {old.status} != {new.status}")
    if old.content_type != new.content_type:
        problems.append(f"content-type {old.content_type!r} != {new.content_type!r}")
    if old.search_header != new.search_header:
        problems.append(f"x-boring-search {old.search_header!r} != {new.search_header!r}")
    old_body, old_kind = decode(old, roots)
    new_body, new_kind = decode(new, roots)
    if old_body != new_body or old_kind != new_kind:
        if old_kind == new_kind == "json":
            problems.append("본문 " + first_difference(old_body, new_body))
        else:
            problems.append(f"본문 {_short(old_body)} != {_short(new_body)}")
    if problems:
        return Verdict(req.route, req.label, "DIFF", "; ".join(problems))
    return Verdict(req.route, req.label, "PASS", f"{new.status} {len(new.body)}B")


# ── 바이너리 · 문 프로세스 ──────────────────────────────────────────────────────────────


def sh(cmd: list[str], **kw) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def ensure_old_source(work: Path, ref: str) -> Path:
    """옛쪽 소스(트렁크) — git worktree 로 work 안에 둔다. 있으면 그대로 쓴다."""
    src = work / "old-src"
    if (src / ".git").exists():
        head = sh(["git", "-C", str(src), "rev-parse", "HEAD"]).stdout.strip()
        want = sh(["git", "-C", str(ROOT), "rev-parse", f"{ref}^{{commit}}"]).stdout.strip()
        if head == want:
            return src
        sh(["git", "-C", str(ROOT), "worktree", "remove", "--force", str(src)])
    run = sh(["git", "-C", str(ROOT), "worktree", "add", "--detach", str(src), ref])
    if run.returncode != 0:
        fail(f"옛 소스 worktree 실패({ref}): {run.stderr.strip()}")
    return src


def cargo_build(drudge_dir: Path, target_dir: Path) -> Path:
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(target_dir)
    log(f"cargo build — {drudge_dir} (target {target_dir})")
    run = subprocess.run(["cargo", "build", "--quiet"], cwd=drudge_dir, env=env)
    if run.returncode != 0:
        fail(f"cargo build 실패: {drudge_dir}")
    return target_dir / "debug" / "drudge"


def start_old_door(old_src: Path, old: Side, logdir: Path) -> subprocess.Popen:
    env = os.environ.copy()
    for key in [k for k in env if k.startswith(("BORING_", "DOOR_", "DRUDGE_", "PG_"))]:
        del env[key]
    env.update(DOOR_SWITCHES)
    env.update(
        {
            "PYTHONPATH": f"{old_src / 'src'}:{old_src}",
            "DOOR_UPSTREAM": f"http://127.0.0.1:{OLD_ENGINE_PORT}",
            # compose 가 문에 늘 주는 DB 접속 — 문이 직접 읽는 slice_history 등이 쓴다
            "DOOR_PG_DSN": old.pg_dsn,
            "BORING_SURREAL_URL": old.surreal_url,
            "BORING_SURREAL_PASSWORD": "root",
            "BORING_URL": f"http://127.0.0.1:{OLD_ENGINE_PORT}",
            "BORING_DOOR_URL": f"http://127.0.0.1:{OLD_DOOR_PORT}",
            "BORING_VAULT_DIR": str(old.vault),
            "BORING_CONFIG": str(old.config),
            "BORING_OWNER_TOKEN": OWNER_TOKEN,
            "BORING_EVENT_SINK": "spool",
            "BORING_EVENT_LOG": str(logdir / "door-events.ndjson"),
            "BORING_LLM_BASE_URL": f"http://127.0.0.1:{LLM_PORT}/v1",
            "TZ": "Asia/Seoul",
        }
    )
    logfile = open(logdir / f"door-old-{old.mode}.log", "w", encoding="utf-8")
    proc = subprocess.Popen(
        [
            sys.executable,
            "-m",
            "uvicorn",
            "agents.door.door:app",
            "--host",
            "127.0.0.1",
            "--port",
            str(OLD_DOOR_PORT),
        ],
        env=env,
        cwd=old_src,
        stdout=logfile,
        stderr=logfile,
    )
    wait_health(OLD_DOOR_PORT, proc)
    return proc


@dataclass
class Ctx:
    mode: str


def substitute(req: Req, base: str) -> Req:
    """`{VAULT}` 을 이 쪽 볼트 경로로 — 시료 노트의 절대 경로를 요청에 써야 하는 몇 줄을 위해."""
    vault = f"{base}/vault"
    body = req.body
    if isinstance(body, dict):
        body = json.loads(json.dumps(body, ensure_ascii=False).replace("{VAULT}", vault))
    elif isinstance(body, bytes):
        body = body.replace(b"{VAULT}", vault.encode())
    return Req(
        req.route, req.label, req.method, req.path.replace("{VAULT}", vault), body, req.headers, req.read_cap
    )


OWNER = {"x-boring-owner-token": OWNER_TOKEN}
P1 = "{VAULT}/wiki/wiki-99000001.md"
P2 = "{VAULT}/wiki/wiki-99000002.md"
SESSION = "slack:1765000000.000100"
OBSERVED = "2026-12-09T03:00:00Z"
Q = "문 퇴역 계획"


def qs(**params: object) -> str:
    return urllib.parse.urlencode(params, safe="{}/", quote_via=urllib.parse.quote)


def mcp_call(tool: str, arguments: dict | None, label: str = "기본", *, headers: dict | None = None) -> Req:
    params: dict = {"name": tool}
    if arguments is not None:
        params["arguments"] = arguments
    body = {"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": params}
    return Req("POST /mcp", f"tools/call {tool} · {label}", "POST", "/mcp", body, headers or {})


def mcp_raw(method: str, label: str, **extra: object) -> Req:
    body = {"jsonrpc": "2.0", "id": 3, "method": method, **extra}
    return Req("POST /mcp", label, "POST", "/mcp", body)


def build_requests(ctx: Ctx) -> list[Req]:
    """44 방법+경로 전부, 가지가 있는 경로는 여러 줄. 읽기 → 쓰기 → 쓴 뒤 읽기 순서(양쪽 같은 순서)."""
    del ctx
    r: list[Req] = []

    def add(
        route: str,
        label: str,
        method: str,
        path: str,
        body: object | None = None,
        headers: dict | None = None,
        **kw,
    ):
        r.append(Req(route, label, method, path, body, headers or {}, kw.get("read_cap")))

    # ── 읽기 (GET) ──
    add("GET /health", "기본", "GET", "/health")
    add("GET /audit", "기본", "GET", "/audit")
    add("GET /projects", "기본", "GET", "/projects")
    add("GET /rules", "기본", "GET", "/rules")
    add("GET /claim-source", "있는 주제", "GET", "/claim-source?" + qs(subject="door-retire-plan"))
    add("GET /claim-source", "없는 주제 404", "GET", "/claim-source?" + qs(subject="no-such-subject"))
    add("GET /claim-source", "subject 없음 400", "GET", "/claim-source")
    add("GET /claim-sources", "있는 술어", "GET", "/claim-sources?" + qs(predicate="decided"))
    add("GET /claim-sources", "predicate 없음 400", "GET", "/claim-sources")
    add("GET /claim-priors", "있는 노트", "GET", "/claim-priors?" + qs(source=P1))
    add("GET /claim-priors", "source 없음 400", "GET", "/claim-priors")
    add("GET /approved", "기본", "GET", "/approved")
    add("GET /approved", "since_hours=24", "GET", "/approved?since_hours=24")
    add("GET /approved", "since_hours 틀림 400", "GET", "/approved?since_hours=0")
    add("GET /repairs/split-subjects", "기본", "GET", "/repairs/split-subjects")
    add("GET /repairs/split-subjects", "limit=1", "GET", "/repairs/split-subjects?limit=1")
    add("GET /repairs/split-subjects", "limit 틀림 400", "GET", "/repairs/split-subjects?limit=0")
    add(
        "GET /repairs/split-subjects/samples",
        "변이 둘",
        "GET",
        "/repairs/split-subjects/samples?" + "variant=door-retire-plan&variant=doorretireplan",
    )
    add("GET /repairs/split-subjects/samples", "variant 없음 400", "GET", "/repairs/split-subjects/samples")
    add("GET /repairs/concept-variants", "기본", "GET", "/repairs/concept-variants")
    add("GET /repairs/concept-variants", "limit=1", "GET", "/repairs/concept-variants?limit=1")
    add("GET /repairs/concept-variants", "limit 틀림 400", "GET", "/repairs/concept-variants?limit=99")
    add("GET /query-log", "기본(빈 로그)", "GET", "/query-log?limit=5")
    add("GET /recall-labels", "기본(빈 표)", "GET", "/recall-labels")
    add("GET /recall-label-stats", "기본", "GET", "/recall-label-stats")
    add("GET /events", "기본", "GET", "/events?limit=5")
    add("GET /events", "필터", "GET", "/events?component=contrast&since_hours=24")
    add("GET /events", "since_hours 틀림", "GET", "/events?since_hours=0")
    add("GET /otel-events", "기본", "GET", "/otel-events?limit=5")
    add("GET /mcp", "SSE 열기", "GET", "/mcp", None, {"accept": "text/event-stream"}, read_cap=64)

    # ── 읽기 (POST) ──
    add(
        "POST /ask",
        "프로젝트 한정",
        "POST",
        "/ask",
        {"question": f"{Q} 은 무엇인가", "project": "contrast-door"},
    )
    add("POST /ask", "since_hours", "POST", "/ask", {"question": "핸드오프 정리", "since_hours": 100000})
    add("POST /ask", "question 없음 422", "POST", "/ask", {})
    add("POST /ask", "본문이 JSON 아님", "POST", "/ask", b"not json", {"content-type": "application/json"})
    add("POST /brief", "기본", "POST", "/brief", {})
    add("POST /weekly", "기본", "POST", "/weekly", {})
    add("POST /status", "있는 프로젝트", "POST", "/status", {"project": "contrast-door"})
    add("POST /status", "없는 프로젝트", "POST", "/status", {"project": "no-such-project"})
    add("POST /status", "project 없음 422", "POST", "/status", {})
    for route, extra in (("/decisions", {}), ("/risks", {}), ("/next_actions", {})):
        add(f"POST {route}", "전체", "POST", route, extra)
        add(f"POST {route}", "프로젝트+limit", "POST", route, {"project": "contrast-door", "limit": 1})
        add(f"POST {route}", "limit 틀림", "POST", route, {"limit": "x"})
    add("POST /stalled", "기본", "POST", "/stalled", {})
    add(
        "POST /stalled",
        "older_than_days=1",
        "POST",
        "/stalled",
        {"project": "contrast-stale", "older_than_days": 1},
    )
    add("POST /recurrences", "기본", "POST", "/recurrences", {})
    add(
        "POST /recurrences",
        "days+project",
        "POST",
        "/recurrences",
        {"days": 3650, "project": "contrast-door", "limit": 5},
    )
    add("POST /context", "프로젝트", "POST", "/context", {"project": "contrast-door"})
    add("POST /context", "origin 거름", "POST", "/context", {"exclude_origins": ["company"], "max_items": 2})
    add("POST /search", "기본", "POST", "/search", {"query": Q, "max_results": 3})
    add(
        "POST /search",
        "related+프로젝트",
        "POST",
        "/search",
        {"query": Q, "related": 2, "project": "contrast-door", "max_results": 3},
    )
    add(
        "POST /search",
        "since_hours",
        "POST",
        "/search",
        {"query": "dns ttl", "since_hours": 100000, "max_results": 2},
    )
    add("POST /search", "query 없음", "POST", "/search", {})
    add("POST /graph", "기본", "POST", "/graph", {"query": Q})
    add("POST /rules/match", "발동", "POST", "/rules/match", {"prompt": "이번엔 contrast-quote 로 해줘"})
    add("POST /rules/match", "미발동", "POST", "/rules/match", {"prompt": "상관없는 말"})
    add("POST /rules/match", "prompt 없음 400", "POST", "/rules/match", {})

    # ── 쓰기 ──
    add(
        "POST /handover",
        "세션에 노트 넘김",
        "POST",
        "/handover",
        {"session_id": SESSION, "observed_at": OBSERVED, "paths": [P1, P2, "{VAULT}/wiki/none.md"]},
    )
    add(
        "POST /consumption",
        "used·contested",
        "POST",
        "/consumption",
        {"session_id": SESSION, "observed_at": OBSERVED, "used": [P1], "contested": [P2]},
    )
    add(
        "POST /consumption",
        "verdict 만",
        "POST",
        "/consumption",
        {"session_id": SESSION, "observed_at": OBSERVED, "verdict": "used"},
    )
    add("POST /consumption", "본문 틀림", "POST", "/consumption", {"session_id": SESSION})
    add("GET /approved", "카드 세션 뒤", "GET", "/approved?since_hours=24")
    add(
        "POST /gap", "missing", "POST", "/gap", {"session_id": SESSION, "query": "없는 것", "kind": "missing"}
    )
    add(
        "POST /gap",
        "stale",
        "POST",
        "/gap",
        {"session_id": SESSION, "query": "낡은 것", "kind": "stale", "handed": [P1]},
    )
    add("POST /gap", "kind 틀림 400", "POST", "/gap", {"session_id": SESSION, "query": "x", "kind": "nope"})
    add(
        "POST /remember",
        "새 노트",
        "POST",
        "/remember",
        {
            "title": "대조 기억 하나",
            "body": "문 퇴역 대조가 쓴 노트. 본문은 짧다.",
            "concepts": ["contrast"],
            "tags": ["contrast"],
            "origin": "personal",
        },
    )
    add("POST /remember", "본문 없음 오류", "POST", "/remember", {"title": "빈 것"})
    add(
        "POST /events",
        "한 건",
        "POST",
        "/events",
        {
            "event": "contrast.probe",
            "component": "contrast",
            "status": "ok",
            "run_id": "contrast-run-1",
            "workflow": "contrast",
        },
    )
    add(
        "POST /events",
        "배치",
        "POST",
        "/events",
        {
            "events": [
                {"event": "contrast.a", "component": "contrast"},
                {"event": "contrast.b", "component": "contrast"},
            ]
        },
    )
    add(
        "POST /otel-events",
        "한 건",
        "POST",
        "/otel-events",
        {"event": "contrast.otel", "component": "contrast", "status": "ok"},
    )
    add(
        "POST /recall-labels",
        "라벨 한 줄",
        "POST",
        "/recall-labels",
        {"query_log_id": 1, "hit_index": 0, "judge": "human", "verdict": "relevant", "note": "대조"},
    )
    add(
        "POST /recall-labels",
        "judge 틀림 400",
        "POST",
        "/recall-labels",
        {"query_log_id": 1, "hit_index": 0, "judge": "x", "verdict": "relevant"},
    )
    add(
        "POST /repairs/concept-variants",
        "owner 토큰 없이 404",
        "POST",
        "/repairs/concept-variants",
        {"canonical": "no-such"},
    )
    add("POST /repairs/concept-variants", "canonical 없음 400", "POST", "/repairs/concept-variants", {})
    add(
        "POST /repairs/concept-variants",
        "합침",
        "POST",
        "/repairs/concept-variants",
        {"canonical": "deploy"},
        OWNER,
    )
    add("GET /repairs/concept-variants", "합친 뒤", "GET", "/repairs/concept-variants?limit=5")
    add(
        "POST /repairs/concept-variants/revert",
        "되돌림",
        "POST",
        "/repairs/concept-variants/revert",
        {"canonical": "deploy"},
        OWNER,
    )
    add(
        "POST /repairs/concept-variants/revert",
        "canonical 없음 400",
        "POST",
        "/repairs/concept-variants/revert",
        {},
    )
    add("POST /repairs/split-subjects", "subject 없음 400", "POST", "/repairs/split-subjects", {})
    add(
        "POST /repairs/split-subjects",
        "본문이 JSON 아님 400",
        "POST",
        "/repairs/split-subjects",
        b"nope",
        {"content-type": "application/json"},
    )
    add(
        "POST /repairs/split-subjects",
        "없는 묶음 404",
        "POST",
        "/repairs/split-subjects",
        {"subject": "no-such-subject"},
    )
    add(
        "POST /repairs/split-subjects",
        "row 모양 틀림 400",
        "POST",
        "/repairs/split-subjects",
        {"subject": "door-retire-plan", "row": {"channel": 1}},
    )
    add(
        "POST /repairs/split-subjects",
        "합침 202",
        "POST",
        "/repairs/split-subjects",
        {"subject": "door-retire-plan"},
        OWNER,
    )
    add(
        "POST /repairs/split-subjects",
        "row 달린 합침 202 (정산)",
        "POST",
        "/repairs/split-subjects",
        {
            "subject": "contrast-second-plan",
            "row": {"channel": "C0CONTRAST", "card_ts": "1765000000.000100", "idx": 0},
        },
        OWNER,
    )
    add(
        "POST /repairs/split-subjects/reread",
        "다시 읽기",
        "POST",
        "/repairs/split-subjects/reread",
        {"subject": "door-retire-plan", "deleted_rows": 1, "reread_notes": 1, "owner_held": []},
    )
    add("POST /repairs/split-subjects/reread", "본문 틀림 400", "POST", "/repairs/split-subjects/reread", {})
    add("GET /repairs/split-subjects", "합친 뒤", "GET", "/repairs/split-subjects")
    add("POST /sync", "볼트 다시 읽기", "POST", "/sync", {})
    add("POST /compact", "정비", "POST", "/compact", {})
    add("GET /query-log", "쓴 뒤", "GET", "/query-log?limit=50")
    add("GET /recall-labels", "쓴 뒤", "GET", "/recall-labels")
    add("GET /recall-label-stats", "쓴 뒤", "GET", "/recall-label-stats")
    add("GET /events", "쓴 뒤", "GET", "/events?limit=50")
    add("GET /otel-events", "쓴 뒤", "GET", "/otel-events?limit=50")
    add("GET /audit", "쓴 뒤", "GET", "/audit")

    # ── MCP (POST /mcp) ──
    r.append(
        mcp_raw(
            "initialize",
            "initialize",
            params={
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "contrast", "version": "0"},
            },
        )
    )
    r.append(mcp_raw("tools/list", "tools/list"))
    r.append(mcp_raw("ping", "ping"))
    r.append(mcp_raw("no/such", "모르는 메서드"))
    r.append(
        Req(
            "POST /mcp",
            "notification",
            "POST",
            "/mcp",
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
        )
    )
    r.append(Req("POST /mcp", "jsonrpc 아님", "POST", "/mcp", {"id": 1, "method": "tools/list"}))
    r.append(mcp_call("recall", {"query": Q, "max_results": 3}, "번호 없음"))
    r.append(
        mcp_call("recall", {"query": "wiki-99000001 에 적은 것을 다시 보자", "max_results": 3}, "있는 번호")
    )
    r.append(mcp_call("recall", {"query": "wiki-99999999 는 어디 있나", "max_results": 3}, "없는 번호"))
    r.append(
        mcp_call(
            "recall",
            {"query": "wiki-99000001 와 wiki-99000002", "max_results": 2, "session_id": SESSION},
            "번호 둘·세션",
        )
    )
    r.append(mcp_call("recall", {}, "query 없음"))
    r.append(mcp_call("ask", {"question": f"{Q} 은 무엇인가", "project": "contrast-door"}))
    r.append(mcp_call("brief", {}))
    r.append(mcp_call("weekly_brief", {}))
    r.append(mcp_call("claims", {"query": Q}))
    r.append(mcp_call("context", {"project": "contrast-door"}))
    r.append(mcp_call("corpus_status", {}))
    r.append(mcp_call("config_get", {}))
    r.append(mcp_call("decisions", {"project": "contrast-door"}))
    r.append(mcp_call("risks", {"project": "contrast-door"}))
    r.append(mcp_call("next_actions", {"project": "contrast-door"}))
    r.append(mcp_call("stalled", {"older_than_days": 1}))
    r.append(mcp_call("recurrences", {"days": 3650}))
    r.append(mcp_call("project_status", {"project": "contrast-door"}))
    r.append(mcp_call("neighbors", {"query": Q}))
    r.append(mcp_call("entity", {"name": "handoff"}))
    r.append(mcp_call("entity", {"limit": 3}, "이름 없이"))
    r.append(mcp_call("code_index_status", {}))
    r.append(mcp_call("code_search", {"query": "serve"}))
    r.append(mcp_call("code_symbol", {"id": "nope"}))
    r.append(mcp_call("events", {"limit": 3}))
    r.append(mcp_call("slice_history", {"key": "contrast-door"}))
    r.append(mcp_call("slice_history", {}, "key 없음"))
    r.append(mcp_call("verdict", {"session_id": SESSION, "verdict": "used"}))
    r.append(mcp_call("gap", {"session_id": SESSION, "query": "MCP 로 보고한 구멍", "kind": "missing"}))
    r.append(
        mcp_call(
            "remember",
            {
                "title": "대조 기억 둘",
                "body": "MCP 로 쓴 대조 노트.",
                "concepts": ["contrast"],
                "origin": "personal",
            },
        )
    )
    r.append(mcp_call("classify_repo", {"match": "contrast-co", "origin": "company", "name": "contrast"}))
    r.append(mcp_call("forget", {"title": "대조 기억 둘"}))
    r.append(mcp_call("sync", {}))
    r.append(mcp_call("no_such_tool", {}, "모르는 도구"))
    return r


# ── 한 길(pg | surreal) 돌리기 ──────────────────────────────────────────────────────────


def run_mode(
    args: argparse.Namespace, mode: str, old_bin: Path, new_bin: Path, old_src: Path, seed: Path
) -> list[Verdict]:
    work = args.work
    logdir = work / "logs"
    logdir.mkdir(parents=True, exist_ok=True)
    old = Side(
        "old",
        work,
        mode,
        args.old_pg_container,
        args.old_pg_port,
        args.old_surreal_port,
        old_bin,
        OLD_ENGINE_PORT,
    )
    new = Side(
        "new",
        work,
        mode,
        args.new_pg_container,
        args.new_pg_port,
        args.new_surreal_port,
        new_bin,
        NEW_ENGINE_PORT,
    )
    door: subprocess.Popen | None = None
    verdicts: list[Verdict] = []
    try:
        for side in (old, new):
            log(f"[{mode}] {side.name}: DB 비우기 · 볼트 복사 · 설정")
            copy_vault(seed, side.vault)
            side.write_config(final=False)
            side.reset_stores({})

        def seed(side: Side) -> list[str]:
            lines = [f"[{mode}] {side.name}: 씨앗 sync → {side.seed_sync()}"]
            lines.append(f"[{mode}] {side.name}: 철자 변이 행 → {side.add_split_variants()}")
            if mode == "surreal":
                lines.append(f"[{mode}] {side.name}: vector-fill → {side.vector_fill()}")
            return lines

        with ThreadPoolExecutor(max_workers=2) as pool:  # 두 쪽 씨앗은 서로 무관해서 같이 심는다
            for lines in pool.map(seed, (old, new)):
                for line in lines:
                    log(line)
        for side in (old, new):
            side.write_config(final=True)
        old.start_engine(logdir)
        new.start_engine(logdir)
        door = start_old_door(old_src, old, logdir)
        log(f"[{mode}] 옛 문 :{OLD_DOOR_PORT} → 옛 엔진 :{OLD_ENGINE_PORT} · 새 엔진 직결 :{NEW_ENGINE_PORT}")
        if args.up_only:
            log("--up-only: 서버를 둔 채 Ctrl-C 를 기다린다")
            signal.pause()
        # 쪽마다 다를 수밖에 없는 접두 — 작업 폴더(볼트·설정 경로)와 쪽별 Surreal 주소(config_get 이 돌려준다)
        roots = [str(old.base), str(new.base)]
        if mode == "surreal":
            roots += [old.surreal_url, new.surreal_url]
        for req in build_requests(Ctx(mode)):
            if args.only and args.only not in f"{req.method} {req.path}":
                continue
            old_answer = send(OLD_DOOR_PORT, substitute(req, str(old.base)))
            new_answer = send(NEW_ENGINE_PORT, substitute(req, str(new.base)))
            verdict = compare(req, old_answer, new_answer, roots)
            verdicts.append(verdict)
            if args.show:
                print(
                    f"   old {old_answer.status} {old_answer.body[:300]!r}\n   new {new_answer.status} {new_answer.body[:300]!r}"
                )
        parity = subprocess.run(
            [sys.executable, str(ROOT / "scripts" / "contract-parity.py"), "--check"],
            env={**os.environ, "DRUDGE_URL": f"http://127.0.0.1:{NEW_ENGINE_PORT}"},
            capture_output=True,
            text=True,
        )
        print(
            f"\n[{mode}] contract-parity --check (새 엔진 직결 :{NEW_ENGINE_PORT}) rc={parity.returncode}",
            flush=True,
        )
        print((parity.stdout + parity.stderr).strip(), flush=True)
        if parity.returncode != 0:
            verdicts.append(Verdict("contract-parity", "--check", "DIFF", f"rc={parity.returncode}"))
    finally:
        if door is not None and door.poll() is None:
            door.send_signal(signal.SIGTERM)
            try:
                door.wait(timeout=10)
            except subprocess.TimeoutExpired:
                door.kill()
        old.stop()
        new.stop()
    return verdicts


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--mode", choices=["pg", "surreal", "both"], default="both")
    parser.add_argument("--work", type=Path, default=Path("/private/tmp/omb-door-contrast"))
    parser.add_argument("--old-ref", default=OLD_REF_DEFAULT, help="옛쪽(문 + 엔진)을 빌드할 git ref")
    parser.add_argument("--vault-src", type=Path, default=Path.home() / "Development/mine/oh-my-boring/vault")
    parser.add_argument("--notes", type=int, default=300, help="실제 볼트에서 읽어 올 노트 수")
    parser.add_argument("--old-pg-container", default="scratch-port4-pg")
    parser.add_argument("--new-pg-container", default="scratch-port4b-pg")
    parser.add_argument("--old-pg-port", type=int, default=55541)
    parser.add_argument("--new-pg-port", type=int, default=55543)
    parser.add_argument("--old-surreal-port", type=int, default=55542)
    parser.add_argument("--new-surreal-port", type=int, default=55544)
    parser.add_argument("--new-bin", type=Path, help="새 엔진 바이너리 (기본: 이 체크아웃을 cargo build)")
    parser.add_argument("--only", help="이 글자가 들어간 `METHOD /path` 만")
    parser.add_argument("--up-only", action="store_true", help="서버만 세우고 기다린다 (손 조사용)")
    parser.add_argument("--no-build", action="store_true")
    parser.add_argument("--show", action="store_true", help="요청마다 옛·새 답의 앞부분도 찍는다 (조사용)")
    args = parser.parse_args()
    args.work.mkdir(parents=True, exist_ok=True)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))  # finally 가 서버를 치우게

    old_src = ensure_old_source(args.work, args.old_ref)
    if args.no_build and args.new_bin:
        new_bin = args.new_bin
    else:
        new_bin = args.new_bin or cargo_build(
            ROOT / "drudge", Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "drudge" / "target")
        )
    old_bin = (
        cargo_build(old_src / "drudge", args.work / "old-target")
        if not args.no_build
        else args.work / "old-target/debug/drudge"
    )

    seed = args.work / "vault-seed"
    counts = build_seed_vault(seed, args.vault_src if args.vault_src.is_dir() else None, args.notes)
    log(f"시료 볼트: {counts}")

    llm = FakeLlm([str(args.work / "old"), str(args.work / "new")])
    (args.work / "logs").mkdir(exist_ok=True)
    llm.prompt_log = args.work / "logs" / "llm-prompts.jsonl"
    llm.prompt_log.write_text("", encoding="utf-8")
    threading.Thread(target=llm.serve_forever, daemon=True).start()
    modes = ["pg", "surreal"] if args.mode == "both" else [args.mode]
    results: dict[str, list[Verdict]] = {}
    try:
        for mode in modes:
            verdicts = run_mode(args, mode, old_bin, new_bin, old_src, seed)
            results[mode] = verdicts
            print(f"\n== {mode} 길 ==")  # 길 하나가 끝나는 대로 찍는다 — 다음 길이 실패해도 이 줄은 남는다
            for v in verdicts:
                print(f"{v.kind:6} {v.route:38} [{v.label}] {v.detail}", flush=True)
            tally = {k: sum(1 for v in verdicts if v.kind == k) for k in ("PASS", "DIFF", "CANNOT")}
            print(
                f"-- {mode}: PASS {tally['PASS']} · DIFF {tally['DIFF']} · CANNOT {tally['CANNOT']} (요청 {len(verdicts)})",
                flush=True,
            )
    finally:
        llm.shutdown()
    print("\n== 정규화 (이 목록 밖의 값은 하나도 건드리지 않았다) ==")
    print(
        "  fake LLM 프롬프트 해시: 볼트 경로 접두 → <VAULT>, 호출마다 뽑는 UNTRUSTED-DATA nonce(16진 16자) → <NONCE>"
    )
    print(
        "  경로 접두: 쪽별 작업 폴더(볼트·설정 경로)와 Surreal 주소 → <VAULT> (응답 본문·MCP 안의 JSON 글 모두)"
    )
    print("  정렬: graph_neighbors·semantic_neighbors 의 문자열 목록 (SQL 에 ORDER BY 가 없다)")
    for key, count in sorted(USED_NORMALIZATIONS.items()):
        print(f"  {key}: {count}곳" + (f" — {NORMALIZED_KEYS[key]}" if key in NORMALIZED_KEYS else ""))
    return 1 if any(v.kind != "PASS" for vs in results.values() for v in vs) else 0


if __name__ == "__main__":
    sys.exit(main())
