# ohmyboring

[English](README.md) · **한국어** · [日本語](README.ja.md)

[![CI](https://github.com/jazz1x/ohmyboring/actions/workflows/ci.yml/badge.svg)](https://github.com/jazz1x/ohmyboring/actions/workflows/ci.yml)
![version](https://img.shields.io/badge/version-0.2.0-blue)
[![License: MIT](https://img.shields.io/badge/license-MIT-green)](LICENSE)
![local LLM](https://img.shields.io/badge/local%20LLM-Ollama%20%7C%20LM%20Studio-000)

**ohmyboring은 내가 어떻게 풀었는지를 기억합니다.** Claude Code 세션과 적재 가능한 Codex 트랜스크립트를 로컬의 사람이 읽는 위키로 바꾸고, *"전에 이거 어떻게 했더라"* 싶을 때 다시 꺼내줍니다 — 어떻게 풀었는지를 담아 두는 것이고, 회수 정밀도는 공개적으로 재는 중입니다(`make peek`). **클라우드 0 · 로컬 LLM 친화.**

```bash
# 가장 빠름 — 원라이너: ~/oh-my-boring에 클론, 빌드, 훅/MCP/워커까지 연결.
sh -c "$(curl -fsSL https://raw.githubusercontent.com/jazz1x/ohmyboring/main/install.sh)"
```

또는 단계별로:

```bash
git clone https://github.com/jazz1x/ohmyboring.git ~/oh-my-boring
cd ~/oh-my-boring
make up
make verify-llm     # 제공자, chat 모델, embedding 모델, 벡터 차원 확인
make doctor         # 스택, 훅, Codex 워커/큐, 마지막 적재 확인
make readiness      # 아침 브리핑 의존 전 strict 게이트
make collect N=20   # 과거 Claude Code 세션으로 vault 채우기 (새 클론은 비어 있음)
make ask Q="docker build cache 문제 어떻게 고쳤더라?"
```

> 새로 클론하면 **vault가 비어 있어** 첫날 `make ask`는 찾을 게 없습니다. `make collect`로 Claude 과거 기록을 채우고 나면, 이후 Claude 세션은 자동 축적되고 Codex는 적재 가능한 트랜스크립트를 워커가 처리합니다([적재하기](#적재하기-ingestion) 참고).

> **Docker**, **uv**, **jq**, **curl**, **git**, **make**, 그리고 로컬 LLM 서버 — **Ollama** 또는 **LM Studio** (또는 다른 OpenAI-compatible 엔드포인트)가 필요합니다. Python 버전은 uv가 `pyproject.toml` 대로 받으므로 시스템 Python 은 상관없습니다.
>
> 같은 맥에서 두 번째 클론은 컨테이너 이름과 포트가 고정이라 첫 번째와 충돌합니다. [문제 해결](#문제-해결) 표를 보세요.

**로컬 LLM 백엔드 선택:**

- **Ollama** — `llm.provider`가 `ollama`면 `make up`이 자동으로 서버를 시작하고 모델을 pull합니다. 수동으로 확인/시작하려면 `make ollama`를 실행하세요.
- **LM Studio** — 로컬 서버를 시작하고, 채팅 모델과 임베딩 모델을 각각 하나씩 로드한 뒤 `llm.provider`를 `lmstudio`로 바꾸고 `make verify-llm`을 실행하세요. ohmyboring은 정확한 모델 id와 임베딩 차원을 확인한 뒤에만 설정을 신뢰합니다.

첫 실행 성공 기준:

- `make up`이 0으로 끝나고 `http://127.0.0.1:7700/health`가 200을 반환합니다.
- `make verify-llm`이 설정된 두 모델 id를 찾고 실제 embedding 차원이 `llm.embed_dim`과 같습니다.
- `make doctor`가 스택, 훅/MCP, 워커/큐, 최신 적재 상태를 숨은 실패 없이 보여줍니다.
- 예약 아침 브리핑을 믿기 전 `make readiness`가 초록불이어야 합니다.

---

## 기능

1. **자동 축적** — 세션이 끝나거나 Codex 워커가 적재 가능한 트랜스크립트를 찾으면 `vault/wiki`에 정리된 마크다운 노트로 변환됩니다. 수동 관리 불필요.
2. **마크다운 중심 메모리** — 일반 텍스트, 사람이 읽기 쉬움, git diff 가능. 검색도 마크다운을 직접 읽습니다.
3. **로컬 전용** — 임베딩과 요약이 Ollama, LM Studio 또는 다른 OpenAI-compatible 엔드포인트에서 실행됩니다. 외부 API나 토큰 없음.

선택적으로 **pgvector** 가속기(`BORING_VECTOR=on`)를 켜면 유사도 검색 + GraphRAG이 추가됩니다.

---

## 평소에 이렇게 씁니다

- **세션은 지난 세션이 멈춘 자리에서 시작합니다.** 세션을 열면 `SessionStart` 훅이 그 프로젝트의 카드(최근 결정·위험·사실·다음 할 일)를 넣어 줍니다. 그 뒤 프롬프트마다 문장과 맞는 지난 노트를 세 개까지 붙여 줍니다(`hooks/recall.py`).
- **정해진 것은 정해진 그 자리에서 적습니다.** 결정과 그 이유, 마침내 찾은 원인, 내가 말한 규칙을 에이전트가 `remember` 로 노트 하나에 남기고, 정한 내용은 `claims`(주어·서술어·값·종류)에 넣어 목록에서 바로 꺼낼 수 있게 합니다.
- **다음 세션은 다시 풀기 전에 먼저 읽습니다.** "어디까지 했지"는 `next_actions`, 이미 정했을지 모르는 것은 `decisions`, 예전에 본 모양의 문제는 `recall` 로 확인합니다.
- **세션끼리 노트로 일을 넘깁니다.** 한 세션이 `remember` 로 인계 노트를 쓰면, 다른 세션(`/clear` 뒤나 다른 터미널)이 그 노트 번호로 `recall` 해서 이어받습니다.
- **아침은 요약으로 시작합니다.** `brief`·`weekly_brief` 도구가 최근 작업을 최신순으로 요약하고, `make card` 가 아침 제안 카드를 Slack 으로 보냅니다.

---

## 에이전트에 연결해 작업을 개선하기

엔진은 `http://localhost:7710/mcp` 에서 MCP 로 도구를 제공합니다. 이 저장소의 `.mcp.json` 이 Claude Code 에 등록하고, `install.sh` 가 Claude 훅과 Cursor/Codex MCP 항목도 연결합니다([훅 수동 연결](#훅-수동-연결) 참고).

메모리가 쓸모를 내는 고리:

1. **적기** — 정해지면 완성된 노트와 claims 를 `remember` 로 남깁니다.
2. **다시 풀기 전에 읽기** — 다시 따져 보기 전에 `recall`·`decisions`·`next_actions` 를 부릅니다.
3. **쓸모 표시** — `verdict` 로 세션이 받은 노트를 썼는지(`used`) 틀렸는지(`contested`) 남깁니다.

처음 해볼 명령 셋:

```bash
make remember M="새 clippy 가 빌드를 깨서 Rust 툴체인을 고정한다." T="툴체인 고정"
make ask Q="Rust 툴체인을 왜 고정했지?"
make doctor     # 스택·훅/MCP·워커/큐·최근 적재를 한 화면에
```

---

## 저장소: pgvector 또는 SurrealDB

- **바꾸기 전까지 기본값이자 원본은 pgvector 입니다**(`vector.backend` = `pgvector`). 둘 다 `BORING_VECTOR=on` 이 필요하고, 없으면 아래 단계는 실패합니다.
- **SurrealDB 로 바꾸려면** 엔진 이미지를 새로 짓고(`docker compose build boring-drudge`. 옛 이미지에는 `--discard-surreal-writes` 가 없습니다), `docker compose --profile surreal up -d boring-surreal` 로 SurrealDB 를 띄우고, `vector.backend` 를 `surreal` 로 바꾼 뒤, 엔진이 그 위에서 돌기 전에 한 번 채웁니다.
  1. 엔진을 멈춥니다: `docker compose stop boring-drudge`. 채우는 동안 `surreal` 로 도는 엔진이 쓴 것은 사라질 수 있고, 채우기가 늘 알아채지는 못합니다. 아직 복사되지 않은 claim 이나 노트를 고치면 성공이라고 답하면서 아무것도 쓰이지 않고, 채우기도 성공으로 끝납니다.
  2. 채웁니다: `docker compose run --rm boring-drudge drudge vector-fill`.
  3. 엔진을 띄웁니다: `docker compose up -d boring-drudge`. 이때부터 노트·청크·claim·그래프 간선은 SurrealDB 에만 쓰이고 pgvector 에는 쓰이지 않습니다.
- **엔진이 `surreal` 로 한 번이라도 돌고 나면 다음 `vector-fill` 은 거절합니다.** 노트를 쓴 사람이 없어도 그렇습니다. 시작할 때 도는 sync 가 간선을 다시 쓰기 때문입니다. 정상이고, 아무것도 지우지 않습니다. 그래도 다시 채우려면 엔진을 멈추고, `make backup-db` 뒤 `make backup-surreal PAIR=<방금 나온 .dump>` 로 떠 두고, 2번에 `--discard-surreal-writes` 를 붙여 돌린 뒤 엔진을 띄웁니다. 볼트에 파일이 있는 노트는 다음 sync 때 돌아오지만, SurrealDB 에만 쓴 것(`used`·`contested` 판정 등)은 먼저 `carry-back --apply` 로 pgvector 에 옮기지 않으면 그 백업에만 남습니다.
- **pgvector 로 돌아가려면** 엔진이나 sync 가 pgvector 에서 돌기 전에 SurrealDB 에만 있는 것을 옮깁니다.
  1. `docker compose stop boring-drudge` 뒤 `make backup-db`, 이어서 `make backup-surreal PAIR=<방금 나온 .dump>`. SurrealDB 는 띄워 둡니다.
  2. `vector.backend` 를 `pgvector` 로 바꿉니다.
  3. `docker compose run --rm boring-drudge drudge carry-back` 은 종류별로 가져올 것, 이미 같은 것, 안 가져오는 것과 이유를 세고 아무것도 쓰지 않습니다. 확인한 뒤 `--apply` 를 붙여 한 트랜잭션으로 씁니다.
  4. `docker compose up -d boring-drudge`.
  **`carry-back` 이 끝날 때까지 엔진을 멈춰 두어야 합니다.** 쓰기 직전에 SurrealDB 를 다시 읽지만, 그 읽기가 지나간 자리에 쓴 것은 가져오지 않고도 「썼음」으로 끝날 수 있습니다.
  순서를 어겨 pgvector 가 이미 다시 쓰였으면 `--apply` 는 거절합니다. `--over-pg-writes` 는 pgvector 가 다시 쓴 행과, pgvector 가 다시 읽었거나 없앤 노트에서 나온 claim·파생 간선을 빼고 가져옵니다. 판정·사용·건넴·gap·supersedes 기록은 그 노트도 가져옵니다. 다시 읽었는지 가를 수 없는 노트는 pgvector 것을 두고, 출력에 노트 경로를 냅니다. SurrealDB 에서 지운 것 가운데 pgvector 에도 적용하는 것은 이름 합치기가 지운 claim 뿐입니다. 볼트에서 파일이 없어진 노트의 pgvector 행은 sync 가 지우지 않고 남기며, 코드 색인은 `code-sync` 가 디스크에서 다시 만듭니다.
- **`make restore-db` 는 덮어쓰지 않고 갈아 끼웁니다**: 엔진을 멈추고 덤프를 두 번째 DB `boring_restore` 에 되살린 뒤, 끝까지 성공하면 지금 문서 수와 백업의 문서 수를 보여 주고, 확인을 받아 `boring` 으로 이름을 바꿉니다. 실패하면 `boring` 은 그대로입니다. 전의 DB 는 `boring_prev` 로 남으므로 디스크가 두 벌 듭니다. 스크립트는 `boring_prev` 를 지우지 않으며, 남아 있으면 다음 복원을 거절합니다. 확인이 끝나면 `docker compose --profile vector exec -T boring-postgres dropdb -U boring boring_prev` 로 비웁니다. 되돌리려면 `docker compose stop boring-drudge`, `docker compose --profile vector exec -T boring-postgres psql -U boring -d postgres -1 -c "ALTER DATABASE boring RENAME TO boring_bad_$(date +%s)" -c 'ALTER DATABASE boring_prev RENAME TO boring'`, `docker compose up -d boring-drudge` 순서입니다.
- **백업은 짝으로 뜹니다**: `make backup-db` 뒤 `make backup-surreal PAIR=<그 .dump>`. 짝 `.dump` 가 없는 `.surql` 은 되살릴 수 없습니다. 둘 다 되살리려면 `docker compose stop boring-drudge`, `make restore-db FILE=<.dump>` (`vector.backend` 가 `surreal` 이면 엔진을 멈춘 채로 둡니다), 빈 SurrealDB 에 `make restore-surreal FILE=<.surql> TARGET=boring-surreal`, `docker compose up -d boring-drudge` 순서입니다. SurrealDB 를 비우려면 `docker compose --profile surreal stop boring-surreal && mv data/surrealdata data/surrealdata.old && mkdir data/surrealdata && docker compose --profile surreal up -d boring-surreal`.
- **채우기는 복사이고, 바뀌는 때는 3번입니다.** 2번까지는 pgvector 가 원본입니다. 3번부터는 SurrealDB 가 원본이고, pgvector 는 채울 때의 모습 그대로 남습니다.
- SurrealDB 검색 후보 수 `ef` 의 기본값은 **2000** 입니다.

---

## 코드 싱크: 어떻게 쌓이고, 이어지고, 쓰이나

**쌓임.** `code_index.sources[]` 에 적은 저장소마다(적지 않으면 꺼져 있음) `code-sync` 가 Rust(`.rs`)·Python(`.py`)·셸(`.sh`, `.bash`) 파일을 Tree-sitter 로 파싱해 repository·file·symbol·relation 네 표에 넣습니다. 코드는 `vault/wiki` 로 복사하지 않습니다.

**이어짐.** 노트를 저장할 때 본문의 `path/to/file.rs:123` 언급이 앵커가 됩니다. 주어나 값에 그 파일 이름이 들어간 claim 이 앵커를 받고, 엔진은 그 줄을 덮는 심볼 본문의 해시(줄 번호가 없으면 파일 전체의 해시)를 저장합니다. 예약된 sync 마다 그 심볼을 다시 해시해서, 자리만 옮겼으면 앵커가 따라가고, 본문이 바뀌었거나 사라졌으면 claim 을 **stale** 로 표시합니다.

**쓰임.** 에이전트는 `code_search` 로 코드 색인을 찾고, `code_symbol` 로 심볼 하나와 그것이 닿는 곳을 읽고, `code_index_status` 로 색인 범위를 확인합니다. `corpus_status` 의 `claims_stale` 은 정해진 사실 가운데 가리키는 코드가 그 뒤 바뀐 것의 수입니다.

**한계.** 호출·import·참조 대상은 풀리지 않은 텍스트로 남습니다. 아직 그것을 심볼로 풀어 주는 단계가 없습니다.

---

## 적재하기 (ingestion)

메모리가 들어오는 경로는 네 가지입니다 — 설정 후 자동 경로들은 거의 손댈 일이 없습니다:

| 방법 | 명령 | 언제 |
| --- | --- | --- |
| **자동 (세션 종료 시)** | SessionEnd 훅 (`install.sh`가 설치) | 모든 Claude Code 세션 — `hooks/distill-session.py`가 트랜스크립트를 증류해 `remember`합니다. 짝이 되는 `UserPromptSubmit` 훅(`recall.py`)이 관련 과거 메모리를 새 프롬프트에 자동 주입합니다: 최대 세 개의 스니펫이며, 각각 그 노트가 정한 claim을 함께 싣습니다(`RECALL_CLAIMS_PER_HIT`). |
| **자동 (Codex 워커)** | 호스트 launchd/cron 워커 (`install.sh`가 설치) | Codex에는 SessionEnd 훅이 없습니다. 호스트 워커가 20분마다 `~/.codex/sessions/**/*.jsonl`을 스캔하고, 아직 쓰이는 중인 transcript와 실제 subagent rollout은 건너뛰며, 적재 가능한 transcript를 같은 `remember` 경로로 저장합니다. `hermes-agent`가 켜져 있으면 `codex-memory-ingest-worker`도 함께 설치됩니다. 둘 다 `make doctor`로 확인합니다. |
| **과거 세션 백필** | `make collect [N=20]` | 설치 직후, 비어 있는 vault를 `~/.claude/projects` 기록으로 채울 때. 최신순, 멱등(세션별 마커로 이미 증류한 건 건너뜀), 한 번에 `N`개만 처리해 CPU를 독점하지 않음. |
| **지금 바로 (세션 안 끝내고)** | `make distill-now` · `make remember M="…"` | 세션을 끝내지 않고 즉시 적재할 때. `distill-now`는 **현재** 트랜스크립트를 큐에 넣고 hermes(`boring-agent`)가 바로 비우게 하므로 hermes 가 떠 있어야 합니다. 세션 종료 시의 정상 적재도 그 뒤에 그대로 동작합니다(초기 노트 + 최종 노트가 함께 생길 수 있음). `remember`는 직접 작성한 노트를 저장합니다. |

### 훅 수동 연결

`install.sh`가 자동으로 해줍니다. 다시 하려면(또는 `BORING_WIRE=0`로 실행했다면):

```bash
uv run --locked python agents/shared/agent_wiring.py --install \
  --boring-home ~/oh-my-boring --server-name ohmyboring \
  --server-url http://localhost:7710/mcp
```

이 명령은 Claude 훅, Cursor/Codex MCP 항목, Codex 호스트 워커, 그리고 `hermes-agent`가 켜진 경우 Hermes cron 워커를 설정합니다. Claude만 직접 편집하려면 `~/.claude/settings.json`에 `python3 ~/oh-my-boring/hooks/distill-session.py`를 실행하는 `SessionEnd` 훅과 아래의 `UserPromptSubmit`·`SessionStart` 훅을 추가합니다.

Claude Code 훅이 부르는 것(`agents/shared/agent_wiring.py`가 정확히 이 네 개를 설치합니다):

| 훅 이벤트 | 부르는 것 | 하는 일 |
| --- | --- | --- |
| `SessionStart` | `agents/claude-code/session-start-recall.py` | 연 프로젝트(cwd / git remote 로 추정)의 최근 맥락 카드를 주입 |
| `UserPromptSubmit` | `hooks/recall.py` | 관련 과거 노트를 프롬프트에 주입 |
| `UserPromptSubmit` | `hooks/rules.py` | 내가 정한 상시 규칙을 트리거 단어가 나올 때 띄움 |
| `SessionEnd` | `hooks/distill-session.py` | 트랜스크립트를 증류해 `remember`로 저장 |

에이전트 자체의 메모리 폴더에 `.md`를 흩어 두는 대신 `remember` / `recall`로 기억하세요. 계약·결정·인계는 `remember`로 쓰고 `recall`로 읽습니다. 세션이 맥락 한도에 닿기 전에 `remember`로 인계 노트를 남기면, 새 세션이 `SessionStart` 또는 직접 `recall`로 받아 이어 갑니다.

---

## 내 메모리 보기

노트는 그냥 마크다운이므로, **`vault/` 폴더를 [Obsidian](https://obsidian.md) 보관함(vault)으로 열면** 그래프 뷰, 백링크, 태그, 전문 검색을 그대로 쓸 수 있습니다. 컴파일된 노트에는 이미 Obsidian-safe `tags`와 `[[wiki-00000000001]]` `relates_to` 링크가 들어 있어, 그래프 뷰가 메모리의 연결 관계를 바로 그려 줍니다(`BORING_VECTOR=on`일 때 GraphRAG 그래프가 이 링크로 투영되어 가장 풍부합니다). 별도 UI를 만들 필요가 없습니다. Obsidian이 만드는 `.obsidian/` 작업 폴더는 gitignore 처리되어, 내 레이아웃이 로컬에만 남고 git에 새지 않습니다.

Obsidian은 코퍼스가 무엇을 **담고 있는지** 보여 줍니다. 코퍼스가 실제로 무엇을 **하는지** — 회수 훅이
어떤 노트를 세션에 주입했는지, 검색기가 그 노트를 찾기까지 얼마나 멀리 뻗었는지, 측정 창이 계획대로
가고 있는지 — 는 `make peek`으로 보고 <http://127.0.0.1:7788>을 엽니다. 읽기 전용이고, 루프백에만
바인딩하며 그것을 바꿀 플래그가 없고, 생성 엔드포인트를 한 번도 부르지 않으며, 회사 출처 노트의
본문은 가립니다. 페이지에서 `?`를 누르면 키 맵이, `stop`은 종료입니다.

`make peek`이 코퍼스가 나에게 해 준 일을 보여 준다면, `make usage`는 그 비용을 보여 줍니다. 같은
로컬 transcript에서 접어 낸 토큰·모델 사용량을 날짜별·모델별·레포별·레인별로 냅니다. 팬아웃은 대화
자신의 합계에 섞이지 않고 별도 레인으로 잡히고, 재시도는 한 번만 과금되며, worktree는 부모 레포로
접힙니다. 출력하고 끝납니다 — 화면도 네트워크도 없고, 캐시된 인덱스 하나 덕분에 재스캔은 트리 전체를
훑는 대신 수 초로 끝납니다.

---

## 아키텍처

```mermaid
flowchart LR
  subgraph SRC [sources]
    CC([Claude Code session])
  end
  subgraph WRITE [WRITE · gated]
    D["distill-session.py"] --> REM["ohmyboring remember"]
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

- **Read door** — 빠르고 LLM 불필요. `make ask`, `recall.py`, MCP `recall`이 `vault/wiki`를 직접 읽습니다.
- **Write door** — gated. `distill-session.py`가 로컬 LLM을 호출하고 ohmyboring의 `remember` MCP tool로 기록합니다.
- **Duplicate gate** — 중복 노트는 기본적으로 건너뜁니다. 같은 세션이나 강한 rollout 복제에서 더 충실한 노트가 들어오면 `remember`가 같은 `wiki-00000000001.md`를 다시 쓰고 재적재합니다.

**역할 나눔(엔진·도구·에이전트).** 나눔의 근거는 `drudge/PHILOSOPHY.md`입니다. 가장 적은 구조로 가장 많은 틀린 상태를 막고(Layer 3, 54행), 나쁜 입력은 안쪽 깊이가 아니라 경계에서 거부합니다(Layer 2, 47행).
- **엔진**(`drudge`) — 결정론, LLM 없음: 게이트·중복 제거·검색·상한과 정지는 프롬프트가 아니라 코드에 있습니다.
- **도구**(MCP) — 둘 사이의 계약: 25개 도구(`remember`, `recall` …)가 에이전트가 부르는 것입니다.
- **에이전트** — 판단: 무엇을 쓰고 무엇을 물을지 정해 도구를 부르고, 넘긴 것은 엔진이 검사합니다.

### 작업 흐름 그래프 계약

적재 루프에는 `drudge/src/workflow.rs`에 Rust 쪽 작업 흐름 그래프 계약이 있고, `drudge/WORKFLOW.md`에 문서화되어 있습니다. 세션 발견, 증류, 해상도 검증, 보강, `remember`, 마커 갱신, 이벤트 기록, readiness 투영을 닫힌 타입의 상태 그래프로 표현합니다. 두 번째 런타임 오케스트레이터는 아닙니다. Python 훅/워커는 계속 호스트 I/O를 맡고, Rust는 노드/엣지 어휘와 그래프 형태 테스트를 소유합니다.

---

## 설정

정책은 **`boring.json`**(`make up`이 `boring.example.json`에서 `config/boring.json`을 만들고 `./boring.json`으로 연결)에:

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

| Key | 용도 |
|---|---|
| `note_lang` | `auto` · `ko` · `en` |
| `llm.provider` | `ollama`(모델 pull) · `lmstudio`(앱에서 로드, pull 없음) · `openai-compatible`(vLLM / llama.cpp / 원격) |
| `llm.base_url` / `llm.model` | OpenAI-compatible `/v1` 엔드포인트 + 합성 모델 |
| `llm.embed_model` / `llm.embed_dim` | 임베딩 모델 + 그 벡터 차원(커널의 유일한 모델) |
| `llm.bootstrap` | `auto` = 부트스트랩이 기동/pull 가능 · `manual` = 헬스체크만(서버는 사용자 소유) |
| `repos[]` | 경로/remote 규칙 → `origin=personal/company/mirror/community` |
| `code_index.sources[]` | 별도 AST 코드 코퍼스에 명시적으로 넣을 소스 루트. 현재 Tree-sitter로 Rust·Python·shell을 지원하며 opt-in 전에는 비활성 |
| `agents[]` | 에이전트 세션 대화 기록·어댑터 설정(원시 저장소·코드베이스 적재 아님) |
| `allow_company_origin` | boolean, 기본 `false`. `true` = `origin:company` 노트(회사 업무의 세션 경험)를 받아들인 코퍼스로 보고 감사 "clean" 표시를 뒤집지 않음. `false` 는 검토 대상으로 표시. 세션 경험에만 적용 — 회사 KB 원본은 계속 정책 밖 |
| `checkout_roots` | git 체크아웃이 들어 있는 디렉터리 목록(`~` 확장, 깊이 ≤ 3). 야간 위생 점검이 원격 저장소 이름 대신 체크아웃 폴더 이름으로 잡힌 프로젝트를 보고. 미설정 = 점검을 돌리지 않음(0 이 아니라 "스캔 안 함"으로 보고) |
| `card.note_links` | 아침 카드에서 노트 id 옆에 표시할 링크(순서대로). 키를 빼면 그 링크는 숨김. `obsidian`(`vault`, 선택 `folder`) · `file`(`folder` = 호스트 절대 경로, `~` 불가; `editor` URL 스킴, 기본 `vscode`) |
| `embed_model` / `embed_dim` (최상위) | 폐기 예정 v1 키(기본 `bge-m3` / `1024`). `llm.embed_model` / `llm.embed_dim` 이 없을 때만 대체값으로 읽음 — `llm.*` 키를 쓰세요 |
| `vector.backend` | 엔진의 벡터 인덱스 백엔드. `pgvector`(기본값) 또는 `surreal`. `surreal` 은 `vector.surreal`(`url`, `namespace`, `database`, `user`, `password_env`)의 SurrealDB 에서 벡터를 읽음(`--profile surreal` 로 띄우고 `vector-fill` 명령으로 채움). 엔진을 `surreal` 로 띄우기 전에 채우세요. 그때부터 문서·chunk·claim·간선은 SurrealDB 에만 쓰입니다. `vector-fill` 은 SurrealDB 를 먼저 비우므로, `pgvector` 에 없는 것이 SurrealDB 에 있으면 거절합니다(`--discard-surreal-writes` 로만 넘김). `vector-check` 와 doctor 는 엔진이 SurrealDB 에 쓰기 전까지 둘을 대조하고, 그 뒤에는 SurrealDB 안에서 서로 맞는지 봅니다. `recurrences` 는 `pgvector` 에 남으며, `config_get` 과 시작 로그가 둘 다 알림. 다른 값을 줘도 엔진은 멈추지 않고 `pgvector` 로 돌며, `config_get` 과 시작 로그가 그 사실을 알림 |

코드는 `vault/wiki`에 복사하지 않습니다. `boring.example.json`을 참고해 source를 활성화한 뒤 `cargo run --manifest-path drudge/Cargo.toml -- code-sync --repository <id>`로 적재하고, `code-status` 또는 MCP의 `code_search`, `code_symbol`, `code_index_status`로 조회합니다. Tree-sitter는 구문과 파싱 오류만 기록하며, 호출·import·reference의 대상 문자열은 semantic resolver를 붙이기 전까지 미해결 상태로 둡니다.

**LLM 백엔드 전환**은 config 블록 하나로 끝납니다. `make up`은 `scripts/llm-providers/<provider>.sh` 로 디스패치합니다.

### 로컬 LLM 백엔드

ohmyboring은 OpenAI-compatible `/v1` 서버라면 어디에나 연결할 수 있습니다. 공식 지원하는 백엔드는 **Ollama**와 **LM Studio** 두 가지입니다.

#### Ollama

`boring.example.json`의 기본값입니다. `make up`은 `scripts/llm-providers/ollama.sh`로 디스패치하여 Ollama가 실행 중인지 확인하고 필요하면 `llm.model` / `llm.embed_model`을 pull합니다. Docker 컨테이너 안에서는 호스트 Ollama에 `host.docker.internal`로 접근하며, 기본 `boring.json`도 이미 그렇게 설정되어 있습니다.

빠른 확인/시작:

```bash
make ollama
curl -s http://localhost:11434/api/tags
make verify-llm
```

#### LM Studio

LM Studio는 OpenAI-compatible `/v1` 서버로 붙습니다. Docker 컨테이너가 호스트의 LM Studio에 접근해야 하므로 `boring.json`에는 `host.docker.internal`을 쓰고, 호스트에서 직접 확인하거나 벤치마크할 때만 `localhost`를 씁니다.

```json
{
  "llm": {
    "provider": "lmstudio",
    "base_url": "http://host.docker.internal:1234/v1",
    "model": "<`/v1/models`가 반환하는 정확한 chat model id>",
    "embed_model": "<`/v1/models`가 반환하는 정확한 embedding model id>",
    "embed_dim": 768,
    "api_key_env": "BORING_LLM_API_KEY",
    "bootstrap": "manual"
  }
}
```

LM Studio 로컬 서버를 시작하고 chat 모델과 embedding 모델을 각각 하나씩 로드한 뒤, `make up` 전에 확인합니다:

```bash
curl -s http://localhost:1234/v1/models | jq -r '.data[].id'
make verify-llm
make up
make doctor
make readiness
```

모델 id는 LM Studio가 반환한 값과 정확히 같아야 합니다. `make verify-llm`은 `/v1/embeddings`도 직접 호출해 실제 벡터 길이가 `llm.embed_dim`과 같은지 확인합니다. 현재 1024d 릴리즈 경로에서는 LM Studio가 `bge-m3`를 서빙할 때만 vector-ready이고, `text-embedding-nomic-embed-text-v1.5`는 별도의 768d reset/re-index 경로입니다. 전체 체크리스트는 [LM Studio 런북](docs/runbooks/lmstudio.ko.md)을 참고하세요.

`.env`는 이제 시크릿 + 런타임 오버라이드 전용:

| Variable | 용도 |
|---|---|
| `BORING_VECTOR` | `on` 시 pgvector 활성화(선택) |
| `BORING_LLM_BASE_URL` / `BORING_LLM_MODEL` | `llm.base_url` / `llm.model` 런타임 오버라이드(선택). `drudge` 바이너리를 호스트에서 직접 실행한다면 `BORING_LLM_BASE_URL=http://localhost:11434/v1` 설정 |
| `BORING_LLM_API_KEY` | `llm.api_key_env`가 여기를 가리킬 때의 API 키(인증 provider) |
| `DOCKER_BIN` | GUI/launchd 환경의 `PATH`에 Docker가 없을 때 사용할 선택적 Docker CLI 경로 |
| `BORING_DISTILL_RESOLUTION` | 적재 해상도 계약: `compact`, `standard`, `evidence`(기본), `forensic`; 검증 실패 시 한 번 보강하고 그래도 실패하면 `remember` 차단 |
| `DISTILL_CLAMP` | 증류 모델 호출 한 번에 싣는 기록의 최대 문자 수(hermes 워커가 읽음). 더 긴 세션은 턴 경계에서 조각으로 나눠 노트 하나로 합칩니다. `INGEST_CLAMP`, 그다음 `12000` |
| `BORING_DISTILL_MAX_CHUNKS` | 세션당 증류하는 조각 수 상한(`16`). 못 한 조각이 있으면 노트에 `조각 n/m 만 증류함` 과 까닭이 적힙니다 |
| `CODEX_DISTILL_CLAMP` | Codex hook 이 남기는 최대 문자 수(앞뒤); `INGEST_CLAMP`, 그다음 `12000` |
| `RECALL_CLAIMS_PER_HIT` | 주입되는 스니펫마다 함께 실어 보낼 claim 개수(`2`). claim은 무엇을 정했고 다음이 무엇이며 무엇에 물렸는지입니다 — 스니펫이 그 노트가 무엇에 관한 것인지 말한다면, claim은 그것이 무엇으로 끝났는지 말합니다. 실제 한 주 주입으로 실측: 1개면 히트당 59자, 2개면 102자이고 스니펫 세 개가 이미 쓰는 840자 옆입니다. 히트의 54.4%가 두 번째 claim을 가지고 있습니다. `0`이면 인계를 끕니다 |
| `RECALL_RELEVANCE_MAX_DIST` | 회수된 hit이 주제에서 얼마나 벗어났는지를 *측정*하는 cosine 거리 상한(`0.514`). 이 값으로 버리는 일은 없습니다 — 스칼라 하나로는 두 부류가 갈리지 않습니다(`data/eval` 밴드가 겹치고, `0.514`는 라이브 주입 23건 중 47.8%를 버렸을 값입니다). 그래서 비용을 지불하는 대신 보고만 합니다. `vector_cosine`만 비교하며, `text_rank` hit이나 거리가 없는 hit은 이 값으로 판정하지 않습니다 |
| `BORING_EVENT_LOG` | 로컬 NDJSON fallback 스풀; 기본값 `~/.cache/oh-my-boring/events.ndjson` |
| `BORING_EVENT_SINK` | 이벤트 sink 모드: `db`(기본), `spool`, `both`. `db`는 엔진 DB에 먼저 쓰고 실패 시에만 스풀 |
| `BORING_EVENT_SPOOL` | fallback 스풀 정책: `on_failure`(DB 사용 시 기본), `always`, `off` |
| `BORING_EVENT_SINK_URL` | 선택적 DB 이벤트 엔드포인트; 기본값은 문의 `/events`(`$BORING_DOOR_URL/events`) |
| `BORING_EVENT_DB_MIRROR` | 레거시 호환 alias; `0`/`false`/`off`는 `BORING_EVENT_SINK=spool`, `1`/`true`/`on`은 `both` |
| `BORING_EVENT_RECENT_HOURS` | `make readiness`가 보는 최근 이벤트 범위; 기본값 `24` |
| `BORING_READINESS_NOTE_MAX_HOURS` | 브리핑 readiness가 허용하는 최신 노트 freshness 범위; 기본값 `48` |
| `BORING_READINESS_PENDING_TTL` | readiness에서 stale `.pending`으로 보는 임계값; `INGEST_PENDING_TTL`, 그다음 `1800`초를 기본으로 사용 |
| `BORING_READINESS_RETRY_TTL` | readiness에서 stale `.retry`로 보는 임계값; `INGEST_RETRY_TTL`, 그다음 pending 임계값을 기본으로 사용 |
| `BORING_OWNER_TOKEN` | 소유자 호출(`supersedes` 정정·카드 판정 버튼)에 필요한 공유 비밀값. 엔진·문·카드가 같은 값을 봐야 하고, compose 가 두 컨테이너에 넘긴다. 미설정 = 누구도 소유자로 쓸 수 없다 |
| `BORING_DOOR_URL` | 아침 카드·Claude Code SessionStart 훅·이벤트 싱크·브리핑이 문을 찾는 URL. 카드는 필수라 없으면 기동 거부(exit 2)한다. 훅·이벤트 싱크·브리핑은 `http://localhost:7710`(컨테이너 안에서는 `http://boring-door:7710`)으로 대체한다 |
| `SLACK_APP_TOKEN` / `SLACK_BOT_TOKEN` | 선택적 Slack 비서(`make secretary`); 봇 토큰에 `message.channels` 스코프가 필요하다 — 스레드 답글이 정정을 기억에 넣는 길이다 |

구조화 이벤트는 distill, collector/worker, `doctor`/`readiness`, `guard`, `eval`에서 기록됩니다. memory-ingest 이벤트에는 Rust 작업 흐름 그래프 계약을 따르는 `workflow=memory_ingest`, `workflow_node`, `workflow_outcome` 필드가 붙습니다. 이벤트는 OpenTelemetry 형태의 로그 레코드로 로컬 엔진 DB에 먼저 저장됩니다. NDJSON 파일은 엔진이 내려간 경우의 fallback 스풀이고, `BORING_EVENT_SINK=spool` 또는 `both`를 선택한 경우에만 의도적으로 파일 중심/동시 기록이 됩니다. DB 관점은 HTTP `/events`(`/otel-events` alias도 동일) 또는 MCP `events`로 보고, `make events`는 DB를 먼저 조회하되 실패하면 파일 스풀을 봅니다.

> **임베딩 모델을 바꾸면 전부 다시 임베딩해야 합니다.** 합성 모델(`llm.model`)은 자유롭게 교체해도 되지만, `llm.embed_model`을 바꾸면 저장된 벡터가 모두 낡은 것이 됩니다. 차원이 같더라도 이 절차를 따르세요 — 시스템은 차원이 같은 모델 교체를 막지 않습니다. (Gemini 문서, Gemini 모델 간 교체 기준: "you must re-embed all of your existing data".)
> 1. `make backup-db` (되돌릴 때: `make restore-db FILE=…`이 옛 모델 상태 전체를 복원합니다).
> 2. `boring.json`에서 `llm.embed_model`과 `llm.embed_dim`을 바꿉니다.
> 3. `make reset` → `make up`(vault에서 다시 ingest) → `make verify-llm`.
>
> **잃는 것:** 질의 로그(`query_log`), 답 라벨(`recall_label`), 이벤트(`event_log`), 소유자가 판정한 간선(`edge`의 `judge='owner'`), 실행 중 바뀐 claim 컬럼. 이것들은 1단계 백업 파일에만 남습니다. 흔한 차원: `bge-m3` = 1024 · OpenAI `text-embedding-3-small` = 1536 · `nomic-embed-text` = 768.

### 로컬 모델 선택

ohmyboring은 두 개의 로컬 모델을 사용합니다: 증류/ask용 **합성 모델**, 그리고 벡터 검색용 **임베딩 모델**. 합성 모델은 자유롭게 교체할 수 있고, 임베딩 모델도 바꿀 수 있지만 전부 다시 임베딩해야 합니다: `make backup-db`, `llm.embed_model` + `llm.embed_dim` 변경, `make reset` → `make up` → `make verify-llm` (잃는 것은 위 경고 참고).

아래는 MacBook RAM 용량별 동급 페어 가이드입니다. 해당 RAM에 쓸 만한 모델이 없으면 칸을 비워둡니다.

| MacBook RAM | gemma4 (Google) | qwen3 (Alibaba) | 비고 |
|------------:|-----------------|-----------------|------|
| 8 GB | *(비움)* | `qwen3:4b` | Gemma4는 8 GB에 실용적인 모델이 없음. |
| 16 GB | `gemma4:12b` | `qwen3:14b` | 가장 동급인 dense 페어 (12B vs 14B). |
| 24 GB | `gemma4:26b-a4b` | `qwen3:30b-a3b` | 동급 MoE 페어. |
| 32 GB | `gemma4:31b` | `qwen3:32b` | dense 플래그십 페어. |
| 48 GB | `gemma4:31b` | `qwen3:32b` | 32 GB와 동일하나 컨텍스트/동시 앱 여유. |
| 64 GB+ | *(비움)* | *(비움)* | 실용적인 새 로컬 페어 없음; `qwen3:235b-a22b`는 디스크 ~142 GB. |

벤치마크 명령:

```bash
# RAM 티어별 LLM 증류 벤치마크
make bench-llm                  # 기본 16 GB 티어
make bench-llm-tier TIER=32gb

# 임베딩 모델 벤치마크 (차원 / 지연 / 상식 검증)
make bench-embed
```

MacBook Pro(M5 Pro, 48 GB RAM) + 로컬 Ollama에서 측정한 결과, 16 GB 티어 페어(`gemma4:12b` vs `qwen3:14b`)는 한국어와 영어 프롬프트에서 유효 JSON 100%, 목표 언어 제목 100%, 2개 이상 본문 섹션 100%, 메타데이터 누수 없음을 기록했다. 일본어에서는 `qwen3:14b`가 가끔 제목을 한국어로 돌아가는 현상(3샘플 기준 일본어 제목 67%)이 있었고, `gemma4:12b`와 `qwen3:8b`는 100%를 유지했다. 평균 지연: `gemma4:12b` ~13–16초, `qwen3:14b` ~12–18초, `qwen3:8b` ~6–8초. `bge-m3` 임베딩은 텍스트당 평균 **0.105초**, 코사인 상식 검증도 통과했다.

언어별 상세 표, 태그 크기, 방법론, LM Studio 안내는 [`docs/reports/llm-pair-matrix.md`](docs/reports/llm-pair-matrix.md)를 참고하세요.

### 네이밍 계층

계층마다 이름 하나 — `ohmyzsh` ↔ `~/.oh-my-zsh` 패턴. 대상이 바뀌는 게 아니라 계층이 바뀝니다:

| 계층 | 이름 | 등장 위치 |
|---|---|---|
| 브랜드 / repo / MCP 서버 | `ohmyboring` | repo URL, `.mcp.json`, `--server-name` |
| 설치 디렉토리 / compose 프로젝트 | `~/oh-my-boring` | clone 경로, `BORING_HOME`, compose 프로젝트명 |
| 엔진 패키지 / 바이너리 | `drudge` | `Cargo.toml`, 소스, `drudge` CLI |
| 컨테이너 | `boring-*` | `boring-drudge` · `boring-postgres` · `boring-agent` |
| 환경변수 prefix | `BORING_*` | `BORING_VECTOR` · `BORING_URL` · `BORING_LLM_*` · `BORING_VAULT_DIR` · `BORING_HOME` |

---

## 명령어

| Command | 설명 |
|---|---|
| `make up` | ohmyboring 엔진 실행(hermes-agent 이미지가 있을 때만 함께 실행) |
| `make ollama` | Ollama 실행 확인(필요시 백그라운드 시작) |
| `make verify-llm` | provider 접근성, 로드된 모델 id, 실제 embedding 차원 확인 |
| `make doctor` | 스택, 훅, 마지막 적재, Codex 워커/큐 상태 진단 |
| `make readiness` | 브리핑 전 strict 게이트; 모델/임베딩, 훅, 컨테이너, 워커, stale marker, freshness finding이 있으면 실패 |
| `make self-verify-check` | 라이브 자가검증 요약을 현재 단계 계약으로 평가 |
| `make ask Q="..."` | recall + 요약 한 번에 |
| `make sync` | vault 재적재 |
| `make vault-cleanup-check` | 노트를 고치지 않고 vault 정리 계약 검증 |
| `make vault-cleanup-fix` | `vault/wiki` 백업 후 안전한 steward 수정 적용 및 재검증 |
| `make remember M="text"` | 한 줄 노트 작성 |
| `make collect [N=1]` | 과거 Claude Code 세션 lazy 백필 |
| `make hermes-build` | 선택적 hermes-agent 이미지 클론/빌드 |
| `make smoke` | end-to-end smoke test |
| `make logs` | 엔진 로그 |
| `make events [N=20]` | 엔진 DB의 최근 작업 흐름 이벤트 보기; 실패 시 로컬 스풀 fallback |
| `make guard` | fmt + clippy + test + Python py-compile·단위 테스트 + 셸 가드 테스트 + vault data-steward dry-run |
| `make quality` | 릴리즈 수용성 drift 게이트 |
| `make down` | 컨테이너 중지 |

---

## 사용 예시

### 지원 에이전트 전체 백필

```bash
# Claude Code (기본 make collect)
make collect N=20

# GitHub Codex (평소에는 Hermes 워커가 처리)
make doctor
COLLECT_LIMIT=20 uv run --locked python agents/codex/collect-sessions.py
```

### 일간/주간 소비

```bash
# 세션 시작용 구조화 컨텍스트 카드 (BORING_VECTOR=off에서도 동작)
curl -s -X POST http://localhost:7710/context \
  -H 'content-type: application/json' \
  -d '{"project":"omb","max_items":5}' | jq .

# 주간 브리핑 (BORING_VECTOR=on 필요)
curl -s -X POST http://localhost:7710/weekly \
  -H 'content-type: application/json' \
  -d '{"project":"omb"}' | jq .

# Slack으로 나갈 아침 브리핑 텍스트 미리보기
uv run --locked python agents/hermes/briefing.py

# Stalled register — 7일 이상 멈춘 항목 (BORING_VECTOR=on 필요)
curl -s -X POST http://localhost:7710/stalled \
  -H 'content-type: application/json' \
  -d '{"project":"omb","older_than_days":7}' | jq .
```

Hermes cron은 브리핑 스크립트의 stdout을 Slack `mrkdwn` 텍스트로 보냅니다. `make eval` fixture 노트는 게이트 실행 중 검색에는 쓰이지만, 종료 후 prune되며 recency/claim 브리핑 surface에서도 제외되어 일간/주간 브리핑에 섞이지 않습니다.

기록 방식 안내 (차단이 아니라 권유입니다):

- 계약·인계·판정 같은 기록은 로컬 `.md` 파일 대신 `remember` 로 남깁니다.
- 새 판은 `supersedes` 로 앞 판을 가리킵니다.
- `remember` 가 시간 초과로 보이면, 다시 쓰기 전에 볼트에서 제목으로 저장 여부를 먼저 봅니다: `rg -l --no-ignore '<제목 일부>' vault/wiki`.

### PII / 민감 데이터 게이트

정책은 `vault/rules/pii.yaml`에 있고, 선택적 gitignored `vault/rules/pii.local.yaml`로 오버레이할 수 있습니다:

```yaml
# vault/rules/pii.local.yaml — 회사 특정 형태, 커밋 금지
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

기본 정책은 `vault/rules/pii.yaml`(주민번호 등)로 제공되고, `pii.local.yaml`이 그 위에 병합됩니다. 규칙에 `action`이 없는데 `default_action`도 생략하면 `flag`가 됩니다.

`block` 규칙은 `remember` 시점에 노트를 거부하고, `redact` 규칙은 저장 전 마스킹하며, `flag` 규칙은 노트를 저장하면서 `pii-flag` 태그를 붙입니다. 특정 줄의 flag 규칙을 한 번만 통과시키려면 해당 줄에 면제 마커를 추가하세요:

```markdown
Jira 티켓 PROJ-1234 <!-- pii-allow: internal-ticket --> 는 공개입니다.
```

**비밀값 가리기(사용자 설정 없음).** PII 규칙과 별개로 `remember`는 노트 제목·본문의 알려진 자격 증명 모양을 `‹REDACTED›`로 바꾸고, 쿼리 로그도 같은 방식으로 가립니다. 대상은 Slack 토큰, `sk-` / `sk-ant-` API 키, AWS `AKIA…` 키, GitHub 토큰, Google `AIza…` 키, JWT, `-----BEGIN … PRIVATE KEY-----` 헤더, 값이 12자 이상인 `api_key` / `secret` / `token` / `password` / `bearer` 대입입니다. 이 목록은 설정이 아니라 코드의 상수(`drudge/src/redact.rs`)입니다. 끄거나 늘리는 설정 키·파일이 없습니다. 가리는 범위를 바꾸려면 `redact.rs`를 고쳐 다시 빌드해야 하고, 자기만의 모양은 위의 PII 규칙을 쓰세요.

**회사 정보 가르기.** `allow_company_origin`(gitignore 된 `boring.json`, 기본 `false`)은 감사가 `origin:company` 노트(회사 업무의 세션 경험)를 어떻게 다룰지 정합니다. `false`: 검토 대상으로 표시되고 감사 "clean" 표시가 뒤집힙니다. `true`: 받아들인 코퍼스로 보고 표시를 유지합니다. `false`(기본)이면 `decisions`·`risks`·`next_actions`·`stalled` 레지스터에서도 `company` 노트를 뺍니다. 쓰기를 막지는 않습니다. 어떤 노트가 `company`인지는 설정 표의 `repos[]` 규칙이 정합니다.

### MCP tool 호출 예시 (raw JSON-RPC)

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

## 에이전트 어댑터

`agents/`는 외부 에이전트를 ohmyboring 엔진에 연결하는 **호스트측 어댑터**입니다. 모든 어댑터는 동일한 MCP/HTTP 표면을 통해 ohmyboring와 통신하며, 모두 선택 사항입니다.

기존 `hooks/` 경로는 backward-compatible symlink 세트로 남아 있어, 기존 Claude Code `settings.json` 항목과 cron job이 깨지지 않습니다.

| 어댑터 | 경로 | 소비 주체 | 진입점 | 역할 |
|---|---|---|---|---|
| Claude Code | `agents/claude-code/distill-session.py` | `SessionEnd` / `Stop` hook | 세션을 요약해 `remember` 호출 |
| Claude Code | `agents/claude-code/session-start-recall.py` | `SessionStart` hook | 첫 턴 전에 구조화된 context(`/context`)를 불러옴 |
| Claude Code | `agents/claude-code/recall.py` | `UserPromptSubmit` hook | 관련 snippet을 가져와 프롬프트 context 주입 |
| Cursor | `agents/cursor/README.md` | MCP only | `~/.cursor/mcp.json` | `ohmyboring`를 MCP 서버로 노출 |
| Codex | `agents/codex/README.md` | MCP + 호스트 워커 백필 | `~/.codex/mcp.json` / launchd 또는 cron / `collect-sessions.py` | `ohmyboring`를 MCP 서버로 노출하고 적재 가능한 Codex 세션을 백필. 설치된 워커는 안정화된 rollout transcript를 수확하고 실제 subagent는 건너뜀 |
| hermes-agent | `agents/hermes/` | `hermes cron --script` + MCP | 설정 기반 cron(`briefing`, `morning-card`, `weekly-card`) + 직렬 백필 워커(`ingest-worker.py`, Codex 수집기). 카드 job은 `drudge card run`으로 카드를 실행합니다(전달은 `local` — 도구가 Slack에 직접 게시). 카드 스케줄은 hermes cron이 맡습니다(launchd `com.ohmyboring.morning-card` job은 2026-09-28에 제거) |
| scheduler | `agents/schedulers/collect-sessions.py` | cron / launchd / 수동 | 오래된 Claude Code 세션 lazy 백필 |
| shared | `src/ohmyboring/config.py` | 어댑터 import | `boring.json` 정책 로더 |
| shared | `agents/shared/agent_wiring.py` | `install.sh` | 활성화된 에이전트의 hook/MCP 설정을 idempotent하게 구성 |

### 소비 엔드포인트

메모리는 HTTP 엔드포인트나 MCP 서버(`http://localhost:7710/mcp`)로 접근할 수 있습니다:

| 엔드포인트 / MCP tool | 용도 | 벡터 백엔드 |
|---|---|---|
| `POST /context` / `context` | 구조화된 context 카드: decisions, risks, facts, glossary | 불필요 |
| `POST /next_actions` / `next_actions` | 다음 행동 대장: 명시된 다음 단계 + 활성 blocker | 필요 |
| `POST /stalled` / `stalled` | 정체 대장: 오래된 다음 단계와 blocker | 필요 |
| `POST /recurrences` / `recurrences` | 재발 대장: 과거의 실수를 되풀이하는 최근 risk/blocked claim | 필요 |
| `POST /status` / `project_status` | 프로젝트의 30일치 노트와 가까운 현행 claim — 요약이 아니라 재료 | 필요 |
| `POST /weekly` / `weekly_brief` | 프로젝트 전반의 최근 7일 | 필요 |
| `POST /decisions` / `decisions` | 프로젝트의 decision claim | 필요 |
| `POST /risks` / `risks` | 프로젝트의 risk/assumption/blocked claim | 필요 |
| `POST /ask` / `ask` | 메모리에서 바로 답하는 직접 질문 | 불필요 |
| `POST /search` / `recall` | 가공하지 않은 메모리 발췌. 각 hit은 서빙 경로에 비교 가능한 수치가 있을 때 `dist`와 `dist_kind`(`vector_cosine` 또는 `text_rank`)를 함께 냅니다. wiki-recall 폴백에서는 세 번째 비교 불가능한 척도의 점수를 보고하는 대신 둘 다 생략합니다 | 불필요. 시맨틱 검색은 활성화 시 벡터 사용 |
| `/remember` / `remember` | 정제된 노트 저장 | — |
| `POST /gap` / `gap` | 빈자리 기록 — `session_id`, `query`, `kind`(`missing`·`stale`·`broken`), `handed`(노트 source_path, `stale` 은 필수). 기록만 하고 판단하지 않습니다. `DOOR_LINK_WRITER=engine`(compose 기본값)이면 엔진이, `python`이면 문이 답합니다 | 불필요 |

문(`127.0.0.1:7710`)은 엔진의 경로 표를 대신 전달하고(기동 때 계약 스냅샷에서 읽어 엔진을 따라간다), 일부 경로는 `docker-compose.yml`의 `DOOR_*` 스위치(11개)에 따라 스스로 답한다(`engine`은 경로를 엔진에 넘기고 문은 프록시, `python`은 문이 답한다). `DOOR_LINK_WRITER=engine`이면 `GET`/`POST /repairs/split-subjects`와 `POST /gap`을 엔진이 답하고, 문은 POST split의 row 검증·다시 읽기·카드 행 정리만 맡는다. `DOOR_MEMORY_READER`는 `GET /approved`·`/claim-source`·`/claim-sources`·`/rules`를, `DOOR_SEARCH_READER`는 `/projects`와 `/search`를 가른다. `GET /projects?active_days=`는 문 자신의 DB 기반 변형이다. 운영에서는 11개 스위치가 모두 `engine`이다. 문에는 `/run/*` 경로가 없다 — 카드 프로그램은 hermes cron이 직접 실행한다. 등록되지 않은 경로는 404 — 만능 프록시가 아니다.

### 토큰 예산

자동 검색은 에이전트의 context window를 폭발시킬 수 있으므로, 검색 표면은 예산을 인식합니다.

- MCP `recall`은 `max_tokens`, `max_results`를 받습니다.
- HTTP `/search`는 `max_tokens`, `max_results`를 받습니다.
- `recall.py`는 `RECALL_MAX_TOKENS` / `RECALL_MAX_RESULTS`로 주입 context를 제한합니다.
- `recall.py`는 각 hit을 `RECALL_RELEVANCE_MAX_DIST`로 채점해 **필터가 버렸을 것**을 stderr에 남깁니다.
  실제로 버리는 경로는 없습니다 — 켜는 스위치 자체가 없습니다(이유는 변수 표 참조). 재도입은 양면
  predicate가 `data/eval`을 통과할 때만 가능합니다(false_drop 0/22, false_pass 2/6 이하, 그 값을
  맞춘 커밋이 아닌 다른 커밋에서).
- `/search` 응답의 각 hit은 비교 가능한 값이 있을 때 `dist`와 `dist_kind`(`vector_cosine` 또는
  `text_rank`)를 함께 반환합니다. wiki-recall fallback 경로는 세 번째 비교 불가 척도를 점수처럼
  내놓는 대신 두 필드를 생략합니다.
- `ask`/`brief` 합성은 검색된 context를 고정 문자 한도 아래로 유지합니다.

### 다른 에이전트

MCP를 지원하는 어떤 에이전트도 ohmyboring를 사용할 수 있습니다. 이 repo는 Claude Code, Cursor, Windsurf, Claude Desktop이 모두 읽는 표준 **`.mcp.json`**(root key `mcpServers`)을 제공합니다:

```json
{ "mcpServers": { "ohmyboring": { "type": "http", "url": "http://localhost:7710/mcp" } } }
```

`install.sh`가 자동으로 배선하는 것:
- Claude Code 훅 → `~/.claude/settings.json`
- `boring.json`에서 Cursor·Codex가 활성화되어 있으면 Cursor의 `~/.cursor/mcp.json`과 Codex의 `~/.codex/mcp.json`

그 외 에이전트는 루트 `.mcp.json`을 알맞은 위치로 복사하거나(예: Claude Desktop은 `~/.claude/mcp.json`) 에이전트 CLI로 HTTP MCP 서버를 추가하면 됩니다.

(VS Code Copilot은 root key `servers`를 쓰는 `.vscode/mcp.json`을 사용합니다. CLI 대안: `claude mcp add --transport http --scope project ohmyboring http://localhost:7710/mcp`. compose sibling 컨테이너는 `http://boring-door:7710/mcp`로 접근합니다.)

사용 가능한 tools (27개): `recall` · `neighbors` · `claims` · `entity`(기억 검색) · `code_search` · `code_symbol` · `code_index_status`(별도 AST 코드 코퍼스) · `ask` · `brief` · `weekly_brief`(생성 — LLM 실행) · `decisions` · `risks` · `next_actions` · `stalled` · `recurrences` · `project_status`(레지스터 — 행·재료 반환, LLM 없음) · `context` · `corpus_status` · `events` · `config_get`(구조화 / introspection) · `remember` · `forget` · `classify_repo` · `sync`(쓰기 / 유지보수) · `verdict`(걸어준 노트에 대한 판정) · `gap`(기억이 답하지 못한 질문 보고) · `slice_history`(조각 열쇠 하나의 run 이력).

기본 wiki-first 모드(`BORING_VECTOR=off`)에서는 recency/vector 순서, 그래프, 로컬 이벤트 DB에 의존하는 tool이 pgvector 백엔드를 필요로 하며, `BORING_VECTOR=on`을 설정하기 전까지 JSON-RPC `-32603`을 반환합니다: `neighbors`, `entity`, `claims`, `corpus_status`, `events`, `brief`, `weekly_brief`, `project_status`, `decisions`, `risks`, `next_actions`, `stalled`, `recurrences`, `verdict`, `gap`, `slice_history`. `recall`과 `ask`는 `vault/wiki`를 직접 읽고, `context`는 호출 가능하지만 store가 없으면 빈 claim 카드를 반환합니다. `remember`, `forget`, `sync`, `config_get`, `classify_repo`, `code_search`, `code_symbol`, `code_index_status`는 vector 모드가 필요 없습니다. 세 코드 tool은 활성화된 `code_index` source와 선행 `code-sync`가 필요합니다.

- `next_actions` *(`BORING_VECTOR=on` 필요)* — 다음 행동 레지스터: 최근 `next` claim과 활성 `blocked` claim을 짧은 할 일/차단 목록으로 요약합니다. 프로젝트 필터 optional.
- `stalled` *(`BORING_VECTOR=on` 필요)* — 정체 레지스터: `older_than_days`(기본 7)보다 오래된 `next`, `blocked` claim을 보여줍니다.
- `recurrences` *(`BORING_VECTOR=on` 필요)* — 재발 레지스터: 3일 이상 전 다른 노트의 오래된 claim 과 값이 코사인 거리 0.2 안에 있는 최근 `risk`/`blocked` claim 을 짝지어 보여줍니다("또 났네요"). predicate 가 꼬리표만 달면 `label_only: true` 로 표시합니다.
- `decisions` *(`BORING_VECTOR=on` 필요)* — 결정 레지스터: 최근 `decision` claim.
- `risks` *(`BORING_VECTOR=on` 필요)* — 위험 레지스터: 최근 `risk`·`assumption`·`blocked` claim.
- `entity` *(`BORING_VECTOR=on` 필요)* — 개념 조회, LLM 없음, pgvector·Surreal 어느 쪽이든 같은 답. `name` → `concept:<slug>` 노드(슬러그는 ingest와 같음)의 `note_count`·`recent_notes`·`co_occurring`, 없는 이름은 `found:false` + 가까운 이름 5개. `source_path` → 임베딩 코사인으로 순위 매긴 후보 개념 최대 10개(`score` 포함); 고르는 일은 호출자가 한다.
- `neighbors` *(`BORING_VECTOR=on` 필요)* — 토픽에서 출발하는 그래프 순회: 쿼리가 번호(`wiki-NNNN`)로 부른 노트에서 출발하고(임베딩 없음), 없으면 쿼리를 임베딩해 가장 가까운 노트 하나를 잡아 `{hit, graph_neighbors, semantic_neighbors, linked, linked_total, linked_truncated, named_not_found}` JSON 을 반환합니다. `hit`은 출발 노트 경로, `graph_neighbors`는 그 노트의 project/topic 라벨, `semantic_neighbors`는 공유 tool/concept 라벨이며 — 노트 경로가 아니라 평탄한 문자열입니다. `linked` 는 그 노트가 부른 노트·그 노트를 부른 노트·대신한 노트와 대신된 노트의 목록(`{path, title, relation: mentions|supersedes, direction: out|in, kind, decision, handoff}`, 최대 40개)이고, `linked_total` 은 전체 수, `linked_truncated` 는 잘렸는지입니다. `named_not_found` 는 쿼리가 부른 `wiki-NNNN` 번호 중 저장소에 노트가 없는 것의 목록(없으면 `[]`)이라, 없는 번호가 다른 노트의 답으로 조용히 바뀌지 않습니다 — 그때 `hit` 은 노트가 있는 첫 번호의 노트, 없으면 가장 가까운 노트입니다.
- `claims` *(`BORING_VECTOR=on` 필요)* — 쿼리 근처의 현재(미대체) `{subject, predicate, value}` 결정 top-k.
- `corpus_status` *(`BORING_VECTOR=on` 필요)* — KB 상태 스냅샷(파일/청크 수, origin/kind/project별, 오염도, graph/semantic 노드+엣지).
- `events` *(`BORING_VECTOR=on` 필요)* — DB에 OpenTelemetry 형태로 저장된 최근 workflow/adapter 이벤트를 반환합니다. component, event, status, run_id, workflow, since_hours로 필터링할 수 있습니다.
- `ask` / `brief` / `weekly_brief` — LLM을 실행하는 tool. `ask`는 출처를 인용해 답하고 wiki-first 모드에서도 동작하며, 브리핑 둘은 `BORING_VECTOR=on`이 필요합니다.
- `project_status` *(`BORING_VECTOR=on` 필요)* — 프로젝트의 최근 30일 노트와 가장 가까운 현행 claim 을 편집 없이 늘어놓습니다. 요약이 아니라 재료이고, 요약은 부른 쪽이 합니다. 엔진의 LLM 요약으로 되돌리려면 `DOOR_REGISTER_READER=engine`.
- `decisions` / `risks` / `next_actions` / `stalled` / `recurrences` — 레지스터. claim 행을 그대로 돌려주며 경로에 LLM이 없습니다: 같은 질문에 같은 답이고, 산문을 짓던 때의 119.6초 대신 0.02초로 실측됐습니다. `BORING_VECTOR=on`이 필요하고, 결과가 잘리면 응답이 그렇게 말합니다(`limit_applied`).
- `forget` — 이전 기간 동안 닫혀 있습니다 — 모든 호출이 거부되고 아무것도 지워지지 않습니다. 노트 정정은 `remember` + `supersedes` 로 하세요.
  동기화의 prune 과 `scripts/dedup-wiki.py --apply` 도 멈춰 있습니다.

구조화 tool(`neighbors`, `entity`, `claims`, `corpus_status`, `events`, `config_get`, `code_search`, `code_symbol`, `code_index_status`, `ask`, `brief`, `weekly_brief`, `project_status`, `decisions`, `risks`, `next_actions`, `stalled`, `recurrences`, `context`)은 텍스트 블록과 함께 네이티브 `structuredContent`(JSON)를 반환하고, 산문/ack tool(`recall`, `remember`, `forget`, `sync`, `classify_repo`)은 텍스트를 반환합니다.

MCP 호출 예시 (HTTP 위의 raw JSON-RPC):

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
        "max_results": 3
      }
    }
  }' | jq .
```

### 선택사항: hermes-agent

[hermes-agent](https://hermes-agent.org)는 서드파티 자율 supervisor입니다. Slack, 오케스트레이션, cron 기반 백필을 ohmyboring의 MCP 백엔드로 구동할 수 있습니다. 이미지를 별도로 빌드하면 `make up`이 자동으로 감지합니다.

`boring.json`에서 hermes-agent를 켜면 `make up`이 자동으로 연결합니다:

- `~/.hermes/config.yaml`에 `mcp_servers.ohmyboring`를 추가
- 정본 `~/.hermes/scripts/briefing.py`를 설치(문에는 `door_url()`, 즉 `BORING_DOOR_URL`로 접근)
- `make smoke`에서 연결을 검증

`boring.json`에서 켭니다:

```json
{
  "id": "hermes-agent",
  "enabled": true,
  "adapter": "cron"
}
```

`~/.hermes/config.yaml`이나 `~/.hermes/scripts/briefing.py`를 직접 수정했다면 먼저 백업하세요. `make up`은 덮어쓰기 전에 `.omb-bak` 사본을 남깁니다.

---

## 배포

| Mode | 방법 |
|---|---|
| **Docker** (기본) | `make up` |
| **Native** | `cd drudge && BORING_VAULT_DIR="$PWD/../vault" BORING_HTTP_ADDR=127.0.0.1:7700 cargo run --release -- serve` |

> Native `serve`는 `BORING_VAULT_DIR`가 필요합니다 — 없으면 `remember`가 `BORING_VAULT_DIR not set`으로 실패합니다. 또한 기본값으로 `0.0.0.0:7700`에 바인딩하므로, loopback으로만 열려면 `BORING_HTTP_ADDR=127.0.0.1:7700`을 설정하세요.

---

## 개발 · 가드레일

- SSOT 문서: `drudge/{PHILOSOPHY,RUST-STYLE,ENFORCEMENT}.md`
- `make guard` = `rustfmt --check` + `clippy -D warnings` + `cargo test` + Python py-compile·단위 테스트 + 셸 가드 테스트 + vault data-steward dry-run
- `make quality` = MCP tool, vector 모드 문서, 제거된 위험 surface의 릴리즈 수용성 drift 게이트
- CI: `rust-gate` (includes `quality_gate`; unit targets and the Python DB suites against a Postgres service) · `db-gate` (the drudge `tests/` DB suites, run in parallel with `rust-gate`) · `gitleaks` · `cargo-deny` (bans · licenses · sources) · `trivy` · `compose-config` · `docker-build` (builds the image once; `eval-gate` loads it) · `release-build` · `eval-gate`
- Scheduled (not on PRs): `deny-advisories` (cargo-deny advisories, daily) · `db-tests` (the `#[ignore]` pg+surreal suites, daily)
- `unsafe_code = "forbid"`

---

## 문제 해결

| 증상 | 해결 |
|---|---|
| `make up` 실패 | Ollama 확인: `curl -sf http://127.0.0.1:11434/api/tags` |
| LM Studio 선택 후 `make up` 실패 | LM Studio 로컬 서버를 켜고 `boring.json`의 chat/embedding 모델 id를 정확히 로드한 뒤 `make verify-llm` 실행 |
| `embedding dim mismatch` 오류 | `/v1/embeddings`의 실제 출력 길이가 `boring.json`의 `llm.embed_dim`과 다릅니다. 모델을 바꾸려면 `make backup-db` 후 `boring.json`의 `llm.embed_model` + `llm.embed_dim`을 바꾸고 `make reset` → `make up` → `make verify-llm`을 실행하세요 |
| 포트 충돌 | `lsof -i :7700 -i :5432 -i :11434` |
| 두 번째 `make up` / 재클론 실패 | 먼저 `make down`을 실행하세요 — 컨테이너 이름이 고정이고 `127.0.0.1:7700` / `:5432`에 바인딩하므로, 두 번째 스택이 실행 중인 스택과 충돌합니다 |
| agent 시작 안 됨 | `BORING_CORE_ONLY=1 make up`로 core-only 실행. hermes 이미지는 별도 빌드 필요 |
| Linux: 컨테이너가 호스트 Ollama에 접근 못 함 | Linux에서는 Ollama가 기본적으로 `127.0.0.1`에 바인딩하므로, `host.docker.internal`이 해석되더라도 컨테이너는 닫힌 포트에 부딪힙니다. Ollama를 모든 인터페이스에 바인딩하고(`OLLAMA_HOST=0.0.0.0:11434` 후 재시작) 그리고/또는 호스트 방화벽에서 docker 브리지를 허용하세요 |
| 정상인가? / 마지막 distill이 됐나? | `make doctor` — 빠른 상태 + 마지막 적재 + Codex 워커/큐 점검 |
| 내일 아침 브리핑을 믿어도 되나? | `make readiness` — strict 게이트; 훅/모델/컨테이너/적재 finding이 모두 통과해야 함 |
| `make readiness`가 stale marker를 보고함 | `~/.cache/boring-distill`을 확인하세요. 오래된 `.pending`, `.retry`, `.dead` marker는 자율 적재가 멈췄거나 조정이 필요하다는 뜻이므로 예약 브리핑을 믿기 전에 처리해야 합니다 |
| `make readiness`가 최신 노트 stale을 보고함 | 브리핑 결과에 의존하기 전에 적재를 실행하거나 확인하세요. 브리핑 윈도우를 의도적으로 길게 잡을 때만 `BORING_READINESS_NOTE_MAX_HOURS`를 늘립니다 |
| 가장 최근에 뭐가 실패했나? | `make events` — raw transcript 없이 최근 DB 작업 흐름 타임라인 확인 |

---

## Ollama 계속 켜두기

`make up`은 Ollama가 안 켜져 있으면 시작하지만, 나중에 꺼지면 다음 세션 적재가 실패합니다.

- 빠른 확인/시작: `make ollama`
- 재부팅 후에도 유지 (macOS):
  ```bash
  brew services start ollama
  ```
- 또는 지속 터미널에서: `ollama serve`

## 주기적 sync

엔진은 4시간마다 deterministic sync를 예약하지만, `vault/wiki/`를 수동으로 수정하거나 vector/graph 데이터를 더 자주 최신화하려면:

```bash
make sync
```

자동 sync를 원하면 cron 추가:

```bash
# 매시간
0 * * * * cd ~/oh-my-boring && make sync >/tmp/omb-sync.log 2>&1
```

---

## 디렉토리

```text
oh-my-boring/
├─ drudge/                  # Rust 엔진
├─ src/ohmyboring/          # Python 패키지 (엔진 이식, 문 로직)
├─ integrations/            # LangChain · LangGraph · Deep Agents 패키지
├─ agents/                  # 호스트측 에이전트 어댑터
│  ├─ claude-code/          # Claude Code hooks
│  ├─ codex/                # Codex 어댑터
│  ├─ cursor/               # Cursor 어댑터
│  ├─ door/                 # 문 (:7710)
│  ├─ hermes/               # hermes-agent cron + 카드 입구(run-*.sh)
│  ├─ memory/               # Deep Agents 메모리 스토어
│  ├─ schedulers/           # cron/launchd 백필
│  ├─ shared/               # 정책/설정 라이브러리
│  └─ slack/                # 카드 프로그램
├─ hooks/                   # backward-compatible symlink → agents/
├─ scripts/                 # guard.sh · smoke.sh · doctor.sh · …
├─ docs/                    # PRD · RUNBOOK · reports
├─ config/                  # (비어 있음, .gitkeep)
├─ vault/                   # raw → wiki 메모리
├─ data/                    # Postgres 데이터 (gitignored)
├─ docker-compose.yml
├─ start.sh
├─ config/boring.json       # 정책 (make up 시 생성)
├─ boring.json              # config/boring.json 으로의 링크
└─ Makefile
```

> **vault/wiki ID 안내:** `wiki-0000.md`는 repo에 포함된 샘플 노트이며 ID가 네 자리인 유일한 노트입니다. 개인 노트는 열한 자리 ID로 `wiki-00000000001.md`부터 시작하며 gitignore 처리되어 private 내용이 git에 섞이지 않습니다.
>
> **플랫폼 안내:** macOS와 Linux에서 테스트되었습니다. `hooks/`가 backward-compatible symlink를 사용하므로 Windows는 아직 공식 지원하지 않습니다.
