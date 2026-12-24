# ohmyboring

[English](README.md) · [한국어](README.ko.md) · **日本語**

[![CI](https://github.com/jazz1x/ohmyboring/actions/workflows/ci.yml/badge.svg)](https://github.com/jazz1x/ohmyboring/actions/workflows/ci.yml)
![version](https://img.shields.io/badge/version-0.2.0-blue)
[![License: MIT](https://img.shields.io/badge/license-MIT-green)](LICENSE)
![local LLM](https://img.shields.io/badge/local%20LLM-Ollama%20%7C%20LM%20Studio-000)

**ohmyboring は、自分がどう解いたかを覚えておくための道具です。** Claude Code のセッションと、取り込み可能な Codex トランスクリプトをローカルの読める wiki に変換し、*"前これどうやったっけ？"* と思ったときに呼び戻します — どう解いたかを残すものであり、想起の精度は公開で測定中です（`make peek`）。**クラウド 0 · ローカル LLM に優しい設計。**

```bash
# 最速 — ワンライナー: ~/oh-my-boring にクローン、ビルド、フック/MCP/ワーカーまで連携。
sh -c "$(curl -fsSL https://raw.githubusercontent.com/jazz1x/ohmyboring/main/install.sh)"
```

または手動で:

```bash
git clone https://github.com/jazz1x/ohmyboring.git ~/oh-my-boring
cd ~/oh-my-boring
make up
make verify-llm     # 提供元、chat モデル、embedding モデル、ベクトル次元を確認
make doctor         # スタック、フック、Codex ワーカー/キュー、最終取り込みを確認
make readiness      # 朝ブリーフィングに頼る前の strict ゲート
make collect N=20   # 過去の Claude Code セッションで vault を埋める（新規クローンは空）
make ask Q="docker build cache の問題、どう直したっけ？"
```

> 新規クローンは **vault が空** なので、初日の `make ask` は何も見つけられません。`make collect` で Claude の過去記録を埋めれば、以降の Claude セッションは自動蓄積され、Codex は取り込み可能なトランスクリプトをワーカーが処理します（[取り込み](#取り込み-ingestion)参照）。

> **Docker**、**uv**、**jq**、**curl**、**git**、**make**、およびローカル LLM サーバー — **Ollama** または **LM Studio** (または別の OpenAI-compatible エンドポイント)が必要です。Python のバージョンは uv が `pyproject.toml` のとおりに取得するため、システムの Python は関係ありません。
>
> 同じ Mac 上の 2 つ目のクローンは、コンテナ名とポートが固定のため 1 つ目と衝突します。[トラブルシューティング](#トラブルシューティング)の表を参照してください。

**ローカル LLM バックエンドを選ぶ:**

- **Ollama** — `llm.provider` が `ollama` の場合、`make up` が自動的にサーバーを起動し、必要なモデルを pull します。手動で確認/起動するには `make ollama` を実行してください。
- **LM Studio** — ローカルサーバーを起動し、チャットモデル 1 つと埋め込みモデル 1 つをロードしてから、`llm.provider` を `lmstudio` に変更し `make verify-llm` を実行してください。ohmyboring は正確なモデル id と埋め込み次元を確認してから、その設定を信頼します。

初回実行の成功条件:

- `make up` が 0 で終了し、`http://127.0.0.1:7700/health` が 200 を返します。
- `make verify-llm` が設定済みの 2 つの model id を検出し、実際の embedding 次元が `llm.embed_dim` と一致します。
- `make doctor` がスタック、フック/MCP、ワーカー/キュー、最新取り込み状態を隠れた失敗なく表示します。
- 予約された朝ブリーフィングを信頼する前に `make readiness` が green である必要があります。

---

## 機能

1. **自動蓄積** — セッション終了時、または Codex ワーカーが取り込み可能なトランスクリプトを見つけたときに `vault/wiki` へ整理されたマークダウンノートとして保存。手動管理不要。
2. **マークダウン中心のメモリ** — プレーンテキストで人に優しく、git diff 可能。検索もマークダウンを直接読みます。
3. **ローカル専用** — 埋め込みと要約が Ollama、LM Studio、または別の OpenAI-compatible エンドポイントで実行されます。外部 API やトークン不要。

オプションの **pgvector** アクセラレータ（`BORING_VECTOR=on`）を有効にすると、類似度検索 + GraphRAG が追加されます。

---

## 普段の使い方

- **セッションは前のセッションが止まったところから始まります。** セッションを開くと `SessionStart` フックが、開いたプロジェクトのカード（最近の決定・リスク・事実・次にやること）を差し込みます。その後はプロンプトごとに、文面に合う過去のノートを最大 3 件付けます（`hooks/recall.py`）。
- **決まったことは決まったその場で書き残します。** 決定とその理由、ようやく突き止めた原因、自分が言ったルールを、エージェントが `remember` で 1 件のノートに残し、決めた内容は `claims`（主語・述語・値・種類）に入れて一覧からすぐ引けるようにします。
- **次のセッションは解き直す前にまず読みます。** 「どこまでやったか」は `next_actions`、もう決まっているかもしれないことは `decisions`、見覚えのある形の問題は `recall` で確かめます。
- **セッション同士はノートで仕事を渡します。** あるセッションが `remember` で引き継ぎノートを書き、別のセッション（`/clear` の後や別のターミナル）がそのノート番号で `recall` して引き継ぎます。
- **朝は要約から始まります。** `brief`・`weekly_brief` ツールが最近の作業を新しい順に要約し、`make card` が朝の提案カードを Slack に送ります。

---

## エージェントにつないで作業を良くする

エンジンは `http://localhost:7710/mcp` で MCP ツールを提供します。このリポジトリの `.mcp.json` が Claude Code に登録し、`install.sh` が Claude フックと Cursor/Codex の MCP 設定もつなぎます（[フックを手動で設定](#フックを手動で設定) 参照）。

メモリが役に立つ輪:

1. **書く** — 決まったら、完成したノートと claims を `remember` で残します。
2. **解き直す前に読む** — もう一度考える前に `recall`・`decisions`・`next_actions` を呼びます。
3. **役に立ったかを記録する** — `verdict` で、セッションに渡されたノートが使われたか（`used`）間違っていたか（`contested`）を残します。

まず試すコマンド 3 つ:

```bash
make remember M="新しい clippy がビルドを壊したので Rust ツールチェーンを固定する。" T="ツールチェーン固定"
make ask Q="Rust ツールチェーンはなぜ固定した?"
make doctor     # スタック・フック/MCP・ワーカー/キュー・最新の取り込みを一画面で
```

---

## ストレージ: pgvector または SurrealDB

- **切り替えるまでは pgvector が既定値であり原本です**（`vector.backend` = `pgvector`）。どちらも `BORING_VECTOR=on` が必要で、ないと以下の手順は失敗します。
- **SurrealDB に切り替えるには**、エンジンのイメージを作り直し（`docker compose build boring-drudge`。古いイメージには `--discard-surreal-writes` がありません）、`docker compose --profile surreal up -d boring-surreal` で SurrealDB を起動し、`vector.backend` を `surreal` にしたうえで、エンジンがその上で動く前に一度埋めます。
  1. エンジンを止めます: `docker compose stop boring-drudge`。埋めている間に `surreal` で動くエンジンが書いたものは失われることがあり、充填が必ず気づくとは限りません。まだコピーされていない claim やノートを直すと、成功と答えながら何も書かれず、充填も成功で終わります。
  2. 埋めます: `docker compose run --rm boring-drudge drudge vector-fill`。
  3. エンジンを起動します: `docker compose up -d boring-drudge`。以後、ノート・チャンク・claim・グラフのエッジは SurrealDB にだけ書かれ、pgvector には書かれません。
- **エンジンが一度でも `surreal` で動くと、次の `vector-fill` は拒否します。** 誰もノートを書いていなくても同じです。起動時の sync がエッジを書き直すためです。これは正常で、何も消しません。それでも埋め直すには、エンジンを止め、`make backup-db` のあと `make backup-surreal PAIR=<出力された .dump>` で控えを取り、手順 2 に `--discard-surreal-writes` を付けて実行し、エンジンを起動します。vault にファイルがあるノートは次の sync で戻りますが、SurrealDB にだけ書いたもの（`used`・`contested` の判定など）は、先に `carry-back --apply` で pgvector へ移さないと、その控えにしか残りません。
- **pgvector に戻るには**、エンジンや sync が pgvector で動く前に、SurrealDB にだけあるものを移します。
  1. `docker compose stop boring-drudge` のあと `make backup-db`、続けて `make backup-surreal PAIR=<出力された .dump>`。SurrealDB は起動したままにします。
  2. `vector.backend` を `pgvector` にします。
  3. `docker compose run --rm boring-drudge drudge carry-back` は、種類ごとに移すもの・すでに同じもの・移さないものと理由を数え、何も書きません。確認してから `--apply` を付けて一つのトランザクションで書きます。
  4. `docker compose up -d boring-drudge`。
  **`carry-back` が終わるまでエンジンを止めておく必要があります。** 書き込みの直前に SurrealDB を読み直しますが、その読み取りが通り過ぎた場所に書かれたものは移されず、それでも「書き込み済み」で終わることがあります。
  pgvector がすでに書き直されている場合、`--apply` は拒否します。`--over-pg-writes` は pgvector が書き直した行と、pgvector が読み直した、または削除したノートから出た claim と派生エッジを除いて移します。判定・使用・受け渡し・gap・supersedes の記録は、そのノートの分も移します。読み直したかどうか判別できないノートは pgvector の内容を残し、出力にノートのパスを出します。SurrealDB で削除したもののうち pgvector でも削除するのは、名前の統合で消した claim だけです。ファイルを消したノートの pgvector の行は sync が削除せずに残し、コード索引は `code-sync` がディスクから作り直します。
- **`make restore-db` は上書きせず入れ替えます**: エンジンを止め、ダンプを二つ目の DB `boring_restore` に復元し、最後まで成功すると現在とバックアップのノート数を表示し、確認を受けて `boring` に改名します。失敗した場合 `boring` はそのままです。以前の DB は `boring_prev` として残るため、ディスクは二つ分必要です。スクリプトは `boring_prev` を削除せず、残っている間は次の復元を拒否します。確認できたら `docker compose --profile vector exec -T boring-postgres dropdb -U boring boring_prev` で空けます。戻すには `docker compose stop boring-drudge`、`docker compose --profile vector exec -T boring-postgres psql -U boring -d postgres -1 -c "ALTER DATABASE boring RENAME TO boring_bad_$(date +%s)" -c 'ALTER DATABASE boring_prev RENAME TO boring'`、`docker compose up -d boring-drudge` の順です。
- **バックアップは対で取ります**: `make backup-db` のあと `make backup-surreal PAIR=<その .dump>`。対の `.dump` がない `.surql` は復元できません。両方を復元するには `docker compose stop boring-drudge`、`make restore-db FILE=<.dump>`（`vector.backend` が `surreal` ならエンジンは止めたままになります）、空の SurrealDB に `make restore-surreal FILE=<.surql> TARGET=boring-surreal`、`docker compose up -d boring-drudge` の順です。SurrealDB を空にするには `docker compose --profile surreal stop boring-surreal && mv data/surrealdata data/surrealdata.old && mkdir data/surrealdata && docker compose --profile surreal up -d boring-surreal`。
- **充填はコピーで、切り替わるのは手順 3 です。** 手順 2 までは pgvector が原本です。手順 3 からは SurrealDB が原本になり、pgvector は埋めた時点のまま残ります。
- SurrealDB の検索候補数 `ef` の既定値は **2000** です。

---

## コード同期: どう蓄積され、つながり、使われるか

**蓄積。** `code_index.sources[]` に書いたリポジトリごとに（書かなければ無効）、`code-sync` が Rust（`.rs`）・Python（`.py`）・シェル（`.sh`、`.bash`）のファイルを Tree-sitter で解析し、repository・file・symbol・relation の 4 つの表に入れます。コードは `vault/wiki` にコピーしません。

**つながり。** ノートを保存するとき、本文中の `path/to/file.rs:123` という言及がアンカーになります。主語か値にそのファイル名を含む claim がアンカーを受け取り、エンジンはその行を覆うシンボル本体のハッシュ（行番号がなければファイル全体のハッシュ）を保存します。予定された sync のたびにそのシンボルを再ハッシュし、位置が動いただけならアンカーが追いかけ、本体が変わったか消えたなら claim を **stale** と記録します。

**使われ方。** エージェントは `code_search` でコード索引を探し、`code_symbol` でシンボル 1 つとその到達先を読み、`code_index_status` で索引の範囲を確かめます。`corpus_status` の `claims_stale` は、決まった事実のうち指しているコードがその後変わったものの数です。

**限界。** 呼び出し・import・参照の対象は解決されないテキストのまま残ります。それをシンボルに解決する段階はまだありません。

---

## 取り込み (ingestion)

メモリの入り口は 4 つ — セットアップ後、自動経路はほとんど触りません：

| 方法 | コマンド | タイミング |
| --- | --- | --- |
| **自動（セッション終了時）** | SessionEnd フック（`install.sh` が設定） | すべての Claude Code セッション — `hooks/distill-session.py` がトランスクリプトを蒸留し `remember` します。対になる `UserPromptSubmit` フック（`recall.py`）が関連する過去のメモリを新しいプロンプトへ自動注入します。最大 3 つのスニペットで、それぞれそのノートが決めた claim を同送します（`RECALL_CLAIMS_PER_HIT`）。 |
| **自動（Codex ワーカー）** | ホスト launchd/cron ワーカー（`install.sh` が設定） | Codex には SessionEnd フックがありません。ホストワーカーが 20 分ごとに `~/.codex/sessions/**/*.jsonl` をスキャンし、まだ書き込み中のトランスクリプトと実際の subagent rollout はスキップし、取り込み可能なトランスクリプトを同じ `remember` 経路で保存します。`hermes-agent` が有効なら `codex-memory-ingest-worker` も設定されます。どちらも `make doctor` で確認します。 |
| **過去セッションのバックフィル** | `make collect [N=20]` | インストール直後、空の vault を `~/.claude/projects` の履歴で埋めるとき。新しい順・冪等（セッションごとのマーカーで蒸留済みはスキップ）、1 回に `N` 件だけ処理し CPU を占有しません。 |
| **今すぐ（セッションを終えずに）** | `make distill-now` · `make remember M="…"` | セッションを終了せずに即座に取り込みたいとき。`distill-now` は**現在の**トランスクリプトをキューに入れ、hermes（`boring-agent`）にその場で処理させるため、hermes が起動している必要があります。セッション終了時の通常の取り込みもその後そのまま動作します（初期ノート + 最終ノートの両方ができる場合あり）。`remember` は自分で書いたノートを保存します。 |

### フックを手動で設定

`install.sh` が自動で行います。やり直す場合（または `BORING_WIRE=0` で実行した場合）：

```bash
uv run --locked python agents/shared/agent_wiring.py --install \
  --boring-home ~/oh-my-boring --server-name ohmyboring \
  --server-url http://localhost:7710/mcp
```

このコマンドは Claude フック、Cursor/Codex MCP エントリ、Codex ホストワーカー、そして `hermes-agent` が有効な場合は Hermes cron ワーカーを設定します。Claude だけを手で編集する場合は、`~/.claude/settings.json` に `python3 ~/oh-my-boring/hooks/distill-session.py` を実行する `SessionEnd` フックと、下記の `UserPromptSubmit`・`SessionStart` フックを追加します。

Claude Code のフックが呼ぶもの（`agents/shared/agent_wiring.py` がちょうどこの 4 つを設定します）:

| フックイベント | 呼ぶもの | 内容 |
| --- | --- | --- |
| `SessionStart` | `agents/claude-code/session-start-recall.py` | 開いたプロジェクト（cwd / git remote から推定）の直近コンテキストカードを注入 |
| `UserPromptSubmit` | `hooks/recall.py` | 関連する過去ノートをプロンプトへ注入 |
| `UserPromptSubmit` | `hooks/rules.py` | 自分で決めた常設ルールを、トリガー語が出たときに提示 |
| `SessionEnd` | `hooks/distill-session.py` | トランスクリプトを蒸留し `remember` で保存 |

エージェント自身のメモリフォルダに `.md` を散らす代わりに、`remember` / `recall` で記憶してください。契約・決定・引き継ぎは `remember` で書き、`recall` で読み戻します。セッションがコンテキスト上限に達する前に `remember` で引き継ぎノートを残せば、次のセッションが `SessionStart` または明示的な `recall` で受け取って続けられます。

---

## メモリを見る

ノートはただのマークダウンなので、**`vault/` フォルダを [Obsidian](https://obsidian.md) のvault（保管庫）として開く** だけで、グラフビュー・バックリンク・タグ・全文検索がそのまま使えます。コンパイル済みノートには Obsidian-safe な `tags` と `[[wiki-00000000001]]` の `relates_to` リンクが既に入っているため、グラフビューがメモリのつながりをそのまま描画します（`BORING_VECTOR=on` のとき GraphRAG グラフがこのリンクに投影され最も豊かになります）。専用 UI を作る必要はありません。Obsidian が作る `.obsidian/` ワークスペースフォルダは gitignore されているので、レイアウトはローカルに留まり git に漏れません。

Obsidian はコーパスが何を **持っているか** を見せます。コーパスが実際に何を **しているか** — recall
フックがどのノートをセッションに注入したか、リトリーバがそれを見つけるまでどこまで手を伸ばしたか、
測定ウィンドウが計画どおり進んでいるか — は `make peek` で <http://127.0.0.1:7788> を開きます。
読み取り専用で、ループバックにのみバインドし（変更するフラグはありません）、生成エンドポイントを
一度も呼ばず、company 由来ノートの本文は伏せます。ページで `?` を押すとキーマップ、`stop` で終了です。

`make peek` がコーパスの働きを見せるなら、`make usage` はその費用を見せます。同じローカル transcript
から畳み出したトークン・モデル使用量を、日付別・モデル別・リポジトリ別・レーン別に出します。fan-out は
会話自身の合計に混ぜず独立したレーンとして数え、リトライは一度だけ課金し、worktree は親リポジトリに
畳み込みます。出力して終わります — 画面もネットワークもなく、キャッシュされたインデックスが一つある
ので、再スキャンはツリー全体を舐める代わりに数秒で終わります。

---

## アーキテクチャ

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

- **Read door** — 高速、LLM 不要。`make ask`、`recall.py`、MCP `recall` が `vault/wiki` を直接読みます。
- **Write door** — gated。`distill-session.py` がローカル LLM を呼び出し、ohmyboring の `remember` MCP tool で書き込みます。
- **Duplicate gate** — 重複ノートは通常スキップします。同じセッションまたは強い rollout コピーから、より内容の濃いノートが来た場合は、`remember` が同じ `wiki-00000000001.md` を書き換えて再取り込みします。

**役割分担（エンジン・ツール・エージェント）。** 分担の根拠は `drudge/PHILOSOPHY.md` です。最小の構造で最も多くの誤った状態を防ぎ（Layer 3、54 行）、悪い入力は内側の奥ではなく境界で拒否します（Layer 2、47 行）。
- **エンジン**（`drudge`）— 決定論的で LLM を使わない: ゲート・重複排除・検索・上限と停止はプロンプトではなくコードにあります。
- **ツール**（MCP）— 両者の契約: 25 個のツール（`remember`、`recall` …）がエージェントの呼ぶものです。
- **エージェント** — 判断: 何を書き何を尋ねるかを決めてツールを呼び、渡したものはエンジンが検査します。

### ワークフローグラフ契約

取り込みループには `drudge/src/workflow.rs` に Rust 側のワークフローグラフ契約があり、`drudge/WORKFLOW.md` に文書化されています。セッション検出、蒸留、解像度検証、補強、`remember`、マーカー更新、イベント記録、readiness 投影を、閉じた型の状態グラフとして表します。これは 2 つ目のランタイムオーケストレーターではありません。Python のフック/ワーカーは引き続きホスト I/O を担当し、Rust はノード/エッジ語彙とグラフ形状テストを所有します。

---

## 設定

ポリシーは **`boring.json`**（`make up` が `boring.example.json` から `config/boring.json` を作り、`./boring.json` としてリンク）に記述します：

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

| Key | 用途 |
|---|---|
| `note_lang` | `auto` · `ko` · `en` |
| `llm.provider` | `ollama`（モデル pull）· `lmstudio`（アプリでロード、pull なし）· `openai-compatible`（vLLM / llama.cpp / リモート） |
| `llm.base_url` / `llm.model` | OpenAI-compatible `/v1` エンドポイント + 合成モデル |
| `llm.embed_model` / `llm.embed_dim` | 埋め込みモデル + そのベクトル次元（カーネル唯一のモデル） |
| `llm.bootstrap` | `auto` = ブートストラップが起動/pull 可能 · `manual` = ヘルスチェックのみ（サーバーはユーザー所有） |
| `repos[]` | パス/remote ルール → `origin=personal/company/mirror/community` |
| `code_index.sources[]` | 独立した AST コードコーパスへ明示的に追加するソースルート。現在は Tree-sitter 経由で Rust・Python・shell に対応し、opt-in するまで無効 |
| `agents[]` | エージェントのセッション対話記録・アダプター設定（生のリポジトリ・コードベース取り込み用ではない） |
| `allow_company_origin` | boolean、既定 `false`。`true` = `origin:company` ノート（会社業務のセッション経験）を受け入れ済みコーパスとして扱い、監査の "clean" 表示を反転させない。`false` はレビュー対象としてフラグ。セッション経験のみ対象 — 会社 KB の原本は引き続きポリシー外 |
| `checkout_roots` | git チェックアウトを置くディレクトリの一覧（`~` 展開、深さ ≤ 3）。夜間の衛生チェックが、リモートのリポジトリ名ではなくチェックアウトのフォルダ名で付いたプロジェクトを報告。未設定 = チェックを実行しない（0 ではなく「スキャンなし」と報告） |
| `card.note_links` | 朝のカードでノート id の横に出すリンク（順番どおり）。キーを省くとそのリンクは非表示。`obsidian`（`vault`、任意で `folder`）· `file`（`folder` = ホストの絶対パス、`~` 不可；`editor` は URL スキーム、既定 `vscode`） |
| `embed_model` / `embed_dim`（最上位） | 非推奨の v1 キー（既定 `bge-m3` / `1024`）。`llm.embed_model` / `llm.embed_dim` が未設定のときだけ代替として読む — `llm.*` キーを使ってください |
| `vector.backend` | エンジンのベクトルインデックスのバックエンド。`pgvector`（既定）または `surreal`。`surreal` は `vector.surreal`（`url`、`namespace`、`database`、`user`、`password_env`）の SurrealDB からベクトルを読む（`--profile surreal` で起動、`vector-fill` コマンドで充填）。充填はエンジンを `surreal` で起動する前に行う。それ以降、文書・chunk・claim・エッジは SurrealDB にだけ書かれる。`vector-fill` は先に SurrealDB を空にするため、`pgvector` にないものが SurrealDB にあれば拒否する（`--discard-surreal-writes` でのみ上書き）。`vector-check` と doctor は、エンジンが SurrealDB に書くまでは両者を照合し、その後は SurrealDB 内部の整合を見る。`recurrences` は `pgvector` のまま。`config_get` と起動ログが両方を知らせる。他の値でもエンジンは止まらず `pgvector` で動き、`config_get` と起動ログがそれを知らせる |

コードは `vault/wiki` にコピーしません。`boring.example.json` を参考に source を有効化し、`cargo run --manifest-path drudge/Cargo.toml -- code-sync --repository <id>` で取り込み、`code-status` または MCP の `code_search`、`code_symbol`、`code_index_status` で照会します。Tree-sitter は構文とパースエラーだけを記録し、call・import・reference の対象文字列は semantic resolver を追加するまで未解決のまま保持します。

**LLM バックエンドの切り替え**は config ブロック 1 つで完結します。`make up` は `scripts/llm-providers/<provider>.sh` にディスパッチします。

### ローカル LLM バックエンド

ohmyboring は OpenAI-compatible `/v1` サーバーであればどこにでも接続できます。公式にサポートするバックエンドは **Ollama** と **LM Studio** の 2 つです。

#### Ollama

`boring.example.json` のデフォルトです。`make up` は `scripts/llm-providers/ollama.sh` にディスパッチし、Ollama が実行中か確認し、必要に応じて `llm.model` / `llm.embed_model` を pull します。Docker コンテナ内からホストの Ollama には `host.docker.internal` でアクセスし、デフォルトの `boring.json` もすでにそのように設定されています。

クイック確認/起動:

```bash
make ollama
curl -s http://localhost:11434/api/tags
make verify-llm
```

#### LM Studio

LM Studio には OpenAI-compatible `/v1` サーバー経由で接続します。Docker コンテナがホスト上の LM Studio に戻るため、`boring.json` では `host.docker.internal` を使い、ホスト上の確認やベンチマークだけ `localhost` を使います。

```json
{
  "llm": {
    "provider": "lmstudio",
    "base_url": "http://host.docker.internal:1234/v1",
    "model": "<`/v1/models` が返す正確な chat model id>",
    "embed_model": "<`/v1/models` が返す正確な embedding model id>",
    "embed_dim": 768,
    "api_key_env": "BORING_LLM_API_KEY",
    "bootstrap": "manual"
  }
}
```

LM Studio のローカルサーバーを起動し、chat モデルと embedding モデルを 1 つずつロードしてから、`make up` 前に確認します:

```bash
curl -s http://localhost:1234/v1/models | jq -r '.data[].id'
make verify-llm
make up
make doctor
make readiness
```

モデル id は LM Studio が返す値と完全に一致している必要があります。`make verify-llm` は `/v1/embeddings` も直接呼び、実際のベクトル長が `llm.embed_dim` と一致するか確認します。現在の 1024d リリース経路では、LM Studio が `bge-m3` を提供できる場合だけ vector-ready です。`text-embedding-nomic-embed-text-v1.5` は別の 768d reset/re-index 経路です。全体の手順は [LM Studio ランブック](docs/runbooks/lmstudio.ja.md) を参照してください。

`.env` はシークレット + ランタイムオーバーライド専用になりました：

| Variable | 用途 |
|---|---|
| `BORING_VECTOR` | `on` で pgvector 有効化（オプション） |
| `BORING_LLM_BASE_URL` / `BORING_LLM_MODEL` | `llm.base_url` / `llm.model` のランタイムオーバーライド（オプション）。`drudge` バイナリをホストで直接実行する場合は `BORING_LLM_BASE_URL=http://localhost:11434/v1` を設定 |
| `BORING_LLM_API_KEY` | `llm.api_key_env` がここを指す場合の API キー（認証 provider） |
| `DOCKER_BIN` | GUI/launchd 環境の `PATH` に Docker がない場合に使う任意の Docker CLI パス |
| `BORING_DISTILL_RESOLUTION` | 取り込み解像度の契約: `compact`, `standard`, `evidence`（デフォルト）, `forensic`; 検証失敗時は 1 回だけ補強し、それでも失敗したら `remember` をブロック |
| `DISTILL_CLAMP` | 蒸留モデル呼び出し 1 回に載せる記録の最大文字数（hermes ワーカーが読む）。それより長いセッションはターン境界で分割し、1 つのノートにまとめます。`INGEST_CLAMP`、次に `12000` |
| `BORING_DISTILL_MAX_CHUNKS` | セッションごとに蒸留するチャンク数の上限（`16`）。漏れたチャンクがあるとノートに `조각 n/m 만 증류함` と理由が書かれます |
| `CODEX_DISTILL_CLAMP` | Codex hook が残す最大文字数（先頭と末尾）。`INGEST_CLAMP`、次に `12000` |
| `RECALL_CLAIMS_PER_HIT` | 注入されるスニペットごとに同送する claim の数（`2`）。claim は何を決め、次に何をし、何に噛まれたかです — スニペットがそのノートが何についてかを言うなら、claim はそれが何に落ち着いたかを言います。実際の一週間の注入で実測: 1 個ならヒットあたり 59 文字、2 個なら 102 文字で、スニペット三つが既に使う 840 文字の隣です。ヒットの 54.4% が二つ目の claim を持ちます。`0` で同送を止めます |
| `RECALL_RELEVANCE_MAX_DIST` | 取得した hit が主題からどれだけ外れているかを*測る*ための cosine 距離の上限（`0.514`）。この値で破棄することはありません — スカラー 1 つでは 2 つのクラスを分離できません（`data/eval` のバンドが重なり、`0.514` はライブ注入 23 件のうち 47.8% を捨てる値でした）。よって支払う代わりに報告だけします。`vector_cosine` のみを比較し、`text_rank` の hit や距離を持たない hit はこの値で判定しません |
| `BORING_EVENT_LOG` | ローカル NDJSON fallback スプール。デフォルトは `~/.cache/oh-my-boring/events.ndjson` |
| `BORING_EVENT_SINK` | イベント sink モード: `db`(デフォルト)、`spool`、`both`。`db` はエンジン DB に先に書き、失敗時だけスプールします |
| `BORING_EVENT_SPOOL` | fallback スプールポリシー: `on_failure`(DB 利用時のデフォルト)、`always`、`off` |
| `BORING_EVENT_SINK_URL` | 任意の DB イベント endpoint。デフォルトはドアの `/events`(`$BORING_DOOR_URL/events`) |
| `BORING_EVENT_DB_MIRROR` | legacy 互換 alias。`0`/`false`/`off` は `BORING_EVENT_SINK=spool`、`1`/`true`/`on` は `both` |
| `BORING_EVENT_RECENT_HOURS` | `make readiness` が見る最近イベントの範囲。デフォルトは `24` |
| `BORING_READINESS_NOTE_MAX_HOURS` | ブリーフィング readiness が許容する最新ノート freshness 範囲。デフォルトは `48` |
| `BORING_READINESS_PENDING_TTL` | readiness で stale `.pending` とみなす閾値。`INGEST_PENDING_TTL`、次に `1800` 秒へフォールバック |
| `BORING_READINESS_RETRY_TTL` | readiness で stale `.retry` とみなす閾値。`INGEST_RETRY_TTL`、次に pending 閾値へフォールバック |
| `BORING_OWNER_TOKEN` | オーナー呼び出し(`supersedes` 訂正・カード判定ボタン)に必要な共有シークレット。エンジン・ドア・カードが同じ値を見る必要があり、compose が両コンテナに渡す。未設定 = 誰もオーナーとして書けない |
| `BORING_DOOR_URL` | 朝カード・Claude Code SessionStart フック・イベントシンク・ブリーフィングがドアを探す URL。カードは必須で、なければ起動拒否(exit 2)。フック・イベントシンク・ブリーフィングは `http://localhost:7710`（コンテナ内では `http://boring-door:7710`）にフォールバックする |
| `SLACK_APP_TOKEN` / `SLACK_BOT_TOKEN` | オプションの Slack 秘書（`make secretary`）。ボットトークンには `message.channels` スコープが必要 — スレッド返信が訂正を記憶に届ける経路 |

構造化イベントは distill、collector/worker、`doctor`/`readiness`、`guard`、`eval` から記録されます。memory-ingest イベントには Rust ワークフローグラフ契約に沿った `workflow=memory_ingest`、`workflow_node`、`workflow_outcome` フィールドが付きます。イベントはまず OpenTelemetry 形式のログレコードとしてローカルエンジン DB に保存されます。NDJSON ファイルはエンジン停止時の fallback スプールで、`BORING_EVENT_SINK=spool` または `both` を選んだ場合だけ意図的にファイル中心/同時記録になります。DB view は HTTP `/events`（`/otel-events` alias も同じ）または MCP `events`、`make events` は DB を先に読み、失敗時はファイルスプールを読みます。

> **埋め込みモデルを変えると、すべて再埋め込みが必要です。** 合成モデル（`llm.model`）は自由に差し替えられますが、`llm.embed_model` を変えると保存済みのベクトルがすべて古くなります。次元が同じでもこの手順に従ってください — システムは同じ次元のモデル交換を止めません。（Gemini ドキュメント、Gemini モデル間の交換の場合: "you must re-embed all of your existing data"。）
> 1. `make backup-db`（戻すとき: `make restore-db FILE=…` で旧モデルの状態をまるごと復元します）。
> 2. `boring.json` の `llm.embed_model` と `llm.embed_dim` を変更します。
> 3. `make reset` → `make up`（vault から再 ingest）→ `make verify-llm`。
>
> **失われるもの:** クエリログ（`query_log`）、回答ラベル（`recall_label`）、イベント（`event_log`）、オーナーが判定したエッジ（`edge` の `judge='owner'`）、実行中に変更された claim カラム。これらは手順 1 のバックアップファイルにだけ残ります。よくある次元: `bge-m3` = 1024 · OpenAI `text-embedding-3-small` = 1536 · `nomic-embed-text` = 768。

### ローカルモデルの選択

ohmyboring はローカルモデルを 2 つ動かします: 蒸留/ask 用の **synthesis モデル** と、ベクトル検索用の
**embedding モデル** です。synthesis モデルは自由に差し替えられます。embedding モデルも差し替えられますが、
すべての再埋め込みが必要です: `make backup-db`、`llm.embed_model` + `llm.embed_dim` の変更、`make reset` → `make up` → `make verify-llm`（失われるものは上の警告を参照）。

以下は MacBook の RAM 別・同スケール対応表です。片方のファミリーに実用的なモデルがない段は空欄です。

| MacBook RAM | gemma4 (Google) | qwen3 (Alibaba) | 備考 |
|------------:|-----------------|-----------------|-------|
| 8 GB | — | `qwen3:4b` | Gemma4 に実用的な 8 GB 版はありません。 |
| 16 GB | `gemma4:12b` | `qwen3:14b` | 最も近い同スケールの dense ペア (12B 対 14B)。 |
| 24 GB | `gemma4:26b-a4b` | `qwen3:30b-a3b` | 同スケールの MoE ペア。 |
| 32 GB | `gemma4:31b` | `qwen3:32b` | dense フラッグシップのペア。 |
| 48 GB | `gemma4:31b` | `qwen3:32b` | 同じモデルで、コンテキストやアプリ用の余裕あり。 |
| 64 GB+ | — | — | 実用的な新しいローカルペアなし。`qwen3:235b-a22b` は約 142 GB のディスクが必要。 |

ベンチマークコマンド:

```bash
# RAM 段別の LLM 蒸留ベンチマーク
make bench-llm                  # 既定は 16 GB 段
make bench-llm-tier TIER=32gb

# Embedding モデルのベンチマーク (dim / レイテンシ / sanity)
make bench-embed
```

計測環境は MacBook Pro (M5 Pro, RAM 48 GB) + ローカル Ollama。16 GB 段のペア (`gemma4:12b` 対
`qwen3:14b`) は、有効な JSON・目標言語のタイトル・2 つ以上の本文セクション・きれいな本文を韓国語と
英語で 100% 達成します。日本語では `qwen3:14b` が時々韓国語のタイトルに戻り (3 サンプルで日本語
タイトル率 67%)、`gemma4:12b` と `qwen3:8b` は 100% を保ちます。平均レイテンシは `gemma4:12b` が
約 13–16 秒、`qwen3:14b` が約 12–18 秒、`qwen3:8b` が約 6–8 秒。`bge-m3` の embedding は 1 テキスト
あたり平均 **0.105 秒**で、コサインの sanity check を通過しました。

言語別の表・タグサイズ・方法論・LM Studio に関する注記は
[`docs/reports/llm-pair-matrix.md`](docs/reports/llm-pair-matrix.md) を参照してください。

### ネーミング階層

階層ごとに名前は 1 つ — `ohmyzsh` ↔ `~/.oh-my-zsh` パターン。対象ではなく階層が変わります：

| 階層 | 名前 | 登場箇所 |
|---|---|---|
| ブランド / repo / MCP サーバー | `ohmyboring` | repo URL, `.mcp.json`, `--server-name` |
| インストールディレクトリ / compose プロジェクト | `~/oh-my-boring` | clone パス, `BORING_HOME`, compose プロジェクト名 |
| エンジンパッケージ / バイナリ | `drudge` | `Cargo.toml`, ソース, `drudge` CLI |
| コンテナ | `boring-*` | `boring-drudge` · `boring-postgres` · `boring-agent` |
| 環境変数 prefix | `BORING_*` | `BORING_VECTOR` · `BORING_URL` · `BORING_LLM_*` · `BORING_VAULT_DIR` · `BORING_HOME` |

---

## コマンド

| Command | 説明 |
|---|---|
| `make up` | ohmyboring エンジン起動（hermes-agent イメージがある場合のみ一緒に起動） |
| `make ollama` | Ollama 実行確認（必要ならバックグラウンド起動） |
| `make verify-llm` | provider 到達性、ロード済みモデル id、実際の embedding 次元を確認 |
| `make doctor` | スタック、フック、最終取り込み、Codex ワーカー/キュー状態を診断 |
| `make readiness` | ブリーフィング前の strict ゲート。モデル/埋め込み、hook、container、worker、stale marker、freshness finding があれば失敗 |
| `make self-verify-check` | ライブ自己検証サマリーを現在の段階契約で評価 |
| `make ask Q="..."` | recall + 要約を一度に実行 |
| `make sync` | vault の再取り込み |
| `make vault-cleanup-check` | ノートを書き換えずに vault cleanup 契約を検証 |
| `make vault-cleanup-fix` | `vault/wiki` をバックアップし、安全な steward 修正を適用して再検証 |
| `make remember M="text"` | 1 行ノートを書き込み |
| `make collect [N=1]` | 過去 Claude Code セッションの lazy バックフィル |
| `make hermes-build` | オプション hermes-agent イメージの clone/build |
| `make smoke` | end-to-end smoke test |
| `make logs` | エンジンログ |
| `make events [N=20]` | エンジン DB の最近のワークフローイベントを表示。失敗時はローカルスプールに fallback |
| `make guard` | fmt + clippy + test + Python py-compile・ユニットテスト + シェルガードテスト + vault data-steward dry-run |
| `make quality` | リリース受け入れ drift ゲート |
| `make down` | コンテナ停止 |

---

## 使用例

### サポートされているエージェントをすべてバックフィル

```bash
# Claude Code（デフォルトの make collect）
make collect N=20

# GitHub Codex（通常は Hermes ワーカーが処理）
make doctor
COLLECT_LIMIT=20 uv run --locked python agents/codex/collect-sessions.py
```

### 日次/週次の消費

```bash
# セッション開始用の構造化コンテキストカード（BORING_VECTOR=off でも動作）
curl -s -X POST http://localhost:7710/context \
  -H 'content-type: application/json' \
  -d '{"project":"omb","max_items":5}' | jq .

# 週次ブリーフィング（BORING_VECTOR=on が必要）
curl -s -X POST http://localhost:7710/weekly \
  -H 'content-type: application/json' \
  -d '{"project":"omb"}' | jq .

# Slack に送られる朝のブリーフィング本文をプレビュー
uv run --locked python agents/hermes/briefing.py

# Stalled register — 7日以上動いていない項目（BORING_VECTOR=on が必要）
curl -s -X POST http://localhost:7710/stalled \
  -H 'content-type: application/json' \
  -d '{"project":"omb","older_than_days":7}' | jq .
```

Hermes cron はブリーフィングスクリプトの stdout を Slack `mrkdwn` テキストとして送信します。`make eval` の fixture ノートはゲート実行中は検索に使われますが、終了後に prune され、recency/claim ブリーフィング surface からも除外されるため、日次/週次ブリーフィングには混ざりません。

記録の残し方の案内 (ブロックではなく推奨です):

- 契約・引き継ぎ・判定などの記録は、ローカルの `.md` ファイルではなく `remember` で残します。
- 新しい版は `supersedes` で前の版を指します。
- `remember` がタイムアウトしたように見えたら、書き直す前にボールトでタイトルから保存済みかを確認します: `rg -l --no-ignore '<タイトルの一部>' vault/wiki`。

### PII / 機密データゲート

ポリシーは `vault/rules/pii.yaml` にあり、オプションの gitignored `vault/rules/pii.local.yaml` でオーバーレイできます:

```yaml
# vault/rules/pii.local.yaml — 社内固有の形状、コミット禁止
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

既定のポリシーは `vault/rules/pii.yaml`（住民番号など）として同梱され、`pii.local.yaml` がその上にマージされます。ルールに `action` がなく `default_action` も省略した場合は `flag` になります。

`block` ルールは `remember` 時にノートを拒否、`redact` ルールは保存前にマスク、`flag` ルールはノートを保存しつつ `pii-flag` タグを付けます。特定の行だけ flag ルールを通したい場合は、その行に免除マーカーを追加してください:

```markdown
Jira チケット PROJ-1234 <!-- pii-allow: internal-ticket --> は公開情報です。
```

**シークレットのマスク（ユーザー設定なし）。** PII ルールとは別に、`remember` はノートのタイトルと本文にある既知の認証情報の形を `‹REDACTED›` に置き換え、クエリログにも同じマスクをかけます。対象は Slack トークン、`sk-` / `sk-ant-` API キー、AWS `AKIA…` キー、GitHub トークン、Google `AIza…` キー、JWT、`-----BEGIN … PRIVATE KEY-----` ヘッダー、値が 12 文字以上の `api_key` / `secret` / `token` / `password` / `bearer` の代入です。このリストは設定ではなくコード内の定数（`drudge/src/redact.rs`）で、オフにしたり拡張したりする設定キーやファイルはありません。マスク範囲を変えるには `redact.rs` を直して再ビルドしてください。独自の形には上の PII ルールを使います。

**会社情報の切り分け。** `allow_company_origin`（gitignore された `boring.json`、既定 `false`）は、監査が `origin:company` ノート（会社業務のセッション経験）をどう扱うかを決めます。`false`: レビュー対象としてフラグされ、監査の "clean" 表示が反転します。`true`: 受け入れ済みコーパスとして扱い、表示は維持されます。`false`（既定）のときは `decisions`・`risks`・`next_actions`・`stalled` レジスタからも `company` ノートを除きます。書き込みは止めません。どのノートが `company` になるかは、設定表の `repos[]` ルールが決めます。

### MCP tool 呼び出し例（raw JSON-RPC）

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

## エージェントアダプター

`agents/` は外部エージントを ohmyboring エンジンに接続する **ホスト側アダプター** です。すべてのアダプターは同じ MCP/HTTP インターフェースを通じて ohmyboring と通信し、いずれも必須ではありません。

旧 `hooks/` パスは backward-compatible な symlink セットとして残っているため、既存の Claude Code `settings.json` エントリや cron job は壊れません。

| アダプター | パス | 消費主体 | エントリポイント | 役割 |
|---|---|---|---|---|
| Claude Code | `agents/claude-code/distill-session.py` | `SessionEnd` / `Stop` hook | セッションを要約し `remember` を呼び出す |
| Claude Code | `agents/claude-code/session-start-recall.py` | `SessionStart` hook | 最初のターンの前に構造化 context（`/context`）を読み込む |
| Claude Code | `agents/claude-code/recall.py` | `UserPromptSubmit` hook | 関連 snippet を取得しプロンプト context に注入 |
| Cursor | `agents/cursor/README.md` | MCP only | `~/.cursor/mcp.json` | `ohmyboring` を MCP サーバーとして公開 |
| Codex | `agents/codex/README.md` | MCP + ホストワーカーのバックフィル | `~/.codex/mcp.json` / launchd または cron / `collect-sessions.py` | `ohmyboring` を MCP サーバーとして公開し、取り込み可能な Codex セッションをバックフィル。設定済みワーカーは安定した rollout トランスクリプトを取り込み、実際の subagent はスキップ |
| hermes-agent | `agents/hermes/` | `hermes cron --script` + MCP | 設定駆動の cron（`briefing`、`morning-card`、`weekly-card`）+ 直列のバックフィルワーカー（`ingest-worker.py`、Codex コレクター）。カード job は `drudge card run` でカードを実行します（配信は `local` — ツールが Slack に直接投稿）。カードのスケジュールは hermes cron が持ちます（launchd の `com.ohmyboring.morning-card` job は 2026-09-28 に削除） |
| scheduler | `agents/schedulers/collect-sessions.py` | cron / launchd / 手動 | 古い Claude Code セッションの lazy バックフィル |
| shared | `src/ohmyboring/config.py` | アダプター import | `boring.json` ポリシーローダー |
| shared | `agents/shared/agent_wiring.py` | `install.sh` | 有効なエージェントの hook/MCP 設定を idempotent に構成 |

### 消費エンドポイント

メモリは HTTP エンドポイントまたは MCP サーバー(`http://localhost:7710/mcp`)から利用できます:

| エンドポイント / MCP tool | 用途 | ベクトルバックエンド |
|---|---|---|
| `POST /context` / `context` | 構造化された context カード: decisions, risks, facts, glossary | 不要 |
| `POST /next_actions` / `next_actions` | 次アクション台帳: 明示された次の一手 + 有効な blocker | 必要 |
| `POST /stalled` / `stalled` | 停滞台帳: 古い次の一手と blocker | 必要 |
| `POST /recurrences` / `recurrences` | 再発台帳: 過去の失敗を繰り返す最近の risk/blocked claim | 必要 |
| `POST /status` / `project_status` | プロジェクトの 30 日分のノートと近い現行 claim — 要約ではなく素材 | 必要 |
| `POST /weekly` / `weekly_brief` | プロジェクト横断の直近 7 日 | 必要 |
| `POST /decisions` / `decisions` | プロジェクトの decision claim | 必要 |
| `POST /risks` / `risks` | プロジェクトの risk/assumption/blocked claim | 必要 |
| `POST /ask` / `ask` | メモリから直接答える質問 | 不要 |
| `POST /search` / `recall` | 生のメモリ抜粋。各 hit は、配信経路に比較可能な数値がある場合に `dist` と `dist_kind`(`vector_cosine` または `text_rank`)を伴います。wiki-recall フォールバックでは、比較できない第三の尺度のスコアを報告する代わりに両方を省きます | 不要。セマンティック検索は有効時にベクトルを使用 |
| `/remember` / `remember` | 整えたノートを保存 | — |
| `POST /gap` / `gap` | 欠落を記録 — `session_id`、`query`、`kind`(`missing`・`stale`・`broken`)、`handed`(ノートの source_path、`stale` は必須)。記録のみで判断しません。`DOOR_LINK_WRITER=engine`（compose の既定）ならエンジンが、`python` ならドアが答えます | 不要 |

ドア（`127.0.0.1:7710`）はエンジンのルート表を中継し（起動時に契約スナップショットから読んでエンジンに従う）、一部のルートは `docker-compose.yml` の `DOOR_*` スイッチ（11 個）に応じて自ら答える（`engine` はルートをエンジンに渡してドアはプロキシ、`python` はドアが答える）。`DOOR_LINK_WRITER=engine` なら `GET`/`POST /repairs/split-subjects` と `POST /gap` はエンジンが答え、ドアは POST split の row 検証・再読み込み・カード行の後始末だけを担う。`DOOR_MEMORY_READER` は `GET /approved`・`/claim-source`・`/claim-sources`・`/rules` を、`DOOR_SEARCH_READER` は `/projects` と `/search` を振り分ける。`GET /projects?active_days=` はドア自身の DB ベースの変種である。本番では 11 個のスイッチがすべて `engine` である。ドアに `/run/*` ルートはない — カードプログラムは hermes cron が直接実行する。未登録のパスは 404 — 万能プロキシではない。

### トークン予算

自動検索はエージェントの context window を爆発させる可能性があるため、検索面は予算を意識しています。

- MCP `recall` は `max_tokens`、`max_results` を受け取ります。
- HTTP `/search` は `max_tokens`、`max_results` を受け取ります。
- `recall.py` は `RECALL_MAX_TOKENS` / `RECALL_MAX_RESULTS` で注入 context を制限します。
- `recall.py` は各 hit を `RECALL_RELEVANCE_MAX_DIST` で採点し、**フィルタが捨てていたもの**を stderr に
  記録します。実際に捨てる経路はなく、有効化スイッチも存在しません（理由は変数表を参照）。再導入は
  両面 predicate が `data/eval` を通過した場合のみです（false_drop 0/22、false_pass 2/6 以下、その値を
  調整したコミットとは別のコミットで）。
- `/search` の各 hit は、比較可能な値がある場合に `dist` と `dist_kind`（`vector_cosine` または
  `text_rank`）を返します。wiki-recall フォールバック経路は、比較できない 3 つ目の尺度をスコアとして
  出す代わりに、両フィールドを省略します。
- `ask`/`brief` 合成は取得した context を固定文字数上限以下に保ちます。

### その他のエージェント

MCP に対応したエージェントならどれも ohmyboring を利用できます。この repo は Claude Code、Cursor、Windsurf、Claude Desktop がすべて読み込む標準の **`.mcp.json`**（root key `mcpServers`）を同梱しています:

```json
{ "mcpServers": { "ohmyboring": { "type": "http", "url": "http://localhost:7710/mcp" } } }
```

`install.sh` が自動で配線するもの:
- Claude Code フック → `~/.claude/settings.json`
- `boring.json` で Cursor・Codex が有効な場合、Cursor の `~/.cursor/mcp.json` と Codex の `~/.codex/mcp.json`

その他のエージェントは、ルートの `.mcp.json` を適切な場所へコピーするか（例: Claude Desktop は `~/.claude/mcp.json`）、エージェントの CLI で HTTP MCP サーバーを追加してください。

（VS Code Copilot は root key `servers` を使う `.vscode/mcp.json` を使用します。CLI 代替: `claude mcp add --transport http --scope project ohmyboring http://localhost:7710/mcp`。compose の sibling コンテナは `http://boring-door:7710/mcp` でアクセスします。）

利用可能な tools（27個）: `recall` · `neighbors` · `claims` · `entity`（記憶検索）· `code_search` · `code_symbol` · `code_index_status`（独立した AST コードコーパス）· `ask` · `brief` · `weekly_brief`（生成 — LLM 実行）· `decisions` · `risks` · `next_actions` · `stalled` · `recurrences` · `project_status`（レジスタ — 行・素材を返す、LLM なし）· `context` · `corpus_status` · `events` · `config_get`（構造化 / introspection）· `remember` · `forget` · `classify_repo` · `sync`（書き込み / メンテナンス）· `verdict`（渡されたノートへの判定）· `gap`（記憶が答えられなかった質問の報告）· `slice_history`（スライスキー 1 つの run 履歴）。

デフォルトの wiki-first モード（`BORING_VECTOR=off`）では、recency/vector 順序、グラフ、ローカルイベント DB に依存する tool が pgvector バックエンドを必要とし、`BORING_VECTOR=on` を設定するまで JSON-RPC `-32603` を返します: `neighbors`、`entity`、`claims`、`corpus_status`、`events`、`brief`、`weekly_brief`、`project_status`、`decisions`、`risks`、`next_actions`、`stalled`、`recurrences`、`verdict`、`gap`、`slice_history`。`recall` と `ask` は `vault/wiki` を直接読み、`context` は呼び出し可能ですが store がない場合は空の claim card を返します。`remember`、`forget`、`sync`、`config_get`、`classify_repo`、`code_search`、`code_symbol`、`code_index_status` は vector モードを必要としません。3 つのコード tool には有効な `code_index` source と事前の `code-sync` が必要です。

- `next_actions` *(`BORING_VECTOR=on` が必要)* — 次のアクション レジスタ: 最近の `next` claim とアクティブな `blocked` claim を短い ToDo/ブロッカー リストにまとめます。プロジェクト フィルタは optional。
- `stalled` *(`BORING_VECTOR=on` が必要)* — 停滞レジスタ: `older_than_days`（デフォルト 7）より古い `next`、`blocked` claim を表示します。
- `recurrences` *(`BORING_VECTOR=on` が必要)* — 再発レジスタ: 3 日以上前の別ノートの古い claim と値がコサイン距離 0.2 以内の最近の `risk`/`blocked` claim を組み合わせて表示します（「また起きた」）。predicate がラベルだけの行は `label_only: true` で返します。
- `decisions` *(`BORING_VECTOR=on` が必要)* — 決定レジスタ: 最近の `decision` claim。
- `risks` *(`BORING_VECTOR=on` が必要)* — リスクレジスタ: 最近の `risk`・`assumption`・`blocked` claim。
- `entity` *(`BORING_VECTOR=on` が必要)* — 概念の検索。LLM なし、pgvector でも Surreal でも同じ答え。`name` → `concept:<slug>` ノードの `note_count`・`recent_notes`・`co_occurring`（未知の名前は `found:false` と近い名前最大 5 件）。`source_path` → 埋め込みコサインで順位付けした候補概念を最大 10 件（`score` 付き）。選ぶのは呼び出し側。
- `neighbors` *(`BORING_VECTOR=on` が必要)* — トピックからのグラフ走査: クエリが番号（`wiki-NNNN`）で名指ししたノートから始め（埋め込みなし）、なければクエリを埋め込み最も近いノート 1 件を取って、`{hit, graph_neighbors, semantic_neighbors, linked, linked_total, linked_truncated, named_not_found}` JSON を返します。`linked` はそのノートが名指ししたノート・そのノートを名指ししたノート・置き換えた／置き換えられたノートの一覧（`{path, title, relation: mentions|supersedes, direction: out|in, kind, decision, handoff}`、最大 40 件）、`linked_total` は全件数、`linked_truncated` は切り詰めの有無です。`named_not_found` はクエリが名指しした `wiki-NNNN` のうち保存済みのノートがない番号の一覧（なければ `[]`）で、ない番号が別のノートの答えにこっそり置き換わることはありません。その場合 `hit` はノートのある最初の番号のノート、なければ最も近いノートです。`hit` は出発ノートのパス、`graph_neighbors` はその project/topic ラベル、`semantic_neighbors` は共有する tool/concept ラベルで、いずれもノートパスではなくフラットな文字列です。
- `claims` *(`BORING_VECTOR=on` が必要)* — クエリ近傍の現在（未置換）の `{subject, predicate, value}` 決定の top-k。
- `corpus_status` *(`BORING_VECTOR=on` が必要)* — KB ヘルスのスナップショット（ファイル/チャンク数、origin/kind/project 別、汚染度、graph/semantic のノード+エッジ）。
- `events` *(`BORING_VECTOR=on` が必要)* — DB に OpenTelemetry 形式で保存された最近の workflow/adapter イベントを返します。component、event、status、run_id、workflow、since_hours でフィルタできます。
- `ask` / `brief` / `weekly_brief` — LLM を実行する tool。`ask` は出典を引用して答え wiki-first モードでも動作し、ブリーフィング二つは `BORING_VECTOR=on` が必要です。
- `project_status` *(`BORING_VECTOR=on` が必要)* — プロジェクトの直近 30 日のノートと最も近い現行 claim を編集せずに並べます。要約ではなく素材で、要約は呼び出し側が行います。エンジンの LLM 要約に戻すには `DOOR_REGISTER_READER=engine`。
- `decisions` / `risks` / `next_actions` / `stalled` / `recurrences` — レジスタ。claim の行をそのまま返し、経路に LLM がありません: 同じ問いに同じ答えで、散文を生成していた頃の 119.6 秒に対し 0.02 秒と実測されました。`BORING_VECTOR=on` が必要で、結果が切られた場合は応答がそう述べます（`limit_applied`）。
- `forget` — 移行期間中は閉じられています — 全コールが拒否され、何も削除されません。ノートの訂正は `remember` + `supersedes` で行います。
  同期の prune と `scripts/dedup-wiki.py --apply` も止まっています。

構造化 tool（`neighbors`、`claims`、`corpus_status`、`events`、`config_get`、`code_search`、`code_symbol`、`code_index_status`、`ask`、`brief`、`weekly_brief`、`project_status`、`decisions`、`risks`、`next_actions`、`stalled`、`recurrences`、`context`）はテキストブロックと共にネイティブの `structuredContent`（JSON）を返し、プローズ/ack tool（`recall`、`remember`、`forget`、`sync`、`classify_repo`）はテキストを返します。

MCP 呼び出し例（HTTP 上の raw JSON-RPC）:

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

### オプション: hermes-agent

[hermes-agent](https://hermes-agent.org) はサードパーティの自律 supervisor です。Slack、オーケストレーション、cron ベースのバックフィルを ohmyboring の MCP バックエンド経由で動かせます。イメージを別途ビルドすれば `make up` が自動的に検出します。

`boring.json` で hermes-agent を有効にすると、`make up` が自動で配線します:

- `~/.hermes/config.yaml` に `mcp_servers.ohmyboring` を追加
- 正本の `~/.hermes/scripts/briefing.py` をインストール（ドアへは `door_url()`、つまり `BORING_DOOR_URL` で到達）
- `make smoke` で接続を検証

`boring.json` で有効にします:

```json
{
  "id": "hermes-agent",
  "enabled": true,
  "adapter": "cron"
}
```

`~/.hermes/config.yaml` や `~/.hermes/scripts/briefing.py` を自分で変更している場合は先にバックアップしてください。`make up` は上書きの前に `.omb-bak` のコピーを残します。

---

## デプロイ

| Mode | 方法 |
|---|---|
| **Docker**（デフォルト） | `make up` |
| **Native** | `cd drudge && BORING_VAULT_DIR="$PWD/../vault" BORING_HTTP_ADDR=127.0.0.1:7700 cargo run --release -- serve` |

> Native `serve` は `BORING_VAULT_DIR` が必要です — 設定しないと `remember` が `BORING_VAULT_DIR not set` で失敗します。またデフォルトで `0.0.0.0:7700` にバインドするため、loopback のみに限定するには `BORING_HTTP_ADDR=127.0.0.1:7700` を設定してください。

---

## 開発 · ガードレール

- SSOT ドキュメント: `drudge/{PHILOSOPHY,RUST-STYLE,ENFORCEMENT}.md`
- `make guard` = `rustfmt --check` + `clippy -D warnings` + `cargo test` + Python py-compile・ユニットテスト + シェルガードテスト + vault data-steward dry-run
- `make quality` = MCP tool、vector モード文書、削除済み危険 surface のリリース受け入れ drift ゲート
- CI: `rust-gate` (includes `quality_gate`; unit targets and the Python DB suites against a Postgres service) · `db-gate` (the drudge `tests/` DB suites, run in parallel with `rust-gate`) · `gitleaks` · `cargo-deny` (bans · licenses · sources) · `trivy` · `compose-config` · `docker-build` (builds the image once; `eval-gate` loads it) · `release-build` · `eval-gate`
- Scheduled (not on PRs): `deny-advisories` (cargo-deny advisories, daily) · `db-tests` (the `#[ignore]` pg+surreal suites, daily)
- `unsafe_code = "forbid"`

---

## トラブルシューティング

| 症状 | 解決 |
|---|---|
| `make up` 失敗 | Ollama を確認: `curl -sf http://127.0.0.1:11434/api/tags` |
| LM Studio 選択後に `make up` 失敗 | LM Studio ローカルサーバーを起動し、`boring.json` の chat/embedding モデル id を正確にロードしてから `make verify-llm` を実行 |
| `embedding dim mismatch` エラー | `/v1/embeddings` の実際の出力長が `boring.json` の `llm.embed_dim` と一致していません。モデルを変えるなら `make backup-db` の後、`boring.json` の `llm.embed_model` + `llm.embed_dim` を変更し、`make reset` → `make up` → `make verify-llm` を実行してください |
| ポート競合 | `lsof -i :7700 -i :5432 -i :11434` |
| 2 回目の `make up` / 再クローン失敗 | まず `make down` を実行してください — コンテナ名が固定で `127.0.0.1:7700` / `:5432` にバインドするため、2 つ目のスタックが実行中のスタックと競合します |
| agent が起動しない | `BORING_CORE_ONLY=1 make up` で core-only 実行。hermes イメージは別途ビルドが必要 |
| Linux: コンテナがホストの Ollama に到達できない | Linux では Ollama がデフォルトで `127.0.0.1` にバインドするため、`host.docker.internal` が解決できてもコンテナは閉じたポートに当たります。Ollama を全インターフェースにバインドし（`OLLAMA_HOST=0.0.0.0:11434` の後に再起動）、かつ/または ホストのファイアウォールで docker ブリッジを許可してください |
| 正常か？ / 最後の distill は通ったか？ | `make doctor` — ヘルス + 最終取り込み + Codex ワーカー/キューの簡易チェック |
| 明日の朝ブリーフィングを信頼できる？ | `make readiness` — strict ゲート。フック/モデル/コンテナ/取り込み finding がすべて通る必要があります |
| `make readiness` が stale marker を報告する | `~/.cache/boring-distill` を確認してください。古い `.pending`、`.retry`、`.dead` marker は自律取り込みが止まった、または調整が必要という意味です。予約ブリーフィングを信頼する前に処理してください |
| `make readiness` が最新ノート stale を報告する | ブリーフィング出力に頼る前に取り込みを実行または確認してください。`BORING_READINESS_NOTE_MAX_HOURS` はブリーフィング window を意図的に長くする場合だけ広げます |
| 直近で何が失敗した？ | `make events` — raw transcript なしで最近の DB ワークフロータイムラインを確認 |

---

## Ollama を常時起動しておく

`make up` は Ollama が起動していない場合は起動しますが、後から停止すると次のセッション取り込みが失敗します。

- 確認/起動: `make ollama`
- 再起動後も維持 (macOS):
  ```bash
  brew services start ollama
  ```
- または永続ターミナルで: `ollama serve`

## 定期的な sync

エンジンは 4 時間ごとに deterministic sync をスケジュールしますが、`vault/wiki/` を手動で編集したり、vector/graph データをより頻繁に最新化したい場合は:

```bash
make sync
```

自動 sync には cron を追加:

```bash
# 毎時
0 * * * * cd ~/oh-my-boring && make sync >/tmp/omb-sync.log 2>&1
```

---

## ディレクトリ

```text
oh-my-boring/
├─ drudge/                  # Rust エンジン
├─ src/ohmyboring/          # Python パッケージ (エンジン移植、ドアのロジック)
├─ integrations/            # LangChain · LangGraph · Deep Agents パッケージ
├─ agents/                  # ホスト側エージェントアダプター
│  ├─ claude-code/          # Claude Code hooks
│  ├─ codex/                # Codex アダプター
│  ├─ cursor/               # Cursor アダプター
│  ├─ door/                 # ドア (:7710)
│  ├─ hermes/               # hermes-agent cron + カード入口（run-*.sh）
│  ├─ memory/               # Deep Agents メモリストア
│  ├─ schedulers/           # cron/launchd バックフィル
│  ├─ shared/               # ポリシー/設定ライブラリ
│  └─ slack/                # カードプログラム
├─ hooks/                   # backward-compatible symlink → agents/
├─ scripts/                 # guard.sh · smoke.sh · doctor.sh · …
├─ docs/                    # PRD · RUNBOOK · reports
├─ config/                  # (空、.gitkeep)
├─ vault/                   # raw → wiki メモリ
├─ data/                    # Postgres データ (gitignored)
├─ docker-compose.yml
├─ start.sh
├─ config/boring.json       # ポリシー (make up 時に生成)
├─ boring.json              # config/boring.json へのリンク
└─ Makefile
```

> **vault/wiki ID について:** `wiki-0000.md` は repo に含まれるサンプルノートで、ID が 4 桁の唯一のノートです。個人ノートは 11 桁の ID で `wiki-00000000001.md` から始まり gitignore されているため、private な内容が git に混ざることはありません。
>
> **プラットフォームについて:** macOS と Linux でテストされています。`hooks/` が backward-compatible な symlink を使用しているため、Windows はまだ公式にサポートされていません。
