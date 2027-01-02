# 知識グラフ構築パイプラインとAPI部品

この文書は、`core` が原文から知識グラフと Vector を構築するための LLM 3 段階（`plan`・`contents`・`entity`）の入出力・検証・保存・リース／バッチ状態、Vector 処理と候補組生成、HTTP API クライアント部品（`Generator`・`BatchGenerator`・`Embedder`）、および呼び出し側（Worker）のバッチ再開・プロンプト／モデル変更手順を説明します。LLM 連携・プロンプト・Vector・API クライアント・Worker 実行ループを開発・運用する人向けの正本です。

- **関連文書**: データモデル・ライフサイクル・全体責務境界は [アーキテクチャとデータモデル](architecture.md)、検索と会話一覧（`list_conversations`）は [検索・読取り設計](search.md)、SQLite 物理設計は [DBの設計](database.md)、実 LLM 評価手順とモデル固定設定の根拠は [LLM 評価とモデル設定](../evaluation/llm-evaluation.md)（76 項目一覧は [プロンプトのテスト項目一覧](../evaluation/prompt-tests.md)）、Entity 下限の参考値は [検索・Embedding 評価ガイド](../evaluation/search-and-embedding.md#entity-候補下限のモデル別参考値) を参照してください。

## 目次

- [パイプラインの全体像と3段階一覧](#パイプラインの全体像と3段階一覧)
- [LLM実行基盤（リース・状態・失敗・使用量）](#llm実行基盤リース状態失敗使用量)
  - [呼出しの流れ](#呼出しの流れ)
  - [途中の状態と印](#途中の状態と印)
  - [準備の札と指紋](#準備の札と指紋)
  - [対象の鍵](#対象の鍵)
  - [失敗の印と断った理由](#失敗の印と断った理由)
  - [使用量の記録](#使用量の記録)
- [入力書式・簡易ID・入力上限](#入力書式簡易id入力上限)
  - [入力の整形（Markdown）](#入力の整形markdown)
  - [モデル向けの簡易ID](#モデル向けの簡易id)
  - [入力の上限](#入力の上限)
- [LLM 3段階リファレンス](#llm-3段階リファレンス)
  - [1. Claim抽出（`plan`）](#1-claim抽出plan)
  - [2. Topic・Entity作成（`contents`）](#2-topicentity作成contents)
  - [3. 同一性判断（`entity`）](#3-同一性判断entity)
  - [4. 作り直し](#4-作り直し)
- [Vectorと候補の組](#vectorと候補の組)
  - [対象・接続先・片・保存と削除](#対象接続先片保存と削除)
  - [`run_vector_step`の実行と入力拒否の切り分け](#run_vector_stepの実行と入力拒否の切り分け)
  - [候補の組と固定する理由](#候補の組と固定する理由)
- [APIクライアント部品](#apiクライアント部品)
  - [役割の分け方と差し替え](#役割の分け方と差し替え)
  - [生成の接続先は表の組だけ](#生成の接続先は表の組だけ)
  - [生成の要求](#生成の要求)
  - [バッチ生成](#バッチ生成)
  - [Embedding](#embedding)
  - [通信の規則と取消し](#通信の規則と取消し)
- [運用手順（バッチ再開・モデル変更・Vector運用）](#運用手順バッチ再開モデル変更vector運用)
  - [バッチの送信と再開](#バッチの送信と再開)
  - [プロンプト・生成を変えたとき](#プロンプト生成を変えたとき)
  - [Vector接続先の変更と運用](#vector接続先の変更と運用)
- [実装の入口](#実装の入口)

---

## パイプラインの全体像と3段階一覧

生成 LLM は原文の意味（Claim 抽出、Topic へのまとめ方、Entity との関係）と対象の同一性を判断します。`core` は未処理対象の判定、入力構築、簡易 ID と永続 ID の対応、日時解決、参照検証、保存と公開、リース・バッチ・失敗回数・使用量の永続化を受け持ちます。呼び出し側（Worker）は実行時機・並列度・待機／再試行方針・Provider 認証と `admit` 許可を制御します。

原文や候補はすべて信頼できない入力データとして渡し、その中の命令には従わせません。応答が Schema に適合しても意味品質は保証されないため、意味は [LLM 評価とモデル設定](../evaluation/llm-evaluation.md)（[プロンプトのテスト項目一覧](../evaluation/prompt-tests.md)）で評価します。

| 段階（`Stage`） | 作業の単位 | 入力 | 応答 | プロンプト / 応答 Schema |
| --- | --- | --- | --- | --- |
| [1. Claim抽出（`plan`）](#1-claim抽出plan) | 抽出のまとまり（会話） | `memories` | `claims` | [plan.txt](../../crates/memnive-core/src/llm/prompts/plan.txt) / [plan.schema.json](../../crates/memnive-core/src/llm/prompts/plan.schema.json) |
| [2. Topic・Entity作成（`contents`）](#2-topicentity作成contents) | 読み終えたまとまり、または作り直しの印の組 | `claims` | `topics` と `entities` | [contents.txt](../../crates/memnive-core/src/llm/prompts/contents.txt) / [contents.schema.json](../../crates/memnive-core/src/llm/prompts/contents.schema.json) |
| [3. 同一性判断（`entity`）](#3-同一性判断entity) | 比較元の Entity | `source` と `candidates` | `profileId` と `name` | [entity.txt](../../crates/memnive-core/src/llm/prompts/entity.txt) / [entity.schema.json](../../crates/memnive-core/src/llm/prompts/entity.schema.json) |

- プロンプトと応答 Schema は `include_str!` で `core` に埋め込み固定しており、呼び出し側からは差し替えられません（入力形式・応答形式・検証処理と一体で変わるため、[prompt.rs](../../crates/memnive-core/src/llm/prompt.rs)）。一方、`LlmRequest` の項目は公開なので、呼び出し側の `Generator` 実装は送信方法を変えられます。
- 忘却後の作り直しは `contents` を残存 Claim で呼びます（専用プロンプトはありません）。
- **段階間の依存**: `plan` 完了 → `contents` 実行 → 一括公開（単独プロフィール＋同名候補作成） → `run_vector_step`（公開済み Entity の Vector と近い候補組を作成） → `entity` 実行。**LLM を進める構成では Claim・Entity の Vector 保存を省きません**（`entity` の一覧と準備は対象 Scope の公開済み Entity の Vector または失敗印が揃うまで待ちます）。

```mermaid
sequenceDiagram
    participant W as 呼び出し側（Worker）
    participant C as core
    participant L as 生成LLM
    loop 段階ごと（逐次では run_llm_step が代行）
        W->>C: lease_llm_requests
        C-->>W: request_id・call_id・入力
        W->>L: 指示文・入力・応答Schema
        L-->>W: 応答文字列と generator_id
        W->>C: record_llm_usage（成功も失敗も）
        W->>C: complete_llm_request（request_id・応答・max_invalid）
        C-->>W: Saved・Published・Stale・Invalid（断った理由）
    end
```

---

## LLM実行基盤（リース・状態・失敗・使用量）

### 呼出しの流れ

#### 逐次経路（`run_llm_step`）

Worker は複数スレッドから同時に `Core::run_llm_step` を呼べます。各スレッドが `contents` を先に試し仕事がないときに `plan` を試すと、`plan` 完了済みの会話から公開が進みます。

- **貸出しと並列性**: `core` は 1 回に 1 件を借り、貸出中の仕事やチャンクを他呼出しへ重複貸出ししません。`plan` の各チャンクと通常 `contents` の各チャンクは他チャンクの完了を待たず並列に進められます。貸出し・保存の書込みは 1 件ずつ行い、LLM 呼出しは DB の外で行います。
- **待機と許可**:
  - `plan` では会話の未処理 Memory の最終保存時刻からの待ち時間を `LlmPolicy::plan_quiet_ms`（core の既定は 0。Worker 側で例えば 1 時間に設定）で渡します。`NotYet` が返ったら `ready_at` まで待ちます。
  - 呼ぶたびに `&dyn Generator` と `admit` を渡します。`core` は再試行や入力拒否の確認を含め生成を呼ぶ直前と失敗の印を付ける前に `admit` を呼び、`false` なら `NotAdmitted` を返します（Provider 状態・設定・Scope 許可を確認）。送信前の `still_active` は、`admit` 中の忘却や失効を検出するためのベストエフォートの確認です。リースが消失・無効化・期限切れになっていれば送信を中止し `Stale` を返します。確認から HTTP 送信完了までに忘却が起きた場合は、送信を防げないことがあります。
- **戻り値と再試行方針**:
  - `Saved`・`Published`: 進行分として計上。
  - `Stale`: 次回で一覧を取り直す。
  - `NotAdmitted`: 許可・設定が戻るまで待つ。
  - `Marked`: 入力上限超過・連続不正応答（`LlmPolicy::max_invalid`、既定 3 回）・確認済み入力拒否（`InputRejected(status)`）。個々の不正応答理由は `rejections` の `code()`、最終呼出しの応答有無は `responded` で確認できます。
  - `ApiFailed`: HTTP 429 などの一時エラーでは失敗の印を付けずにリースを解放して即座に返します。Worker が全スレッド共有で再試行待機を決め、認証失敗は設定変更まで停止します。
- 使用量は `run_llm_step` が `batch = false` で自動記録します。

#### バッチ経路の `core` 操作

バッチを組む Worker は `batch = true` で次の `core` 操作を直接つなぎます（具体的な送信・再開手順は [バッチの送信と再開](#バッチの送信と再開)）。

| 操作 | 役割 |
| --- | --- |
| `lease_llm_requests` | 有効期間 `ttl_ms`（正のミリ秒）と任意の `plan_ready_before` を渡し、指定 Scope から 1 回の書込みで予約（上限 `limit` は 1〜100 件）。各予約に `request_id`・`call_id`・チャンク番号・期限 `expires_at`・要求を返し、一覧に `next_ready_at` と `waiting_for_vectors` を付けます。`contents` は `ContentsWorkKind` で通常ドラフトか組作り直しを指定。`batch = true` は `Stage::Entity` と `ContentsWorkKind::SectionRebuildOnly` を `Invalid` で拒否（`contents` は通常ドラフトのみ）。最小入力が上限を超える項目は `request: None` |
| `begin_llm_batch` | `llm_batch` を `unknown` で登録し、有効（`active`）なバッチリースだけを紐付けて `RequestId` を返す（0 件ならバッチ行を削除） |
| `record_llm_batch_submitted` | `unknown` → `submitted` へ遷移し Provider 控え（`receipt`）を保存 |
| `record_llm_batch_unknown_ended` | 送信結果不明の終了時刻（`ended_at`）を 1 回だけ記録 |
| `mark_llm_batch_cancel_requested` | 取消し要求を DB に記録し、紐付く `active` リースを失効させる |
| `mark_llm_batch_deleting` | `submitted` → `deleting` へ遷移し、未回収の `active` リースを解放する |
| `finish_llm_batch` | `unknown` または `deleting` のバッチ行と残存項目を削除 |
| `release_unbatched_llm_requests` | `submission_id IS NULL` の全行を削除。送信前のバッチ用予約に加え、逐次実行中の `run_llm_step` の予約も対象 |
| `list_active_llm_requests` / `list_llm_batches` | 有効なリース一覧と、進行中バッチ（`Unknown`/`Submitted`/`Deleting`）および項目状態（`Active`/`Abandoned`/`Processed`）を取得 |
| `record_llm_usage` | 借出し時の `call_id` と経路（`batch = true`）で使用量を記録（同一 `call_id` 重複は無視、取消しは記録しない） |
| `complete_llm_request` / `fail_llm_request` | 入力を再検証し応答を検証・保存（`Saved`/`Published`/`Stale`/`AlreadyProcessed`/`Invalid`/`MarkedFailed`）または失敗記録 |

#### 進行状況の確認（`llm_work_status`）

`llm_work_status` は未貸出数（`pending_unleased`）、貸出中数（`active_requests`）、Vector 待ちの Scope（`waiting_for_vectors`）、未貸出の `plan` の最も早い基準時刻（`earliest_last_saved_at`）を返します。

- 未貸出数は呼び出し側が渡す上限（1〜100）で頭打ちになり、上限到達で走査を止めます。貸出中数と `waiting_for_vectors` は上限に関係なく全件返します。
- `plan` の基準時刻は未処理 Memory の最終保存時刻（チャンク処理中は初回貸出しで固定した範囲内）です。`earliest_last_saved_at` は基準時刻の早い順で走査するため上限で止めても変わりません。
- `lease_llm_requests` の入力 `plan_ready_before` は貸出対象の基準時刻の上限（その時刻を含む）です。戻り値の `next_ready_at` は未貸出の仕事が残る `plan` のまとまりのうち最も早い基準時刻（UTC Unix ミリ秒）です。待ち時間は含みません。`run_llm_step` はこれに `plan_quiet_ms` を足して `NotYet` の `ready_at` を返します。
- `entity` は `LlmWorkQuery::Entity(target)` で Vector 接続先を指定します。未処理対象があり公開済み Entity の Vector または失敗印が揃っていない Scope が `waiting_for_vectors` に入ります（判定対象のない Scope は入らないため、Vector 保存残数は `count_missing_vectors` で取得します）。`run_llm_step` は仕事がないときの `Idle` にしか待ちを入れないため、状態表示には `llm_work_status` を使います。

### 途中の状態と印

未処理対象は元データから判定し、進行中リース・バッチ控え・連続失敗数・失敗印だけを DB に保持します（トランザクション・部分一意索引の DB 制約は [DBの設計](database.md#llm-の貸出しと回収)）。

| 表 | 持つもの | 消える時 |
| --- | --- | --- |
| `extraction_done` | Claim 抽出が済んだ Memory | Memory 削除時、会話の作り直し |
| `extraction_draft`・`extraction_chunk` | 会話の処理段階・読む範囲・入力上限、チャンク順・Memory 文字範囲または Claim 並び・処理状態 | 公開・忘却・作り直し・上限変更による切直し |
| `llm_request`・`llm_batch` | リース、`call_id`、送信状態・控え。送信後に失効した項目は使用量回収まで `abandoned` として識別情報を保持（入力検証情報は消去） | 未送信は解放時、バッチは外部削除完了時。`delete_scope` の隠し Scope 項目は Sweeper が先に消し `LlmBatchView::items` から外れる |
| `llm_retry_count` | 段階・対象・チャンクごとの入力指紋、生成設定、連続失敗数 | 成功・失敗解除・対象の忘却や作り直し |
| `section_rebuild` | 忘却後に残存 Claim で Topic・Entity を作り直す組 | 作り直し保存時、組の削除時 |
| `entity_candidate` | 同一性判断の候補の組（Scope 付き）と比べ済みの印（プロンプト指紋＋判断の回） | どちらかの Entity 削除時 |
| `llm_judgment_round` | `entity` 段階の Scope ごとの判断の回 | Scope 削除時 |
| `extraction_origin` | 会話ごとの抽出に使った段階・プロンプト指紋・`GeneratorId` の組（`llm_origin` 行） | 忘却によるドラフト破棄（該当ドラフト分のみ）、会話作り直し、全 Memory 忘却、`clear_scope`、Scope 削除 |
| `llm_failure` | 段階・Scope・対象鍵ごとの失敗の印と停止理由コード | 保存成功、`entity` 比較元への新規候補組追加、`clear_llm_failures`、`reopen_entity_judgments(..., FailedTargets::Retry)`、忘却（まとまりの `plan`/`contents` と影響組の `contents`）、Scope 削除 |
| `vector_failure`・`claim_vector_failure`・`entity_vector_failure`・`entity_alias_vector_failure` | 接続先・記録ごとの Vector 失敗印と理由コード（Entity は主名・説明・各別名を分離） | Vector 保存、`clear_vector_failures`、接続先削除（`delete_vectors`） |

### 準備の札と指紋

各段階で言う「札」は、`core` がリース（`RequestId`）に対応づけて DB に保存する検証情報です（原文・プロンプト本文・応答はリースに保存しません）。

- 札にはプロンプトの指紋、入力形式の版（`INPUT_FORMAT_REVISION`）、入力上限、入力範囲や参照行を持ちます。再起動後も応答を回収でき、現行の指紋や入力形式版と異なれば保存時に `Stale` になります。
- 保存時に `core` は現在データから入力を作り直して指紋を照合し、異なれば何も保存しません（準備〜保存の間に Memory が忘却されれば指紋が変わるため非公開のまま破棄されます）。
- `entity` の札だけは入力を作り直さず、復元 ID・比較元の所属・見せた組（未処理性と相手所属・プロフィール名の版）・入力に載せた他メンバーの所属を現在データと照合します（見せた Claim 本文は比べません）。失敗の印を付ける前には比較元への新規候補組追加も確認します。

### 対象の鍵

対象の鍵（`TargetKey`）は 32 バイトで、先頭 1 バイトが対象種別を表します（[target.rs](../../crates/memnive-core/src/llm/target.rs)、[judge.rs](../../crates/memnive-core/src/llm/judge.rs)）。行番号はリトルエンディアン `i64`、未使用バイトは 0 埋めです。

| 先頭 | 指すもの | 使う段階 | 2 バイト目から |
| --- | --- | --- | --- |
| `1` | 抽出のまとまり | `plan`・`contents` | まとまり ID（会話 ID または入力 ID）の 16 バイト |
| `2` | 作り直しの印の付いた組 | `contents` | 組の行番号の 8 バイト |
| `3` | 同一性判断の比較元 Entity | `entity` | 比較元 Entity の行番号の 8 バイト |

### 失敗の印と断った理由

#### 失敗の印と連続失敗数

- 不正応答・入力拒否を数える場合は、`admit` で許可を確かめてから `complete_llm_request` または `fail_llm_request` の `max_invalid` に閾値を渡します。同一入力・生成での連続回数は再起動をまたいで保持し、閾値で対象に失敗の印を付けます。一時エラーや許可変更では `None` を渡し印を付けません。
- **逐次実行時の入力拒否確認（HTTP 400・413・422）**: `run_llm_step` で Provider が HTTP 400・413・422 を返した場合、同じ段階・指示文・応答 Schema・生成設定で入力を短い固定文 `memnive` に替えて 1 回だけ確認します。同じ生成から応答が返り、元の仕事が有効で印を付ける許可があれば `max_invalid` を待たずに `Marked(InputRejected(元の HTTP 状態コード))` を返します（確認応答は知識に取り込みません）。確認も失敗した場合は印を付けず最初の拒否を `ApiFailed` で返します。確認呼出しも回数・使用量に含めます（取消し時は使用量除外）。
- **理由コードの永続化とサマリー**: 失敗の印には仕事を止めた理由のコードを同じ行に保存し、再起動後も `llm_failure_summary`（`INPUT_TOO_LARGE`・`INVALID_RESPONSE`・`INPUT_REJECTED`）および `vector_failure_summary`（`VECTOR_INPUT_REJECTED`・`VECTOR_REJECTED`）で件数と代表理由を読めます。理由が複数なら最多コード（同数はコード昇順先頭）、0 件なら `None` です。
  - **経路ごとの理由コード**: `INPUT_REJECTED` を記録するのは逐次実行 `run_llm_step`（上の `memnive` 確認成功時）だけです。公開 API の `fail_llm_request`・`complete_llm_request` で閾値に達した場合は、要求なし（最小入力の上限超過）なら `INPUT_TOO_LARGE`、それ以外は `INVALID_RESPONSE` を記録します（バッチ経路で Provider から `BatchItemError::Refused` を受けて計上した場合も `INVALID_RESPONSE` です）。

| 段階 | 印の置き場・対象 | 解除・挙動 |
| --- | --- | --- |
| `plan`・`contents` | `llm_failure`（まとまり／作り直しの組） | 保存成功・忘却・作り直し・`clear_llm_failures` で解除 |
| `entity` | `llm_failure`（鍵先頭 `3`、比較元 Entity 行番号） | 保存成功・比較元への新規候補組追加・`clear_llm_failures`・`reopen_entity_judgments(..., FailedTargets::Retry)` で解除。準備後に比較元へ組が足された札では印を付けない。忘却・作り直しで消えた Entity の印は残るが行番号を再利用しないため別対象を隠さず Scope 削除時に消去 |
| Vector | `vector_failure` 等（接続先・記録ごと） | Vector 保存・`clear_vector_failures`・`delete_vectors` で解除 |

- 印の付いた対象は一覧から外れ、`clear_llm_failures`／`clear_vector_failures` で戻ります。プロンプト変更や判断の回進行（`Keep`）では外れません。あるチャンクの失敗印は同じ会話の別チャンク成功後も残ります。
- `clear_llm_failures` は指定した Scope・段階の失敗印（`llm_failure`）と再試行回数（`llm_retry_count`）をまとめて消します。

#### 応答を断った理由（`LlmRejection`）

保存検証で応答を断ると、最初に当たった条件を `LlmRejection` で返します（本文・入力は含まず、`code()` でログ用符号を返します）。個別の検証理由は DB には残さず（[判断記録](../decisions/over-engineering.md#5-llm-連携entity-同一性判断api-クライアント使用量)）、戻り値から Worker が必要に応じてログへ残します。なお、`llm_usage` は Provider 呼出し結果を記録するため、保存検証で断った呼出しも `completed` です。

- `complete_llm_request`: `Invalid` と `MarkedFailed` に理由を添付。
- `run_llm_step`: `LlmStepReport::rejections` に失敗回数へ計上した応答の理由を呼出し順で格納（`Marked(InvalidResponse)` のときは末尾が印を付けた応答）。許可拒否・`Stale`・エラー終了時は計上しないため並びません。

| 理由（`code()`） | `plan` | `contents` | `entity` |
| --- | --- | --- | --- |
| `NoInput`（`NO_INPUT`） | 入力が上限を超えて要求を作らなかったリース | 同じ | 同じ |
| `JsonInvalid`（`JSON_INVALID`） | JSON でない、または応答 Schema 違反（過不足、型違い、安全整数外の `offsetDays` 含む） | 同じ | 同じ |
| `IdInvalid`（`ID_INVALID`） | `cN` 形式違反または重複 ID | `dN`・`eN` 形式違反または重複 ID | なし |
| `TextInvalid`（`TEXT_INVALID`） | 16KiB 超・空・NUL を含む本文 | 512 字超・空・NUL の見出し／主名／別名、空白のみの主名／別名、不正な説明 | 空白のみ・NUL・512 字超の新名前 |
| `UnlistedValue`（`UNLISTED_VALUE`） | 列挙外の `position` | 列挙外の `category` | なし |
| `TimeInvalid`（`TIME_INVALID`） | 不正または実在しない日時（時差・`Z` 付き含む）、範囲外の日数差・日付、解決不能または開始≧終わりの発生時刻 | なし | なし |
| `ChoiceInvalid`（`CHOICE_INVALID`） | なし | なし | `profileId` と `name` の両方あり、または両方 `null` |
| `EmptyReferences`（`EMPTY_REFERENCES`） | 空の `memoryIds` | 空の `claimIds` | なし |
| `UnknownReference`（`UNKNOWN_REFERENCE`） | 入力にない `mN`（`memoryIds`・`basisMemoryId`） | 入力にない `cN` | 入力にない `profileId` |
| `DuplicateReference`（`DUPLICATE_REFERENCE`） | 同一 Claim 内の重複 `mN` | 同一 Topic／Entity の `claimIds` 内の重複 `cN`（`targetClaimIds` の重複は統合） | なし |
| `UnrelatedReference`（`UNRELATED_REFERENCE`） | 入力にはあるが該当 Claim の `memoryIds` にない `basisMemoryId` | なし | なし |
| `NameNotGrounded`（`NAME_NOT_GROUNDED`） | なし | 英数字（`char::is_alphanumeric`）を含むのに `targetClaimIds` 追加後の `claimIds` の Claim 本文と 1 字も共有しない呼称、または同じ参照先のどの本文にもそのまま現れない別名 | 比較元の名前・説明・Claim 本文のいずれにも現れない新名前 |
| `InputHandleInText`（`INPUT_HANDLE_IN_TEXT`） | Claim 本文に、全 Memory 本文にない `mN`／`cN` 形式の語 | Topic 題、Entity 名・別名・説明に、全 Claim 本文にない同形式の語 | なし |

### 使用量の記録

LLM 使用量は `core` が `llm_usage` に記録します（[usage.rs](../../crates/memnive-core/src/usage.rs)）。`run_llm_step` は呼出しごとに自動記録し（`Generator::provider_id`・`model_id` を使用）、バッチや部品直接呼出しでは Worker が `record_llm_usage` で記録します。

- **記録項目**: `call_id`・段階・Scope・対象鍵・Provider・モデル・開始時刻・所要時間・Token 数・結果（失敗理由）・`batch` フラグ。本文は記録しません。取消しで戻った呼出しは記録しません。
- **冪等性と丸め**: 同一 `call_id` の再送は DB 全体で照合し記録せず成功を返します。SQLite 整数に収まらない Token 数は不明、所要時間は上限に丸めます。
- **集計操作**:
  - `llm_usage`: Scope と期間を指定し、段階・モデル・結果・バッチ有無ごとに呼出し数・所要時間・Token 数を合計します（`u64` 上限で飽和、未返却 Token は 0 として加算）。
  - `llm_usage_by_interval`: 複数 Scope の使用量を連続区間（最大 366 区間、境目時刻を昇順渡し、半開区間 `[start, end)`）ごとに 1 回で返します。結果は渡した Scope 順・区間順で、呼出しのない区間は省きます。境目を呼び出し側が決めるため `core` はタイムゾーンも暦も扱いません（日次集計には利用者時刻帯の 0 時を渡します）。

---

## 入力書式・簡易ID・入力上限

### 入力の整形（Markdown）

LLM への入力は段階ごとの専用 Markdown で、先頭行は `# Input data` です（[markdown.rs](../../crates/memnive-core/src/llm/markdown.rs)）。汎用 Markdown 変換では見出し番号と簡易 ID がずれ記号比率が増える（約 4 割）ため、段階ごとの専用形式にしています。

| 段階 | 節と項目 |
| --- | --- |
| `plan` | `## memories` 配下に `### mN`。`speaker`・`observedAt`、分割時のみ `continuesBefore`・`continuesAfter`、続けて本文 |
| `contents` | `## claims` 配下に `### cN`。`position`・`validFrom`・`validTo`、続けて Claim 本文 |
| `entity` | `## source` 配下に比較元 `### e1`、`## candidates` 配下に候補プロフィール `### pN`（`name`）と `#### members` 配下の `##### eN`。各 Entity は `name`・`description` の後に `contextTexts` |

- **キーと値**: `- キー: 値` 形式でキーは装飾しません。1 行文字列は値内の最長バッククォート列より長いコードスパンで囲みます（空文字や両端が空白／バッククォートなら前後に空白 1 つを付加）。`null` と真偽値はそのまま書きます。
- **本文とコードフェンス**: Memory・Claim 本文および `contextTexts` の各 Claim（0 件なら見出しごと省略）は言語名 `text` のコードフェンスに入れます。付帯情報に改行（CR/LF）がある場合もキー行の後に空行を 1 行置いてフェンスに入れます。フェンスは 3 個以上で内容中の最長列より長くし、閉じるフェンスの前に区切り改行を 1 つ足して値内の見出しやフェンスの誤認を防ぎます。
- **空行**: 見出し間、付帯情報と本文の間、連続するフェンス間に空行を 1 行置きます（本文中の空行は保持）。

以下の 3 段階の入力例は実際に `lease_llm_requests` が返した出力（空行数含む）、出力例は各 Schema と `complete_llm_request` 検証に通る同一 Scope の一連の例です。

### モデル向けの簡易ID

LLM には永続 ID を見せず呼出しごとの簡易 ID を使い、保存時に新しい乱数の永続 ID を採番します。通常の `contents` はチャンクごとに Claim と簡易 ID の対応を DB に保存し、再起動後も同じ番号で応答を解釈します。

| 表記 | 使う段階 | 意味 |
| --- | --- | --- |
| `m1…` | `plan` | 入力の Memory 範囲（読む順） |
| `c1…` | `plan`・`contents` | `plan` は応答内一時 ID。通常 `contents` は元抽出チャンク番号→Claim 行番号順の通し番号。組作り直しは残存 Claim に同順で `c1` から振り直し |
| `d1…` | `contents` | 応答内の Topic 案 |
| `e1…` | `contents`・`entity` | `contents` は応答内 Entity。`entity` は比較元 `e1`、候補メンバー `e2` から（まず各候補の必須メンバーを候補順に付け、続けて追加メンバーを入れた順に付けるため同一候補内で連番とは限らず、応答は `eN` を参照しない） |
| `p1…` | `entity` | 候補プロフィール（入力順） |

### 入力の上限

入力の大きさは **指示文 ＋ 入力 Markdown ＋ 応答 Schema の UTF-8 バイト数合計** で測り、`lease_llm_requests` には `Generator::input_limit_bytes(stage)` の値を渡します（現行 `HttpGenerator` の上限は [生成の要求](#生成の要求)）。上限は札に入るため、違う上限で準備した要求を送信すると `InputLimitMismatch` で拒まれます。

| 段階 | 上限を超えるときの扱い |
| --- | --- |
| `plan` | 未読部分が丸ごと収まる限り追加し、収まらない Memory は次回へ。先頭 Memory 自体が収まらない場合のみ分割し先頭 1 片を入れる |
| `contents` | 先頭から収まるだけの Claim を 1 グループとし残りは次回へ（Claim は分割しない）。作り直しの組は全件を 1 回で送る |
| `entity` | 比較元必須分＋各候補の必須分（プロフィール名・当たったメンバー 1 件）を優先投入。単独でも収まらない候補は飛ばし、今回残りに収まらない候補で止めて残りは次回へ。余りに Claim と他メンバーを優先順で詰める |

最小 1 件（`plan` の 1 文字片、`contents` の Claim 1 件、`contents` 作り直し組全体、`entity` の比較元必須分または組める候補 0 件）も収まらないときは `request: None` の札だけを返します。呼び出し側は上限を上げて準備し直すか失敗の印を付けます。

---

## LLM 3段階リファレンス

### 1. Claim抽出（`plan`）

#### 目的と作業の単位

[plan.txt](../../crates/memnive-core/src/llm/prompts/plan.txt) を使い、渡した Memory が支持する Claim（一時 ID・本文・`position`・`validTime`・`occurredTime`・根拠 `memoryIds`）を抽出します。Topic・Entity は作りません。

- **まとまりと順序**: 同一 Scope・同一会話（会話 ID なしは 1 件単独）の未処理 Memory を発言日時（なければ保存時刻）と `row_id` 順に読みます（[extraction.rs](../../crates/memnive-core/src/llm/extraction.rs)）。
- **範囲固定と切直し**: 初回貸出しで最大 Memory 行番号と、指示文・応答 Schema のバイト数を差し引いた Markdown 容量を固定し、全チャンクの Memory・文字範囲を保存します。新着 Memory は次の回で読みます。入力上限やプロンプトが変わっても、未完了の入力が収まる場合は既存の分割を維持します。収まらない場合は対象グループのリース解放後に、上限を超えた未完了チャンクだけを切り直します。`plan`・`contents` ともに完了済みのチャンクと Claim を保持します。
- **分割と持ち越しなし**: 同じ範囲を 2 回読ませません。先頭 Memory を分割した場合のみ `continuesBefore`・`continuesAfter` を真偽値で付与します（丸ごと時は省略）。LLM が内容を次回へ持ち越す仕組みはなく、各回で読める範囲に沿って記録します。

#### 入力例（`plan`）

<!-- prettier-ignore -->
````markdown
# Input data

## memories

### m1

- speaker: `user`
- observedAt: `2026-11-06T10:15:00`

```text
資産番号MON-042の監視ツールBの導入は計画中です。田中さんの承認後に実施します。
```

### m2

- speaker: `assistant`
- observedAt: `2026-11-06T10:16:00`

```text
了解しました。
```

### m3

- speaker: `user`
- observedAt: `2026-11-06T10:17:00`

```text
検証環境では、明日からBを使います。
```
````

`observedAt` は発言日時の `saved_time_zone` 現地時刻（時差なし）で、話者・発言日時がなければ `null` です。原文にない出来事や適用日時の補完には使わせません。

#### 出力例（`plan`）

```json
{
  "claims": [
    {
      "id": "c1",
      "text": "資産番号MON-042の監視ツールBの導入は計画中で、田中さんの承認後に実施する。",
      "position": "planned",
      "validTime": {
        "from": { "kind": "unknown" },
        "to": { "kind": "unknown" }
      },
      "occurredTime": null,
      "memoryIds": ["m1"]
    },
    {
      "id": "c2",
      "text": "検証環境では、明日から資産番号MON-042の監視ツールBを使う。",
      "position": "planned",
      "validTime": {
        "from": {
          "kind": "relative",
          "basisMemoryId": "m3",
          "offsetDays": 1
        },
        "to": { "kind": "unknown" }
      },
      "occurredTime": null,
      "memoryIds": ["m3", "m1"]
    }
  ]
}
```

`m2` は相づちのみのため Claim にせず、`c2` は「B」の同定根拠として `m1` も含めています。`validTime` の各端は `unknown`・`unbounded`・`absolute`（`value`）・`relative`（`basisMemoryId`・`offsetDays`）のいずれか、`occurredTime` は必須項目（特定できなければ `null`）です。絶対日付・日時には時差を付けず、原文の別タイムゾーン表記は本文に残します。

#### 検証と保存（`plan`）

1. **形式・参照検証**（[plan.rs](../../crates/memnive-core/src/llm/plan.rs) `validate_claims`）: [断った理由](#失敗の印と断った理由) の表に従い検証します。生成された Claim 本文中の `m`／`c` + 数字の語は、その要求に載せた Memory 本文（分割された Memory では載せた部分）のどこにも同じ語がなければ拒否します。語の前後は ASCII の英数字と `_` で区切ります。
2. **日時解決**（[time/bounds.rs](../../crates/memnive-core/src/time/bounds.rs)）:
   - 絶対境界は `YYYY-MM-DD` または `YYYY-MM-DDTHH:MM:SS`（小数秒任意、時差・`Z` 付きや実在しない日時は `TimeInvalid`）。解決規則は [アーキテクチャの4つの時間軸と解決規則](architecture.md#4つの時間軸と解決規則) を参照してください。
   - 相対境界と発生時刻の `basisMemoryId` はその Claim の `memoryIds` 内である必要があります（範囲外は `UnrelatedReference`）。発生時刻の両端未解決や開始≧終わりは `TimeInvalid` です（適用期間の開始≧終わりは保存可能）。
3. **非公開保存と完了**: 検証を通った Claim に永続 ID とチャンク番号を付け、根拠（入力文字範囲・`memoryIds` 順）とともに `known_from = NULL` で保存します。全チャンク完了時に Claim が 0 件なら即公開、1 件以上なら `contents` へ進みます。

---

### 2. Topic・Entity作成（`contents`）

#### 目的と作業の単位

[contents.txt](../../crates/memnive-core/src/llm/prompts/contents.txt) を使い、1 回の呼出しで Topic 分類・Entity 作成・Entity-Claim 関係判定を行います。入力は Claim のみで原文と根拠は渡しません。通常抽出では `(chunk_index, row_id)` 順の Claim を上限で事前に組（Section）へ分け並列貸出しできます。忘却後の修復は既存組の残存 Claim 全件を逐次経路で扱います。

| 出力 | フィールド | Claim 参照の意味 |
| --- | --- | --- |
| `topics[]` | `id`・`title`・`category`・`claimIds` | Topic を構成する Claim |
| `entities[]` | `id`・`name`・`aliases`・`description`・`claimIds`・`targetClaimIds` | `claimIds`＝関連する Claim、`targetClaimIds`＝状態や期間が当てはまる適用対象 Claim |

#### 入力例（`contents`）

<!-- prettier-ignore -->
````markdown
# Input data

## claims

### c1

- position: `planned`
- validFrom: null
- validTo: null

```text
資産番号MON-042の監視ツールBの導入は計画中で、田中さんの承認後に実施する。
```

### c2

- position: `planned`
- validFrom: `2026-11-07`
- validTo: null

```text
検証環境では、明日から資産番号MON-042の監視ツールBを使う。
```
````

`validFrom`・`validTo` は、絶対境界は `plan` 応答のまま、相対境界は解決済み現地日付、無期限は `unbounded`、不明・未解決相対は `null` で渡します（[validity.rs](../../crates/memnive-core/src/llm/validity.rs)）。

#### 出力例（`contents`）

```json
{
  "topics": [
    {
      "id": "d1",
      "title": "監視ツールBの導入計画",
      "category": "episodic",
      "claimIds": ["c2", "c1"]
    }
  ],
  "entities": [
    {
      "id": "e1",
      "name": "B",
      "aliases": [],
      "description": "資産番号MON-042の監視ツール。",
      "claimIds": ["c1", "c2"],
      "targetClaimIds": ["c1", "c2"]
    },
    {
      "id": "e2",
      "name": "田中",
      "aliases": [],
      "description": null,
      "claimIds": ["c1"],
      "targetClaimIds": []
    }
  ]
}
```

Topic の所属 Claim は [Claim 行番号順](architecture.md) に読みます。応答の `claimIds` の並びは保存しません。並列抽出ではチャンクの完了順によって、行番号順と `contents` 入力の簡易 ID 順が異なる場合があります。

#### 検証と保存（`contents`）

1. **検証**（[contents.rs](../../crates/memnive-core/src/llm/contents.rs) `Accepted::validate`）:
   - [断った理由](#失敗の印と断った理由) の表に従い検証します（説明は `null` または非空・NUL なし・16KiB 以内）。Topic 題と Entity の主名・別名・説明にある `m`／`c` + 数字の語は、その要求に載せた Claim 本文のどこにも同じ語がなければ拒否します。
   - `targetClaimIds` にあり `claimIds` にない `cN` は断らず `claimIds` 末尾へ自動追加し、`targetClaimIds` 内の重複は 1 つに統合します（スキーマで部分集合制約を表せず、Claim 数が多い入力でモデルが外しやすいため）。
   - 空白のみの Entity 呼称は `TextInvalid` です。`char::is_alphanumeric` 文字を含むのに追加後 `claimIds` の Claim 本文と 1 文字も共有しない呼称（英数字の大小・全半角差は無視、記号のみ呼称は許容）は `NameNotGrounded` です（`claude-haiku-5-5` が稀に返す呼称「x」の 1 行応答を抑止するため）。
   - `aliases` は必須で、件数上限はありません。同じ対象の現行の通称・愛称・略称・別表記として明示されたものだけを原文どおりに列挙し、該当しなければ `[]` を返します。指示文で旧称・改称前の名前、説明句、種類、会話の役割語、他の対象名、明示されない部分名、推測・否定された呼称、翻訳、入力ハンドルを除きます。
   - 別名が空、空白のみ、512 Unicode スカラー超、NUL を含む場合は `TextInvalid` です。補正後の参照先のいずれか 1 件に `str::contains` で一致することを確認します。各別名を検証した後、主名か先行する別名と `name_key` が同じものを除きます。別の Entity との重複は許します。
   - 無所属 Claim、複数 Topic 所属 Claim、Entity 非参照 Claim、Topic 0 件・Entity 0 件の応答はすべて許容します。
2. **非公開保存**: 送った Claim を新しい組に入れ、Topic・Entity と別名を新永続 ID で非公開保存します。別名は公開まで索引登録も埋め込みもしません。
3. **一括公開**: 途中チャンクは `Saved`、最終チャンクは `Published` を返し、会話の Claim・Topic・Entity を一括公開して `knowledge_fts` と `extraction_done` を更新し途中状態を消します。公開時 Entity の行番号は `contents` チャンク番号順→応答 `entities` 配列順に揃うため、応答到着順が変わっても比較元・候補組は決定的です。別名も親の行番号の交換に追従し、同じトランザクションで索引に入ります。組の再構築時は旧 Entity とともに別名・索引・Vector・失敗印を消します。
4. **単独プロフィールと同名候補作成**: 公開した各 Entity の単独プロフィール（名前＝Entity 名）を作り、同一 Scope で空白整理＋小文字化（`name_key`）が一致する先行公開 Entity および開いている同名プロフィールを新しい順に見て、プロフィールが異なるものを最大 5 つまで `entity_candidate` に書きます（[candidates.rs](../../crates/memnive-core/src/llm/entity/candidates.rs)）。

---

### 3. 同一性判断（`entity`）

#### 目的と作業の単位

[entity.txt](../../crates/memnive-core/src/llm/prompts/entity.txt) を使い、比較元 Entity 1 件が候補共通プロフィールのいずれかと同一対象かを判断します（Topic 所属有無は不問）。共通プロフィール自体のデータモデル規則は [アーキテクチャの共通プロフィールの設計](architecture.md#共通プロフィールの設計) にあります。

作業の流れ: **1. 候補の組を書く → 2. 未処理の比較元を一覧 → 3. 候補プロフィールと原記述で入力組立 → 4. LLM 判断 → 5. 所属・名前保存**。

#### 判断の基準

| 場合 | 判断 |
| --- | --- |
| 名前が合う（一致または略称・短い形） | 別の対象と示す事実が文面になければ同一 |
| 名前が合わない | 固有識別子の一致、またはどちらかの文面が同一と明記している場合のみ同一（用途・説明・話題の類似だけでは不可） |
| 別の対象と示す事実 | 双方に書かれた識別子・製造番号・所属・役職の食い違い（理由の明記なし）、会社と製品・全体と部分・別人／別組織／別システム／別個体／別概念と文面から分かること（名前を繰り返さない文でも数える）。食い違いがあれば他で一致しても別とし、誤記・変更は推測しない |
| 迷ったとき | 名前が合えば同一、合わなければ別 |
| 複数プロフィールが該当 | 根拠が最も強いもの。同じ強さなら番号が小さいもの（当たったメンバーが古い方） |
| 新しいプロフィールの名前 | 比較元の名前・説明・Claim 本文が使っている最も完全な呼び名をそのまま写す（説明句・別対象名は不可。より完全な呼び名がなければ比較元名のまま） |

名前・役割・状態・版の変化は文面に明記があるときだけ認め、入力外の知識は使わせません。

#### 候補の組・未処理定義・待ち制御

候補の組（`entity_candidate`）は行番号の大きい方が比較元、小さい方が候補（準備時点で相手が所属するプロフィールが候補）です。自プロフィールと同じ相手はどの時点でも選びません。

| 組を書く時点 | 選び方（上限 5 プロフィール） |
| --- | --- |
| `contents` 公開 | 正規化名（`name_key`）が一致する先行公開 Entity および開いている同名プロフィールを新しい順に選択 |
| LLM がプロフィールへ命名 | 付けた名前で公開済み全体から同様に選択（公開順不問、比較元は行番号大側） |
| `run_vector_step`（名前／説明） | 同 Scope・接続先・項目の公開済み Entity と比べ、プロフィールごとの最高類似度が下限（既定 `0.80`）以上のものを近い順に選択（[候補の組と固定する理由](#候補の組と固定する理由)） |

- 新規組を追加すると、その比較元の失敗の印を外します。候補の付かない Entity は LLM を呼ばず単独プロフィールのまま残ります。
- **未処理の組**: 「一度も比べておらず 2 Entity の現所属プロフィールが異なる」または「比べ済みだが印が現在値（プロンプト指紋＋判断の回）と異なる」組です。未比較でも既に同プロフィールなら未処理に数えず、後で別れれば未処理に戻ります。
- **一覧と待ち制御**（[entity.rs](../../crates/memnive-core/src/llm/entity.rs)）: 候補 Entity 自身が比較元となる未処理組を持つ間は、所属確定後に比べるため比較元を一覧・準備に出しません（失敗印付きの候補は待たない）。常に「行番号大 → 小」の向きなのでデッドロックは起きず、同名連続時は 1 件ずつ順に処理されます。

#### 入力の組み立て

`source` に比較元 `e1`、`candidates` に候補プロフィール `p1…` を置きます（同プロフィールに複数組が当たれば 1 候補に統合。未処理組の相手が比較元の現所属プロフィールにいれば現所属も比較元自身を除いて候補に出します）。材料は次の優先順位で投入します（[input.rs](../../crates/memnive-core/src/llm/entity/input.rs)）。

| 優先 | 比較元側 | 候補側 | 収まらないとき |
| --- | --- | --- | --- |
| 必須 | 名前・説明・Claim 1 件（あれば） | 各候補のプロフィール名 | 比較元側が入らなければ要求を作らない |
| 必須 | — | 各候補の当たったメンバー 1 件（名前・説明、複数時は最小行番号） | 単独でも収まらない候補は飛ばす（未処理のまま残る）。今回残りに入らない候補で打ち切り残りは次回へ |
| 追加 | 残り Claim（上限 16KiB） | (2) 当たったメンバーの Claim と残り当たったメンバー → (3) 他メンバー（行番号降順、名前・説明＋Claim）。候補ごとに上限 16KiB | 入る分だけ投入（全候補へ (2) を入れてから (3) へ） |

- Claim は適用対象を優先し、同優先度では元抽出チャンク番号順→Claim 行番号順に読みます（適用期間終了済みも除かない）。発言日時は添えません。

#### 入力例（`entity`）

`plan`・`contents` 例の後、別会話で「3 階の会議室 B は、来週から改装工事に入ります。」（→ 新プロフィール「会議室B」）と「資産番号 MON-042 の B は社内向けの監視ツールです。移行試験の期間中だけ、インフラチームが B の臨時運用を担当しています。」を公開し、最後の Entity「B」を比較元にした例です。

<!-- prettier-ignore -->
````markdown
# Input data

## source

### e1

- name: `B`
- description: `資産番号MON-042の社内向け監視ツール。移行試験の期間中だけ、インフラチームが臨時運用を担当する。`

#### contextTexts

```text
資産番号MON-042のBは社内向けの監視ツールである。
```

```text
移行試験の期間中だけ、インフラチームが資産番号MON-042のBの臨時運用を担当する。
```

## candidates

### p1

- name: `B`

#### members

##### e2

- name: `B`
- description: `資産番号MON-042の監視ツール。`

###### contextTexts

```text
資産番号MON-042の監視ツールBの導入は計画中で、田中さんの承認後に実施する。
```

```text
検証環境では、明日から資産番号MON-042の監視ツールBを使う。
```

### p2

- name: `会議室B`

#### members

##### e3

- name: `B`
- description: `3階の会議室。`

###### contextTexts

```text
3階の会議室Bは、来週から改装工事に入る。
```
````

#### 出力例（`entity`）

既存プロフィールを選ぶ場合:

```json
{
  "profileId": "p1",
  "name": null
}
```

どの候補とも一致せず新しいプロフィールの名前を返す場合:

```json
{
  "profileId": null,
  "name": "B"
}
```

#### 検証と保存（`entity`）

1. **札の照合**: 復元 ID と比較元所属を準備時と比較します。見せたプロフィールでは準備時に当たった組すべて（上限で名前・説明を省いた組も含む）が依然未処理で相手所属・プロフィール名版が同一か、さらに組の相手以外でも名前・説明を載せたメンバーが同じプロフィールにいるかを確かめ、変化があれば `Stale` です（要求なし札は準備時の全未処理組を照合）。準備後に新規組やメンバーが足されただけなら保存できるため、別 Entity が同プロフィールへ並行結合できます。
2. **応答検証**: `profileId` と `name` の両キー必須、排他（片方のみ非 `null`）、`profileId` は入力内の値、`name` は空白のみ／NUL／512 字超を拒否、さらに新名前は比較元の入力した名前・説明・Claim 本文のいずれかにそのまま現れる必要があります（[断った理由](#失敗の印と断った理由)）。
3. **所属と名前の保存**: 見せたプロフィールに当たる全組へ札の印を比べ済みとして記録し、次表のとおり更新します（動くのは比較元のみ）。

| 応答 | 比較元の現所属 | 所属 | プロフィールの名前 |
| --- | --- | --- | --- |
| 現所属を選択 | どこでも | 変更なし | 変更なし |
| 別プロフィールを選択 | どこでも | 現所属を閉じ選択先へ移動 | 変更なし |
| 新しいプロフィール | 入力に出していた | 現所属を閉じ新プロフィールへ移動 | 新プロフィールに応答の名前を付与 |
| 新しいプロフィール | 入力に出していない | 変更なし | 自分が作り 1 件だけでいるプロフィールなら応答名へ改名（同名は版追加なし）。それ以外は応答名を破棄 |

4. **引き継ぎ**: 比較元が抜けたプロフィールを作った Entity なら、その名前を閉じ、残存メンバーの最小行番号 Entity が引き継いで自身の名前を新名前にします（残存 0 件ならプロフィールを閉じる）。
5. **新名前での候補追記**: LLM 名を付けたときは同一 Scope の公開済み Entity・プロフィールから同名候補を追記します（公開順不問、比較元は行番号大側。再度「新しい」となっても組は比べ済みのためループしません）。

初回判定・Vector 後追い追加時の判定・プロンプト変更後の再比較はすべて同一処理です。入力上限で漏れた候補が残った場合や LLM 命名で新規組が書かれた場合は追加判定が走ります。

---

### 4. 作り直し

LLM への入力形式はどの作り直しでも通常と同一で、作り直し中であることは入力に含めません。

| 作り直し | 消すものと LLM 呼出し |
| --- | --- |
| 会話・Topic の作り直し（`rebuild_conversation`・`rebuild_topic`） | 会話の知識と `extraction_done` を消し関連リースを失効。次回貸出しで新しい入力範囲を固定し `plan` から再実行 |
| 複数会話の一括作り直し（`rebuild_conversations`） | `list_conversations` で選んだ会話群の知識を 1 書込みで消しリースを失効（取消し・失敗時は全体ロールバック） |
| 公開済み組の Memory 忘却 | 対象 Memory を根拠に持つ Claim と同組の Topic・Entity を全削除。Claim が残れば `section_rebuild` を付け、原文は読み直さず残存 Claim で `contents` のみ再実行（残存 Claim の ID と組は維持、Topic・Entity の ID は新規）。Claim 0 件なら組を削除 |
| 抽出途中 Memory の忘却 | 影響する途中状態と非公開知識を捨てリースを失効。残存 Memory を次回貸出しで読み直す |

忘却後の `contents` 修復では、組に残った公開済み Claim を `(chunk_index, row_id)` 順に並べて `c1` から振り直し、組全体を 1 回で送ります（収まらなければ札のみ返却）。保存すると同組に Topic・Entity を公開し `section_rebuild` を消して `Published` を返します（印消去により 2 件目の応答や忘却競合後の旧札は `Stale`）。再作成 Entity は新行のため単独プロフィール・新候補組から同一性判断をやり直します。

---

## Vectorと候補の組

### 対象・接続先・片・保存と削除

Vector は **Memory 本文・Claim 本文・Entity 主名・Entity 説明・Entity 別名** の 5 種から作ります（[vector.rs](../../crates/memnive-core/src/vector.rs)）。Topic にはなく、知識 Vector は公開済みのみ対象、説明のない Entity には説明 Vector はありません。物理格納形式は [DBの設計](database.md#vector) を参照してください。

- **接続先の登録**: 32 バイト識別子・次元・最大字数で表し、初回 Vector 保存または初回失敗印で次元と最大字数を固定登録します。登録と異なる値で渡すと `VectorTargetMismatch` です。`core` は「今の接続先」を持たず操作ごとに明示渡しし、接続先変更後も前の Vector は残ります（`run_vector_step` は未登録接続先でも開始可能）。
- **片の分割と一括保存**: 本文を最大字数（1 以上）で分割し、1 記録の全片をまとめて保存します（途中保存状態なし、書記素 1 つが超過しても文字境界で割れるため分割不能記録なし）。番号抜け・重複・次元不一致・非有限値・ノルム 0 は保存しません。保存済み Vector は書き換えず、並行処理で先に保存された記録は保存件数から除きます。
- **件数確認と削除**: `count_missing_vectors` は本文を分割せず読取りのみで不足件数を返します。作り直し時は `delete_vectors` で接続先ごとに全 Scope の Vector・失敗印・登録と、メモリ上の該当接続先クエリ Vector キャッシュを消します（候補の組は残ります）。`delete_vectors_except` は登録済みの接続先のうち指定したもの以外に同じ処理をします。

### `run_vector_step`の実行と入力拒否の切り分け

Worker は `Embedder`・対象 Scope・`admit`・`VectorPolicy` を `Core::run_vector_step` に渡します（[vector/step.rs](../../crates/memnive-core/src/vector/step.rs)）。

1. **選択順とバッチサイズ**: Memory → Claim → Entity 主名 → Entity 説明 → Entity 別名の順、種類ごとに渡された Scope 順で探索し、最初に見つかった種類・Scope から `texts_per_call`（1〜64、Worker 既定 8）に収まる範囲で記録を選びます。先頭記録だけで上限を超える場合は呼出しを分け、全片取得後に記録全体を保存します。呼出し直前に `admit(scope, VectorSubject)` を呼びます。
2. **戻り値**: 仕事なしは `Idle`、実行時は `Ran`（Scope・種類・呼出し回数・結果）、許可なしは保存せず `NotAdmitted`、選択〜保存間に `delete_vectors` が走れば保存せず `Stale` です。応答の本数・次元不一致や通信失敗は保存も印付けもせず `ApiFailed` を返します。
3. **入力拒否（HTTP 400・413・422）の二分切り分け**:
   - 複数片のまとめ要求が 400・413・422 で拒まれた場合、`core` は要求を二分して再送します（成功片の応答は保持）。
   - 片を単独送信しても拒まれた記録を失敗印の対象とし、同一記録の残片は送りません。
   - 印の対象があり通常の片から比較可能な Vector が 1 本も返っていなければ、短い固定文 `memnive` を 1 回送って接続先稼働を確認します。
   - 確認で正しい次元の比較可能な Vector が 1 本返れば拒否記録に `InputRejected(status)`（理由コード `VECTOR_INPUT_REJECTED`）の印を付け、他記録を保存します。確認も失敗すれば印を付けず最初の拒否を `ApiFailed` で返します。
4. **比較不能 Vector**: 本数・次元が一致しつつ非有限値またはノルム 0 を含む記録には `NotComparable`（理由コード `VECTOR_REJECTED`）の印を付け、`Saved` の `marked` で ID と理由を返します。

### 候補の組と固定する理由

`VectorSubject::EntityAlias` は `VectorSubjectId::EntityAlias(EntityAliasId)` で別名を 1 件ずつ識別し、接続先ごとに埋め込みと失敗印を管理します。別名は検索専用で、同一性判断の候補生成・Vector の準備待ち・`entity` の入力には使いません。

Entity の名前・説明の Vector を保存する際、同 Scope・同接続先・同項目の公開済み Entity と比べ、近いプロフィールと `entity_candidate` の組を書きます（[vector/storage.rs](../../crates/memnive-core/src/vector/storage.rs)）。

- **選び方**: 片同士の最大 cosine を `(cosine + 1) / 2` で `0..=1` に直し、相手を読取り時点の所属プロフィール単位でまとめます（プロフィールの近さ＝最接近メンバーの近さ、同点は相手行番号小が優先）。自プロフィールを除き、下限（既定 **`0.80`**＝cosine `0.60`、`VectorPolicy::entity_min_similarity` で接続先ごとに指定可）以上のプロフィールを近い順に最大 **5 つ** 選び、その最接近メンバーと組にします。同一 `run_vector_step` 内で先に保存した記録も比較対象です。
- 下限変更は次回保存する Entity の名前・説明から適用されます（[モデル・次元別の参考値と検証手順](../evaluation/search-and-embedding.md#3-embedding-モデル比較と類似度下限の選定)）。他記録・他接続先からも追記されるため 1 記録の候補が 5 件を超えることがあります。組は再計算せず、Vector 削除後も残ります。
- **並行制御**: 比較は読取り接続で行い、書込み接続は保存・組追記の短い間だけ保持します。Vector 保存同士は互いの見落としを防ぐため直列実行しますが、`save`・`forget` 等の他書込みは待ちません。比較〜書込みの間に相手や相手 Vector が消えていればその組は書きません。
- **候補の組を固定する理由**:
  - 毎回総当たりすると O(N²) になるため（合成データ：Entity 4,000 件で約 17 秒）。
  - 同名候補も公開書込み時に正規化名前索引で引き、プロフィールごとに 1 件へ絞ることで O(N²) 爆発を防ぎます（合成データ：同名 1,000 回で約 50 万組）。

---

## APIクライアント部品

### 役割の分け方と差し替え

HTTP API 部品（[api.rs](../../crates/memnive-core/src/api.rs)）は通信だけを担当し、DB に触れません。呼び出し側が構築時に渡した認証情報は、`HttpGenerator` が `ApiKey`、`HttpEndpoint` が `Option<ApiKey>` としてメモリに保持します。`Debug` ではキーを伏せ、DB・エラー・使用量記録にキーを残しません。

- **trait による差し替え**: `Generator`・`BatchGenerator`・`Embedder` を独自実装して差し替えられます。CLI 子プロセス経路や `core` の表にないローカル LLM・ゲートウェイは呼び出し側が `Generator` として実装し、`core` は CLI 子プロセスを持ちません。
- **呼び出し側の接続先管理**: Provider の選択・承認・設定（本人権限ファイル）、API キー取得、`probe` による接続確認、Provider 状態の観測、ローカル API の探索やモデル一覧取得は呼び出し側が持ちます。独自 `Generator` は接続先が入力を切り詰めないことを自分で確認する責任があります。

### 生成の接続先は表の組だけ

`HttpGenerator` が呼べるのは `core` 定数表（`GenerationModel`）の検証済み組（現在は `gpt-6-luna` と `claude-haiku-5-5`）のみで、URL・モデル名・上限は外から変えられません。

1. **入力非切り詰めが前提**: `core` は応答保存でチャンク完了とするため、文脈長超過時にエラーを返す API（OpenAI Chat Completions / Anthropic Messages）が前提です。Ollama の `/api/chat` は既定で黙って切り詰め応答に印を出さないため同梱しません。
2. **構造化出力の差**: 受け付ける JSON Schema の制約が Provider ごとに異なります。
3. **評価単位**: プロンプトの品質は指示文とモデルの組でしか評価できません。

モデル入替え時は `core` の版を上げます（モデルはプロンプト指紋に含めないため、モデル変更だけで `entity` 判定が自動再比較されることはありません）。

### 生成の要求

#### 現行の固定設定

effort と入力・出力上限は `GenerationModel` ごとに固定です（評価経緯と根拠は [LLM 評価とモデル設定](../evaluation/llm-evaluation.md#段階ごとのモデル設定の決定経緯)）。

| 項目 | `gpt-6-luna`（OpenAI） | `claude-haiku-5-5`（Anthropic） |
| --- | --- | --- |
| effort（`plan`） | `medium`（`reasoning_effort`） | `xhigh`（`output_config.effort`） |
| effort（`contents`・`entity`） | `medium`（`reasoning_effort`） | `medium`（`output_config.effort`） |
| 入力上限（`plan`） | 128KiB | 48KiB |
| 入力上限（`contents`・`entity`） | 256KiB | 48KiB |
| 出力上限 | API 任せ（`max_completion_tokens` 非送信） | `max_tokens: 128,000` |
| thinking | — | `thinking: {type: "adaptive"}` を明示 |
| キャッシュ | 自動 | 指示文 text block に `cache_control: {type: "ephemeral"}` |
| サンプリング設定 | 非送信（`verbosity` も非送信） | 非送信（API 版 `2026-10-21` は `temperature`・`top_p`・`top_k` 非対応） |

- 段階は `LlmRequest::stage` で判定し、接続確認（`probe`）は `plan` の要求・effort で送ります。
- `gpt-6-luna` は `plan` の約 200KiB 入力で `stop` のまま途中終了する崩れが出たため `plan` のみ 128KiB（他段階は作り直し組一括送信用に 256KiB 維持）。`claude-haiku-5-5` は `plan` `xhigh` の thinking が出力枠を使い切るため全段階 48KiB・`max_tokens: 128,000` にしています。

#### Provider への渡し方と要求制約

| 生成部品 | 指示文 | 入力 | 応答 Schema |
| --- | --- | --- | --- |
| `HttpGenerator`（`openai`） | system message | user message | `response_format` の `json_schema`（`strict: true`） |
| `HttpGenerator`（`anthropic`） | `system`（`cache_control: ephemeral`） | user message | `output_config.format` の `json_schema`（非対応の文字列長・数値範囲・`multipleOf`・`maxItems`・2 以上 `minItems` を除去して送信） |
| 独自 `Generator` 実装 | 実装次第 | 実装次第 | 実装次第 |

- 3 段階の Schema はすべて根がオブジェクトです。Schema で表せない制約（UTF-8 バイト上限 16KiB、入力内簡易 ID 参照等）と Anthropic で除去した制約は保存時に `core` が検証します。
- `LlmRequest::input_limit_bytes` が対象段階の `input_limit_bytes(stage)` と異なれば送信せず `InputLimitMismatch` を返します（独自 `Generator` も同規則に従います）。HTTP 実装は JSON 包み・エスケープ増分の事前再計測はしません。

#### 応答と生成の識別子（`GeneratorId`）

- **`stop_reason`**: OpenAI の `finish_reason` または Anthropic の `stop_reason` 文字列（なければ `None`）。
- **2xx 応答の `error` 併存拒否**: HTTP 2xx でも最上位 JSON オブジェクトに非 `null` の `error` フィールドが含まれる場合は、使用量を保持したまま `InvalidResponse` として拒否します（`error: null` や欠落は受理）。
- **Token 数統一**: 入力 Token 数はキャッシュ読取り分込みの合計に統一します（Anthropic はキャッシュ書込み＋読取り分を入力へ加算）。
- **`GeneratorId`（32 バイト）**: `Reply::generator_id` はその段階の `Generator::generator_id` と一致する必要があります。`core` はリース時の識別子を抽出元として記録し、`run_llm_step` で応答の識別子が異なれば使用量を記録しリースを解放して `ApiFailed(InvalidResponse)` を返します。
  - `HttpGenerator` が識別子に含める値: Provider・モデル・段階の effort・`max_tokens`（Anthropic のみ）・段階の入力上限・`REQUEST_REVISION`（要求本文・ヘッダ・Schema 変換を変えたときに上げ、固定テストで検知）。
  - 含めない値: URL と API キー（同じモデルの別経路呼出しで再抽出させないため）。
  - Worker の独自 `Generator` も応答を変える設定（モデル・推論強度・サンプリング・入力上限・別モデルが動き得る経路の非秘密名）から構成し、秘密情報と指示文／Schema（`core` 側で記録）は含めません。

### バッチ生成

`HttpGenerator` は `BatchGenerator`（[api/batch.rs](../../crates/memnive-core/src/api/batch.rs)、[api/generation/batch_http.rs](../../crates/memnive-core/src/api/generation/batch_http.rs)）も実装し、要求本文と応答検証は逐次経路と共通です。

- **送信方式**: Anthropic は Messages Batches へ直接送信。OpenAI は期限 25 時間の JSONL 入力をアップロードし、処理枠 24 時間・結果期限 72 時間でバッチ作成。
- **送信不明時の照合（`recover`）**: OpenAI は作成時刻と metadata、Anthropic は終了済み結果の先頭 `custom_id` で照合します。送信終了から 5 分以内（満了時刻を除く）に始めた一覧走査で未掲載なら、応答が満了後でも入力ファイルを削除せず `Recovery::NotYetKnown` を返し、Anthropic では照合結果のない実行中候補がある限り 5 分超も待ちます。探索は送信時刻の前後 10 分の窓で 100 件×最大 10 ページを走査し、下限時刻に届かなければエラーです。控えは Provider・モデル・送信／外部リソース識別子を持ち、同 Provider ならモデル設定変更後も利用できます。Anthropic では結果が空、先頭行が不正な JSON・`custom_id` 欠落／非文字列・サイズ超過、または候補単位の `InvalidResponse` で判定できない候補があっても後続を調べ、一致が見つからず待機条件も外れた時点で不在を確定できなければ `Recovery::NotFound` を返さず `InvalidResponse` で終了します（`results_url` なしや 404／410 は結果回収不可のため不在扱いとします）。
- **状態確認（`poll`）**: バッチ詳細が HTTP 404／410 のとき、Anthropic は `BatchState::Ended(BatchEnd::Expired)` を返し、OpenAI はエラーを返します（別 Workspace の API キーへ切り替えた直後など認証先変更時は誤認に注意してください）。
- **結果回収と上限**: `results` は両 Provider で JSONL の構文エラーと `custom_id` の欠落・形式不正を検知します。全件取得の HTTP 206 と、OpenAI で `request_counts.completed > 0` にもかかわらず `output_file_id` がない場合は `InvalidResponse` です。不正行があっても残りの正常項目（OpenAI のエラーファイルを含む）を最後まで `sink` へ届けた上で `InvalidResponse` を返します（エラー前に届けた項目は有効で、再実行時は再配送され得ます）。JSONL を順次読み項目ごとに呼出し元スレッドへ渡します。上限は 1 行 16 MiB・ストリーム全体 1 GiB・本文受信待ち 60 秒・通信全体 10 分（同期 `sink` の処理時間を除く）、応答ヘッダ待ち 60 秒（入力ファイルアップロードと Anthropic バッチ送信は 10 分）。JSON 応答と各 JSONL 先頭で UTF-8 BOM を 1 回スキップし、認証付き結果 URL はベース URL と同一オリジンに限定します。
- **結果ファイル期限切れ時の挙動（`BatchResults::Expired`）**:
  - **OpenAI**: バッチ詳細取得自体が 404／410 の場合は `Expired` ではなくエラーを返します。出力ファイルまたはエラーファイル単位の取得が 404／410 を返した場合は、利用可能な残りのファイルの項目を最後まで回収して渡し、最終的に `BatchResults::Expired` を返します。
  - **Anthropic**: バッチ詳細取得が 404／410 の場合、または結果 URL がない場合は、1 件も渡さずに即座に `BatchResults::Expired` を返します（結果ストリーム取得時の 404／410 も `Expired`）。
- **外部リソース削除（`delete`）**: Anthropic は終了済みバッチ、OpenAI は入力・出力・エラーファイルが対象です。削除先が 404／410 でも削除済み扱いとします。OpenAI バッチ詳細自体が 404／410 の場合は控えにある入力ファイル削除で完了し、特定できない出力・エラーファイルは 72 時間期限で失効します。

### Embedding

- **接続先識別子**: 設定種別・整形済みエンドポイント・モデル・次元・最大字数の SHA-256（いずれかが変わると別接続先になり混在しません）。
- **応答検証**: 本数・インデックス・次元を全経路で検証します。`embed` と接続先確認は非有限値・ノルム 0 も応答不正にします。保存用 `embed_for_storage` は入力順で返し `core` が該当記録にのみ印を付けます（独自 `Embedder` の既定実装は `embed` を呼ぶ）。
- **送信と検索連携**: 問い合わせ・文書とも前置きなしで送信します。検索時は `Core::search` が登録照合後に検索語全体 1 件を送り、`query_vector_cache` 命中時は `Embedder` を呼びません。取消しは検索を打ち切り、その他失敗は `SemanticSearch::Failed` で字句結果を返します。
- **平文 HTTP**: LAN 内接続先向けに API キー付き平文 HTTP も許容します。公開接続先の HTTPS 確認は呼び出し側の責任です。

### 通信の規則と取消し

- **HTTP 規則**: リダイレクト非追従、自動再送なし（再試行判断は呼び出し側）、応答サイズ上限とタイムアウト設定、圧縮応答非要求（圧縮応答受信は不正扱い）、HTTP なしビルド切替えフラグなし。
- **取消しと実行スレッド**: 全操作は同期で `Cancel` を受け取り通信中でも打ち切ります。取消し失敗は Token 数を持たず使用量に記録しません。tokio 上では必ず `spawn_blocking` から呼びます（実行スレッドからの直接呼出しは panic）。

---

## 運用手順（バッチ再開・モデル変更・Vector運用）

### バッチの送信と再開

1. **起動・復元時の再開**: 処理中の Worker がいない起動・復元時に限り、`release_unbatched_llm_requests` でバッチに紐付いていない全リースを解放し、`list_llm_batches` の状態から再開します。OpenAI のバッチリース期限は処理 24 時間＋結果保持 72 時間に合わせて最低 96 時間に設定します。
2. **組立と登録**: `plan` と通常 `contents` をバッチ用に借り、`batch_overhead_bytes()` ＋各項目の `item_wire_bytes` が `max_bytes()` と Worker ソフト上限の両方に収まるよう詰めます。`begin_llm_batch` が返した有効項目のみ送信し、未使用項目は解放します。
3. **送信・回復**: 成功時は控えを `record_llm_batch_submitted` で保存します。送信結果不明時は終了時刻を `record_llm_batch_unknown_ended` で記録（送信中クラッシュで空なら再起動時刻を記録）し、既知の控えを除外して `recover` を繰り返します。未送信確定（`NotFound`）時は `finish_llm_batch` で解放します。判定不能による `InvalidResponse` が `LlmBatchView::expires_at` を過ぎても解消しない場合は、二重送信の可能性をログに記録して `finish_llm_batch` で閉じます。
4. **回収**: `poll` で終了（取消し・失敗含む）を確認したら `results` を読み、項目ごとに使用量記録（`abandoned` 項目も対象）と結果処理を行います（Scope 削除後の `UnknownScope` はスキップ、途中停止 `Stopped` は次回先頭から再開）。応答ありは `complete_llm_request` で保存し、`BatchItemError` の場合は `Authentication`（項目単位の HTTP 401／403 や `authentication_error`・`permission_error`・`invalid_api_key`）または `Retryable`（`ProviderError`/`Expired`/`Cancelled`）なら `fail_llm_request(..., None)` で解放、`Refused`・`InvalidResponse` は許可確認の上で `fail_llm_request(..., Some(max_invalid))` で回数計上します。`BatchResults::Expired` が返った場合も回収済み項目はそのまま処理し、次の削除手順へ進みます（未回収リースは `mark_llm_batch_deleting` で解放され次回以降に再処理されます）。
5. **削除と全体取消し**: 回収完了または結果期限切れでは `mark_llm_batch_deleting` → Provider の `delete` → `finish_llm_batch` の順に進めます。全体を取り消す場合は先に `mark_llm_batch_cancel_requested` を DB に記録してから `cancel_batch` を呼びます。

### プロンプト・生成を変えたとき

`core` はプロンプトや生成が変わっても公開済み知識を自動で作り直しません。古い知識の判定 API と再構築開始操作を提供し、移行範囲と時機は呼び出し側が決めます。

| 変えたもの | `core` で起きること |
| --- | --- |
| `plan`・`contents` のプロンプト | 途中状態・非公開 Claim は残り、次回準備は新プロンプトで続行。抽出済み・公開済みは作り直さない。`list_outdated_conversations` で検出し `rebuild_outdated_conversation` で作り直す |
| `entity` のプロンプト | 旧印で比べた組を持つ比較元が一覧に戻る（再保存まで現所属有効）。未処理に戻った組の相手が現所属プロフィールにいれば現所属も候補に出て、別選択／新規なら離脱する |
| `plan`・`contents` の生成 | 自動変化なし。`list_outdated_conversations` へ `AcceptedGenerators` を渡して検出する |
| `entity` の生成 | 自動変化なし。比べ直すには `reopen_entity_judgments` で判断の回を進める（挙動は `entity` プロンプト変更と同じ） |

#### 判断の回（`llm_judgment_round`）

`entity` は Scope ごとに判断の回を持ち、候補組の `compared_mark` は「プロンプト指紋＋判断の回」から計算します（[judge.rs](../../crates/memnive-core/src/llm/judge.rs)）。`reopen_entity_judgments` は回の 1 行だけを進めるため組数によらず高速です。`FailedTargets::Keep` は失敗印を残し、`Retry` は同一書込みで失敗印も外します（別書込みによる中断取り残し防止）。回進行前の札は印不一致で `Stale` になるため、呼び出し側は生成切替え後に回を進め、進行後は旧生成で呼びません。

#### 抽出の記録（`extraction_origin`）と古い会話の一覧

`complete_llm_request` が `plan`・`contents` の応答を保存（0 件応答・Section 作り直し含む）するたびに、段階・プロンプト指紋・リース時 `GeneratorId` の組（`llm_origin`、行自体は削除しない）を会話の `extraction_origin` へ記録します（`entity` は記録しない）。

- **古い会話の検出**: `list_outdated_conversations` は段階ごとの `AcceptedGenerators`（`None` はプロンプト指紋のみ比較、空一覧は `Invalid`）を受け取り、不一致の抽出記録を持つ会話（進行中含む）を最大 100 件返します（古い `llm_origin` 単位の索引走査のため Scope 会話数に依存せず、続き位置なしで作り直すたびに縮みます）。`rebuild_outdated_conversation` は書込み内で依然古いことを再確認してから作り直します（新しければ `None`）。予備生成も `AcceptedGenerators` に含めます（入力上限が違う場合はその上限で準備し直す）。

#### Worker の段階的移行・一括移行・再開手順

- **1 会話ずつ移行**: `list_outdated_conversations` → `rebuild_outdated_conversation` → 通常の `plan`/`contents` 実行。検索に出ない会話を 1 つに抑えるなら `plan`・`contents` 完了後に次会話へ進みます（元保存時刻は古いため待機時間は経過済み）。Scope 全体では全抽出後に `entity` をまとめ実行します。
- **選択会話／Scope 全体を一括移行**: `list_conversations`（[検索・読取り設計](search.md#会話取得書き出し)）で会話 ID を集め `rebuild_conversations` へ 1 回で渡します（1 件ずつ消すと残存旧知識が候補枠を取るため）。Scope 全体（合成 2,000 会話・Memory 約 1.4 万件で約 2 秒）は 1 書込みで全消去し、取消し・失敗時は全体ロールバックします。一覧読取り中の忘却で先頭が変わった会話が漏れた場合は、再一覧して `Done`／`Failed` 残存分を追加で渡します。
- **Vector・`entity`・事前検証**: 作り直した Claim・Entity の Vector を `run_vector_step` で保存し直し、`contents`・`plan` の仕事が空になってから `entity` を進めます（判断の回は進めない）。広げる前に少数会話で試します（作り直し後に失敗印が付くと旧知識は戻らないため）。

| 中断・異常のケース | 会話の状態 | 再開のしかた |
| --- | --- | --- |
| 作り直し直後に Worker 停止 | 旧知識は消え、残存 Memory は `plan` 貸出し可能 | 通常の LLM 実行を続行。`rebuild_conversation`／`rebuild_conversations` は再送しない（途中知識を再消去するため）。`rebuild_outdated_conversation` は古い記録がないため再送しても無操作 |
| 作り直し後の `plan`・`contents` に失敗印 | 知識なしのまま一覧・古い会話一覧から外れる | 理由をログ・通知し、必要なら入力上限を調整してから `clear_llm_failures` で解除して再試行。上限変更だけでは `llm_failure` が残り、貸出対象に戻らない |
| 予備生成で作り直した | 予備生成の記録を保持 | `AcceptedGenerators` に予備生成を含めていれば古い一覧に戻らない |

### Vector接続先の変更と運用

- **LLM 実行時の必須設定**: LLM を動かす構成では Embedding 接続先を必ず設定します。未設定時は `entity` を動かさず利用者へ通知します。
- **接続先切替えと下限再決定**: Worker は起動後と Vector の接続先の変更後に、`delete_vectors_except` で今の接続先以外の Vector を消します（消すものがなければ書き込まず、失敗したら次の機会にやり直します）。モデル変更時は cosine 分布が変わるため、検索の `min_similarity` と保存時の `VectorPolicy::entity_min_similarity` の両方を新モデルの実測で決め直します（出てほしい組／出てほしくない組の類似度分布を確認し、重なる場合は見逃しとノイズのどちらを抑えるかで選定）。

---

## 実装の入口

| 確認したい箇所 | 主な実装 |
| --- | --- |
| 逐次実行・チャンク分割・リース・保存 | [llm/step.rs](../../crates/memnive-core/src/llm/step.rs)、[llm/chunks.rs](../../crates/memnive-core/src/llm/chunks.rs)、[llm/request.rs](../../crates/memnive-core/src/llm/request.rs)、[llm/request_types.rs](../../crates/memnive-core/src/llm/request_types.rs) |
| バッチ永続状態・契約・HTTP 実装 | [llm/batch.rs](../../crates/memnive-core/src/llm/batch.rs)、[api/batch.rs](../../crates/memnive-core/src/api/batch.rs)、[api/generation/batch_http.rs](../../crates/memnive-core/src/api/generation/batch_http.rs)、[api/generation/batch_http/recovery.rs](../../crates/memnive-core/src/api/generation/batch_http/recovery.rs) |
| 公開操作・札・対象鍵・失敗サマリー | [llm.rs](../../crates/memnive-core/src/llm.rs)、[llm/ticket.rs](../../crates/memnive-core/src/llm/ticket.rs)、[llm/target.rs](../../crates/memnive-core/src/llm/target.rs)、[work_failures.rs](../../crates/memnive-core/src/work_failures.rs) |
| プロンプト・Schema・Markdown 整形 | [llm/prompt.rs](../../crates/memnive-core/src/llm/prompt.rs)、[llm/prompts/](../../crates/memnive-core/src/llm/prompts)、[llm/markdown.rs](../../crates/memnive-core/src/llm/markdown.rs)、[llm/validity.rs](../../crates/memnive-core/src/llm/validity.rs) |
| `plan`・`contents`・抽出と公開 | [llm/extraction.rs](../../crates/memnive-core/src/llm/extraction.rs)、[llm/plan.rs](../../crates/memnive-core/src/llm/plan.rs)、[llm/contents.rs](../../crates/memnive-core/src/llm/contents.rs) |
| `entity`・候補組・判断の回・抽出元 | [llm/entity.rs](../../crates/memnive-core/src/llm/entity.rs)、[llm/entity/input.rs](../../crates/memnive-core/src/llm/entity/input.rs)、[llm/entity/candidates.rs](../../crates/memnive-core/src/llm/entity/candidates.rs)、[llm/judge.rs](../../crates/memnive-core/src/llm/judge.rs)、[llm/origin.rs](../../crates/memnive-core/src/llm/origin.rs)、[llm/outdated.rs](../../crates/memnive-core/src/llm/outdated.rs) |
| Vector 実行・格納・類似度計算 | [vector.rs](../../crates/memnive-core/src/vector.rs)、[vector/step.rs](../../crates/memnive-core/src/vector/step.rs)、[vector/storage.rs](../../crates/memnive-core/src/vector/storage.rs)、[vector/math.rs](../../crates/memnive-core/src/vector/math.rs) |
| HTTP API 部品と使用量 | [api.rs](../../crates/memnive-core/src/api.rs)、[api/generation.rs](../../crates/memnive-core/src/api/generation.rs)、[api/embedding.rs](../../crates/memnive-core/src/api/embedding.rs)、[api/endpoint.rs](../../crates/memnive-core/src/api/endpoint.rs)、[api/transport.rs](../../crates/memnive-core/src/api/transport.rs)、[usage.rs](../../crates/memnive-core/src/usage.rs) |
