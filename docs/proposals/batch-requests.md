# `plan` と `contents` をバッチで送る（設計案）

- **作成日**: 2026-11-23
- **最終更新**: 2026-11-28（境界案 A として `memnive-core` 側の仕様に純化。`llm_batch`・`llm_retry_count` を `core` DB に一元化し、`memnive` 側運用・I/F 仕様を分離。13 章）
- **ステータス**: Core・HTTP 実装済み。実 API の検証結果は 9.2 にあります
- **関連文書**:
  - [知識グラフ構築時のLLM呼出し](../design/llm-execution.md)（「呼出しの流れ」「準備の札と指紋」）
  - [EmbeddingとLLMのAPIの部品](../design/api-clients.md)（「生成の要求」「通信の規則」）
  - [Workerの責務](../design/worker-responsibilities.md)（「LLMの実行」「忘却と作り直し」）
  - [生成モデルの設定の決め方](../evaluation/llm-model-settings.md)
  - [DBの設計](../design/database.md)
  - [Memoryと知識グラフのアーキテクチャ](../design/memory-and-knowledge-graph.md)
  - [過剰実装と判断した指摘一覧](../design/over-engineering.md)

## 目次

- [1. 背景](#1-背景)
- [2. 方針と責務境界](#2-方針と責務境界)
- [3. 確かめたこと](#3-確かめたこと)
- [4. `core` のリクエスト・バッチ状態管理](#4-core-のリクエストバッチ状態管理)
  - [4.1 表の構造](#41-表の構造)
  - [4.2 進行規則・自動失効・有効期限・部分失敗保護](#42-進行規則自動失効有効期限部分失敗保護)
  - [4.3 `core` の公開操作](#43-core-の公開操作)
- [5. 使用量の記録](#5-使用量の記録)
- [6. `api` のバッチのtrait](#6-api-のバッチのtrait)
  - [6.1 形](#61-形)
  - [6.2 Providerごとの実装](#62-providerごとの実装)
- [7. 呼び出し側（Worker）との契約](#7-呼び出し側workerとの契約)
- [8. Provider側に残るデータ](#8-provider側に残るデータ)
- [9. 採らなかった案と未決・対象外](#9-採らなかった案と未決対象外)
  - [9.1 採らなかった案](#91-採らなかった案)
  - [9.2 実 API での確認結果](#92-実-api-での確認結果2026-11-28)
  - [9.3 対象外と、確かめていないこと](#93-対象外と確かめていないこと)
- [10. 変更の一覧](#10-変更の一覧)
- [11. 文書の更新](#11-文書の更新)
- [12. テスト](#12-テスト)
- [13. 後からの変更](#13-後からの変更)

---

## 1. 背景

生成の費用のほとんどは `plan` にあります。`claude-haiku-5-5` の今の設定で、1回あたりの費用の見積もりは次のとおりです。

| 段階 | effort | 1回あたり | 割合（各1回ずつなら） |
| --- | --- | ---: | ---: |
| `plan` | `xhigh` | 約$0.0032 | 約75% |
| `contents` | `medium` | 約$0.0010 | 約22% |
| `entity`・`claim` | `medium` | 約$0.0001 | 約3% |

費用を下げる手は3つありましたが、残ったのはバッチだけです。

| 手 | 結果 |
| --- | --- |
| Haikuの `plan` のeffortを `medium` に下げる | 採れません。前の文で決まった名前を後のClaimに書かない誤りと、撤回のClaimの立場を誤る誤りが増えました（7入力を10回ずつで、70回中19回が不合格） |
| `gpt-6-luna` をFlexで呼ぶ | 採りません。単価はバッチと同じですが、Flexはベータの終了が予告されていて、新しいモデルには追加されません |
| バッチ | 同じモデルと同じ設定のまま、Tokenの単価が半分になります |

バッチが合うのは、急がない取込みです。`plan` は、最初の未処理のMemoryを保存してから待って始める使い方（今は24時間）が普通で、応答が数分〜数時間遅れても困りません。会話どうしは独立です。急ぐ呼出しは、逐次の経路に残します（7 章）。

## 2. 方針と責務境界

初期案の「札の直列化＋一覧カーソル＋Worker 側の予約表」を改め、**「`core` の一元的な状態管理（DB の唯一の持ち主）」** と **「`api`＋呼び出し側の配送・制御」** に責務を分けます（境界案 A）。逐次とバッチは配送手段が違うだけで、どちらも同じ `core` のリクエスト管理を通ります。

```text
[memnive-core] DB の唯一の持ち主 ＋ 純粋な HTTP 部品
  ・データ管理: extraction_draft / extraction_chunk / claim.chunk_index
               llm_request（逐次/バッチ区分・有効期限・状態）
               llm_batch（送信中〜削除待ちのバッチ控え・状態）
               llm_retry_count（連続失敗回数）、llm_usage.batch
  ・保証するもの: 対象とチャンクの排他、忘却/作り直し時の同一 TX 自動失効、
                 応答検証と保存、連続失敗上限での llm_failure 付与
  ・持たないもの: スケジューラ、リトライタイマー、ネットワーク制御、API キー、外部 I/F
  ・HTTP 部品:   Generator / BatchGenerator / HttpGenerator（DB 非接触）

[呼び出し側（Worker）] SQLite を持たない実行制御・運用ポリシー・外部 I/F
  ・認証・認可・設定、いつ何件を逐次/バッチで送るかのスケジューリング
  ・core の状態遷移 API と BatchGenerator を組み合わせて実行・回収・削除を駆動
```

| 項目 | 決めたこと |
| --- | --- |
| 目的 | 費用の削減と、逐次・バッチを通じた進行中リクエスト・バッチ状態の一元化 |
| Provider | `anthropic` と `openai` の両方に入れます |
| 対象の段階 | バッチで送るのは `plan` と通常 `contents`（`DraftOnly`）。`section_rebuild`・待たない `plan`・`entity`・`claim`・独自 `Generator` は逐次のまま、同じ `llm_request` で管理します |
| 会話のまとまり | 会話のまとまり単位で公開しつつ、ラウンド開始時に現行の切り方（`Generator::input_limit_bytes` 上限・Memory 単位優先・1 Memory 超過時のみ分割）で全チャンク（`0..K-1`）を事前分割します。バッチでは同一会話の複数チャンクを 1 バッチで並列送信でき（長い会話でも `plan` 1 往復＋`contents` 1 往復の最短 2 往復）、逐次では同じチャンク表から `chunk_index` 昇順に 1 件ずつ実行します |
| DB の唯一の持ち主 | `llm_batch`・`llm_request`・`llm_retry_count` も `core` の SQLite に置き、呼び出し側に 2 つ目の DB を作らせません |
| 破壊的変更と移行 | 未リリースのため、既存の `list_llm_work`・`prepare_llm_input`・`save_llm_response`・`mark_llm_failed`・`Ticket` は新しいリクエスト・バッチ管理 API へ置き換えます。DB マイグレーションは持ちません |

`memnive-core` に追加・変更する部品は次のとおりです。

| 部品 | 場所 | 役割 |
| --- | --- | --- |
| リクエスト・バッチ・リトライ状態管理 | `core`（`llm`・`schema.sql`・`delete`） | `extraction_chunk` による事前分割・並列貸出、`llm_request`・`llm_batch`・`llm_retry_count` の状態遷移、忘却時の自動失効、参照・キャンセル API |
| 使用量の `batch` 区分 | `core`（`usage`・`schema.sql`） | 記録と集計を逐次・バッチで分けられるようにします |
| バッチの trait と HTTP 実装 | `core`（`api`） | `BatchGenerator` と `HttpGenerator` の実装（送信・探し直し・状態・結果・取消し・削除） |

接続の確かめ（`probe`）や、呼び出し側が独自に `Generator` を実装する仕組みはそのままです。

## 3. 確かめたこと

2026-11-23 に、両方の Provider へ確認用の小さなバッチを送りました。本文は `HttpGenerator` が組み立てるものと同じ形で、`plan` の指示文と、評価用の入力 6 件を使いました。

| 確かめたこと | `anthropic`（`claude-haiku-5-5`・`xhigh`） | `openai`（`gpt-6-luna`・`medium`） |
| --- | --- | --- |
| 構造化出力 | 6件とも正しいJSON | 6件とも正しいJSON |
| effortの指定 | 通ります | 通ります |
| 終了までの時間 | 約6分 | 約4.5分 |
| キャッシュ（5分のまま） | 6件中5件で命中 | 6件中5件で命中 |
| 使用量 | 1件ごとに返ります。`service_tier` が `batch` です | 1件ごとに返ります。`service_tier` は `default` で、バッチの印はありません |
| 結果の順 | 送った順と違いました | 送った順でした（保証はありません） |
| 不正なeffortの1件 | 作成は通り、結果の中でその1件だけが `errored`（`invalid_request_error`）になります | 作成は通り、その1件だけがエラーファイルに入ります（`status_code` が400） |
| 作成直後の取消し | 約30秒で終了し、結果は `canceled` です | 約10分で `cancelled` になり、ファイルは作られず、使用量は0です |
| 処理が始まった後の取消し | 確かめていません | 約10分で `cancelled` になり、エラーファイルが作られます。各件は `batch_cancelled` で、使用量は0です |
| 削除 | `DELETE` の後は、バッチも結果も404です | 入力・出力・エラーのファイルは消せて、404になります。バッチの記録（件数や使用量）は残ります |

あわせて、次のことが分かりました。

- **`anthropic` の `custom_id`** は、`^[a-zA-Z0-9_-]{1,64}$` です。65文字と、`:` や `/` を含むIDは、作成のときに400で断られます。
- **`openai` の入力ファイル** は、何も指定しないと30日残ります。上げるときに期限（`expires_after`）を指定できますが、24時間ちょうどでは、バッチの作成が「期限が短すぎる」で失敗します。25時間は通りました。
- **`openai` の出力ファイル** は、何も指定しないと30日残ります。バッチの作成のときに `output_expires_after` で24時間を指定すると、出力ファイルの期限がそのとおりになりました。1時間の指定も受理されました。エラーファイルの期限が同じ指定に従うかは、確かめていません。
- **`openai` は、処理中のバッチの入力ファイルの削除を受け付けます。** そのバッチがその後どう進むかは、確かめていません。
- **終了までの時間は、当てになりません。** `openai` の小さな要求3件のバッチが、約15分たっても1件も終わっていませんでした。

確かめたのは、APIの上での動きです。品質が同期の呼出しと同じかどうかは、6件では裏付けられません。モデルと設定が同じであることを根拠にしています。`DELETE` の後に、Providerの内部でいつ消えるかも、確かめられません。

## 4. `core` のリクエスト・バッチ状態管理

### 4.1 表の構造

`core` の SQLite に、事前分割した抽出チャンク表（`extraction_chunk`）、進行中・回収待ちのリクエスト表（`llm_request`）、送信済みバッチ表（`llm_batch`）、連続失敗回数表（`llm_retry_count`）を置きます。どれも一時的な作業状態のみを保持し、完了・削除で消して墓標は残しません。

```sql
-- 1 会話 1 行の抽出ラウンド（既存の線形カーソル列・revision は置換）
CREATE TABLE extraction_draft (
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    group_id BLOB NOT NULL CHECK (length(group_id) = 16),
    draft_id BLOB NOT NULL UNIQUE CHECK (length(draft_id) = 16),
    max_input_row_id INTEGER NOT NULL CHECK (max_input_row_id >= 1),
    phase TEXT NOT NULL CHECK (phase IN ('plan', 'contents')),
    input_limit_bytes INTEGER NOT NULL CHECK (input_limit_bytes > 0),
    PRIMARY KEY (scope_id, group_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE extraction_chunk (
    chunk_row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    group_id BLOB NOT NULL CHECK (length(group_id) = 16),
    stage TEXT NOT NULL CHECK (stage IN ('plan', 'contents')),
    chunk_index INTEGER NOT NULL CHECK (chunk_index >= 0),
    status TEXT NOT NULL CHECK (status IN ('pending', 'done')),
    oversized INTEGER NOT NULL CHECK (oversized IN (0, 1)),
    FOREIGN KEY (scope_id, group_id) REFERENCES extraction_draft(scope_id, group_id),
    UNIQUE (scope_id, group_id, stage, chunk_index)
) STRICT;

-- チャンクごとの対象 ID リスト
-- extraction_chunk_memory(chunk_row_id, position, input_row_id, start_char, end_char)
-- extraction_chunk_claim(chunk_row_id, position, claim_row_id, short_id_number)

CREATE TABLE llm_batch (
    submission_id BLOB PRIMARY KEY CHECK (length(submission_id) = 16),
    provider_id TEXT NOT NULL CHECK (length(provider_id) BETWEEN 1 AND 256),
    model_id TEXT NOT NULL CHECK (length(model_id) BETWEEN 1 AND 256),
    state TEXT NOT NULL CHECK (state IN ('unknown', 'submitted', 'deleting')),
    cancel_requested INTEGER NOT NULL CHECK (cancel_requested IN (0, 1)),
    receipt BLOB,
    started_at INTEGER NOT NULL CHECK (started_at >= 0),
    ended_at INTEGER CHECK (ended_at IS NULL OR ended_at >= 0),
    expires_at INTEGER NOT NULL CHECK (expires_at >= started_at),
    CHECK ((state = 'unknown') = (receipt IS NULL))
) STRICT, WITHOUT ROWID;

CREATE TABLE llm_request (
    request_id BLOB PRIMARY KEY CHECK (length(request_id) = 16),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    stage TEXT NOT NULL CHECK (stage IN ('plan', 'contents', 'entity', 'claim')),
    target_key BLOB NOT NULL CHECK (length(target_key) = 32),
    chunk_index INTEGER NOT NULL CHECK (chunk_index >= 0),
    chunk_row_id INTEGER REFERENCES extraction_chunk(chunk_row_id),
    batch INTEGER NOT NULL CHECK (batch IN (0, 1)),
    submission_id BLOB REFERENCES llm_batch(submission_id),
    call_id BLOB NOT NULL UNIQUE CHECK (length(call_id) = 16),
    status TEXT NOT NULL CHECK (status IN ('active', 'abandoned', 'processed')),
    prompt_fingerprint BLOB NOT NULL CHECK (length(prompt_fingerprint) = 32),
    input_format_revision INTEGER NOT NULL CHECK (input_format_revision >= 1),
    input_limit_bytes INTEGER NOT NULL CHECK (input_limit_bytes > 0),
    generator_id BLOB NOT NULL CHECK (length(generator_id) = 32),
    work_hash BLOB NOT NULL CHECK (length(work_hash) = 32),
    created_at INTEGER NOT NULL CHECK (created_at >= 0),
    expires_at INTEGER NOT NULL CHECK (expires_at >= created_at),
    CHECK (batch = 1 OR submission_id IS NULL),
    CHECK (status = 'active' OR (submission_id IS NOT NULL AND chunk_row_id IS NULL))
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX llm_request_active_target
    ON llm_request(stage, scope_id, target_key, chunk_index)
    WHERE status = 'active';
CREATE INDEX llm_request_by_batch ON llm_request(submission_id) WHERE submission_id IS NOT NULL;
CREATE INDEX llm_request_by_scope ON llm_request(scope_id);
CREATE INDEX llm_request_by_expiry ON llm_request(expires_at) WHERE status = 'active';

CREATE TABLE llm_retry_count (
    stage TEXT NOT NULL CHECK (stage IN ('plan', 'contents', 'entity', 'claim')),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    target_key BLOB NOT NULL CHECK (length(target_key) = 32),
    chunk_index INTEGER NOT NULL CHECK (chunk_index >= 0),
    work_hash BLOB NOT NULL CHECK (length(work_hash) = 32),
    generator_id BLOB NOT NULL CHECK (length(generator_id) = 32),
    failures INTEGER NOT NULL CHECK (failures >= 1),
    PRIMARY KEY (stage, scope_id, target_key, chunk_index)
) STRICT, WITHOUT ROWID;
```

- **`batch` 列（必須）**: `0` が逐次リクエスト、`1` がバッチリクエストを表します。進行中のリクエストが逐次とバッチのどちらで処理されているかを DB から直接判定でき、状態参照や起動時の未バッチリース解放（`release_unbatched_llm_requests`）に使います。
- **排他の保証と `llm_request.status` の寿命**:
  - 部分一意索引 `llm_request_active_target`（`WHERE status = 'active'`）により、1 会話の複数チャンクを並列貸出しつつ、同一チャンクの二重割当てを DB レベルで禁止します。
  - **逐次行**（`submission_id IS NULL`）は常に `'active'` のみ存在し、完了・失敗・取消し・忘却・期限切れで即削除します。
  - **バッチ所属行**（`submission_id IS NOT NULL`）は対象枠を占有する間 `'active'` です。忘却・作り直し・手動キャンセル・期限切れ時は `status = 'abandoned'` へ遷移し、`chunk_row_id` と段階別の子表行を消去して対象枠を即座に空けつつ（次の新しい `'active'` 行を作れるようにしつつ）、結果回収時の使用量記録用 `call_id`・メタデータを保持します。結果処理が済んだ行は `'processed'` となり、Provider 削除後の `finish_llm_batch` で `llm_batch` と配下の `llm_request` を一括削除します。
  - `delete_scope` の sweeper が隠し Scope の `llm_request` を削除した場合も、結果回収時に存在しない `request_id` はスキップして `llm_batch` の削除まで進めます。
- **`llm_retry_count` 表**: バッチの長時間実行や再起動をまたぐ連続 `Invalid` / `Refused` 回数を、`complete_llm_request` / `fail_llm_request` と同一トランザクションで原子的に数えます。当該チャンクが `Saved`・`Published` になったとき、および `forget`・`rebuild`・`clear_scope`・`delete_scope`・`clear_llm_failures` のときに自動で削除します。
- **`claim.chunk_index` 列**: `claim` 表に `chunk_index INTEGER` を追加します。順不同のバッチ応答で後のチャンクが先に保存されても、`contents` の分割時に `ORDER BY chunk_index, row_id` で読むことで会話の時系列順を保ちます。
- **チャンク表と子表の役割分担**:
  - **`plan`・通常 `contents`**: 対象 ID の順序付きリスト（`extraction_chunk_memory`・`extraction_chunk_claim`）は `extraction_chunk` 側が持ち、`llm_request.chunk_row_id` で参照することで子表の二重持ちをなくします。
  - **`section_rebuild`（`contents`）**: 対象 Section は `target_key` から復元します。子表には Claim の行番号と順序を保存します。保存時は組の入力を再構築し、上限に収まったかも含めて入力の指紋を照合します。
  - **`entity` 用子表**: 比較元の Entity ID、復元 ID（`restore_id`）、比較元の所属、準備時の判断の印、比較元最大組行番号、入力に載せた候補プロフィール（当たった組・相手所属・プロフィール名版・表示メンバー）と比較元 Claim を保持します。失効用の参照には、表示の有無にかかわらず各候補プロフィール名の作成元 Entity も含めます。
  - **`claim` 用子表**: 調査元と入力に含めた候補（上限超過時は先頭）の Claim 行番号を保持します。準備時の判断の印は入力の指紋に含めます。

### 4.2 進行規則・自動失効・有効期限・部分失敗保護

- **段階の進行（事前分割と並列貸出・会話単位公開）**:
  1. **`plan`（事前分割）**: 現行設計にはチャンク間の「持ち越し」がないため、最初の `lease_llm_requests` で `max_input_row_id` を固定し、現行の切り方（`input_limit_bytes` ベース・Memory 単位優先・1 Memory 超過時のみ分割）で全 `plan` チャンク `0..K-1` を一気に事前分割して `extraction_draft`・`extraction_chunk`・`extraction_chunk_memory` を作成します（以降に保存された `row_id > max_input_row_id` の Memory は次ラウンドへ回ります）。バッチ（`limit > 1`）では 1 会話から `pending` かつ未貸出のチャンクを複数まとめて並列貸出でき、逐次（`limit = 1, batch = false`）では `chunk_index` 昇順に 1 件ずつ借ります。
  2. **`plan` 完了と `contents` への遷移**: `plan` チャンクの保存時は `claim.chunk_index` を記録してそのチャンクを `done` にします。最後の `pending` チャンクが `done` になったとき、全チャンク合計で Claim が 0 件なら即 `publish_group`（`Published`）し、1 件以上なら `extraction_draft.phase = 'contents'` へ遷移（`Saved`）します。
  3. **`contents`（事前分割と公開）**: 次の `contents` 貸出時に `ORDER BY chunk_index, row_id` で Claim を読み、`contents` の `input_limit_bytes` で `contents` チャンク `0..M-1`（`extraction_chunk`・`extraction_chunk_claim`）を事前分割します（忘却後の `section_rebuild` は優先して貸し出し、呼び出し側は `SectionRebuildOnly` / `DraftOnly` / `All` で選別できます）。各 `contents` チャンクは独立した `section` を作って順不同に保存し、最後の `pending` チャンクが `done` になった時点で `publish_group` を実行し、`extraction_draft`・`extraction_chunk` を削除します。
  4. **`entity` / `claim`**: 公開済み知識を持ち Vector が揃っている Scope について、未処理の組があり進行中リクエストがない対象から発行します。Vector が揃っていない判定対象あり Scope は `waiting_for_vectors` で返します。
- **抽出途中の `input_limit_bytes`（モデル）変更**:
  - 未完了の `extraction_draft` に `'active'` な `llm_request` が **0 件** の状態で、記録済みの `input_limit_bytes` と異なる上限の `lease_llm_requests` が呼ばれた場合は、未完了ラウンド（未公開 Claim・Topic・Entity・Section と `extraction_chunk`・`extraction_draft`）を破棄して新しい上限で切り直します。`'active'` な旧リクエストが残っている間は破棄しません。
- **部分失敗時の `llm_failure` 保護**:
  - 同一バッチで送った複数チャンクのうち、あるチャンクが失敗印（`llm_failure`）を付けた直後に別チャンクの成功応答が返った場合、成功チャンク自体は無駄にせず `done` として保存します。ただし **単一チャンクの成功では `llm_failure` を消さず、その段階の全チャンクが `done` になったとき（または `clear_llm_failures`・`forget`・`rebuild`）のみ `llm_failure` を消します**。これにより失敗チャンクが隠れず、`clear_llm_failures` 後は未完了チャンクだけが再実行されます。
- **同一トランザクションでの自動失効**:
  - `forget`・`rebuild_conversation`・`rebuild_topic`・`clear_scope`・`delete_scope`・`reopen_llm_judgments` は、データ変更と同じ書込みトランザクション内で該当する `'active'` な `llm_request` を失効させます（逐次行・未バッチ行は即削除、バッチ所属行は `status = 'abandoned'` 化＋`chunk_row_id` と子表を削除）。あわせて影響した `llm_retry_count` も削除します。
  - 具体的には、`forget` は影響した会話の全チャンクの `llm_request` と `extraction_chunk`・`extraction_draft`、影響した `section_rebuild` の `contents`、削除された Claim/Entity が関わる `entity`/`claim` を破棄し、`rebuild_conversation`/`rebuild_topic` は対象会話の全段階、`clear_scope`/`delete_scope` は対象 Scope の全件、`reopen_llm_judgments` は対象 Scope・段階の行を失効させます。
  - これにより忘却・作り直しの直後から新しいリクエストが即座に借りられるようになり、直前に送信済みだった古い応答が後から戻っても確実に `Stale` として破棄されます。
- **有効期限と整合検査**:
  - `expires_at <= now` となった `'active'` 行は、次回の `lease_llm_requests`（および参照・完了・失敗操作）で期限切れとして自動失効します（逐次は削除、バッチ所属は `abandoned` 化）。なおバッチリクエストの `ttl_ms` / `expires_at` は、Provider の最大処理時間＋結果保持期間（OpenAI なら 24 時間＋72 時間＝ 96 時間以上）に合わせて設定する契約とします（早期打切り時は `cancel_llm_request` で明示解放できます）。
  - `complete_llm_request` は、`request_id` が存在しない・`'abandoned'` または期限切れである・`prompt_fingerprint` または `input_format_revision` が現在のビルドと異なる・元データや比較照合と食い違っている場合、進行中行を片づけた上で（バッチ所属なら `'processed'`、逐次なら削除）`CompleteLlmOutcome::Stale` を返し、知識グラフには何も保存しません。すでに `'processed'` の場合は `AlreadyProcessed` を返します。
  - `complete_llm_request` が `Saved`・`Published`・`Invalid`・`MarkedFailed` を返したとき、バッチ所属行は `status = 'processed'` にし（`chunk_row_id` と子表を消去）、逐次行は削除します。
- **`INPUT_FORMAT_REVISION`（入力整形と応答解釈の版）**:
  - `core` が定数 `INPUT_FORMAT_REVISION` を持ち、入力の Markdown 整形または応答パースの規則を変更したときに上げます（入力の整形を固定するテストで変更を検知します）。`core` の入れ替え前に発行されたリクエストは版不一致により `Stale` となり、古い整形に対する応答を新しい解釈の簡易 ID で誤保存する事故を防ぎます。
- **`work_hash`（失敗回数カウント用の安定ハッシュ）**:
  - 初回の `plan` では DB 全体の最大の `row_id` を `max_input_row_id` として記録しますが、別 Scope や別会話へ Memory が保存されるたびにこの値は動きます。
  - そのため、`llm_retry_count` で連続失敗を判定する `work_hash`（32 バイト）は `max_input_row_id` を含めず、`(stage, scope_id, target_key, チャンクの対象IDと文字範囲・内容ハッシュ, prompt_fingerprint, input_format_revision, input_limit_bytes, generator_id)` から計算します。同じ会話の並列チャンクどうしでもチャンクごとに固有かつ安定した値を持ち、別会話の保存で値が変わらず、入力や生成設定が変われば別の `work_hash` になります。

### 4.3 `core` の公開操作

既存の `list_llm_work`・`prepare_llm_input`・`save_llm_response`・`mark_llm_failed`・`Ticket` は廃止し、次の操作に置き換えます。

```rust
/// Identifies one leased LLM request in `core` (16-byte UUID).
pub struct RequestId([u8; 16]);

/// Which `contents` work to lease.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ContentsWorkKind {
    /// Both `section_rebuild` (first) and finished `plan` groups.
    #[default]
    All,
    /// Only finished `plan` groups (for batch ingestion).
    DraftOnly,
    /// Only `section_rebuild` work left by forgetting (for sequential repair).
    SectionRebuildOnly,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaseLlmRequests<'a> {
    pub query: LlmWorkQuery,
    pub scope_ids: &'a [ScopeId],
    /// `false` for sequential execution, `true` for batch delivery.
    pub batch: bool,
    pub input_limit_bytes: u32,
    pub generator_id: GeneratorId,
    /// Maximum number of requests to lease (1..=100).
    pub limit: u32,
    /// Lease lifetime in milliseconds (> 0).
    pub ttl_ms: i64,
    /// For `Plan`: only lease groups whose `first_pending_saved_at <= cutoff`.
    pub plan_ready_before: Option<i64>,
    /// Filter for `Contents`; ignored for other stages. Batch delivery treats
    /// `All` as `DraftOnly` and rejects `SectionRebuildOnly`.
    pub contents_kind: ContentsWorkKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeasedLlmRequests {
    pub requests: Vec<LeasedLlmRequest>,
    pub waiting_for_vectors: Vec<ScopeId>,
    /// Earliest `first_pending_saved_at` among pending `Plan` work not yet leased, if any.
    pub next_ready_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeasedLlmRequest {
    pub request_id: RequestId,
    /// Caller-agnostic ID assigned at lease time for idempotent `record_llm_usage`.
    pub call_id: CallId,
    pub scope_id: ScopeId,
    pub stage: Stage,
    pub target_key: TargetKey,
    pub chunk_index: u32,
    pub chunk_count: u32,
    pub batch: bool,
    pub work_hash: [u8; 32],
    pub expires_at: i64,
    /// `None` when the minimum input exceeds `input_limit_bytes`.
    pub request: Option<LlmRequest>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompleteLlmOutcome {
    Saved,
    Published,
    Stale,
    Invalid,
    /// Consecutive invalid replies reached `max_invalid` and `llm_failure` was marked.
    MarkedFailed,
    AlreadyProcessed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailLlmOutcome {
    Released,
    MarkedFailed,
    Stale,
    AlreadyProcessed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LlmBatchState {
    Unknown,
    Submitted,
    Deleting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LlmRequestStatus {
    Active,
    Abandoned,
    Processed,
}

pub struct BeginLlmBatch<'a> {
    pub submission_id: SubmissionId,
    pub provider_id: &'a str,
    pub model_id: &'a str,
    pub request_ids: &'a [RequestId],
    pub started_at: i64,
    pub expires_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveLlmRequest {
    pub request_id: RequestId,
    pub call_id: CallId,
    pub scope_id: ScopeId,
    pub stage: Stage,
    pub target_key: TargetKey,
    pub chunk_index: u32,
    pub chunk_count: u32,
    pub batch: bool,
    pub submission_id: Option<SubmissionId>,
    pub generator_id: GeneratorId,
    pub created_at: i64,
    pub expires_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmBatchItemView {
    pub request_id: RequestId,
    pub call_id: CallId,
    pub scope_id: ScopeId,
    pub stage: Stage,
    pub target_key: TargetKey,
    pub chunk_index: u32,
    pub generator_id: GeneratorId,
    pub status: LlmRequestStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmBatchView {
    pub submission_id: SubmissionId,
    pub provider_id: String,
    pub model_id: String,
    pub state: LlmBatchState,
    pub cancel_requested: bool,
    pub receipt: Option<Vec<u8>>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub expires_at: i64,
    pub items: Vec<LlmBatchItemView>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmWorkStatus {
    pub pending_unleased: u64,
    pub active_requests: u64,
    pub waiting_for_vectors: Vec<ScopeId>,
    pub earliest_pending_saved_at: Option<i64>,
}

impl Core {
    pub fn lease_llm_requests(
        &self,
        spec: &LeaseLlmRequests<'_>,
        cancel: &Cancel,
    ) -> Result<LeasedLlmRequests>;

    /// Validates, stores, updates `llm_retry_count`, and marks/deletes the request in one TX.
    /// Pass `max_invalid = None` when the caller refused admission so no failure mark is added.
    pub fn complete_llm_request(
        &self,
        request_id: RequestId,
        response: &str,
        generator_id: GeneratorId,
        max_invalid: Option<u32>,
        cancel: &Cancel,
    ) -> Result<CompleteLlmOutcome>;

    /// Releases the request (e.g. oversized `request: None`, Provider `Refused`, or `Retryable`).
    /// Increments `llm_retry_count` and marks `llm_failure` when `max_invalid` is `Some(n)`.
    pub fn fail_llm_request(
        &self,
        request_id: RequestId,
        max_invalid: Option<u32>,
        cancel: &Cancel,
    ) -> Result<FailLlmOutcome>;

    /// Releases one active request (deletes sequential rows; marks batched rows `abandoned`).
    pub fn cancel_llm_request(&self, request_id: RequestId, cancel: &Cancel) -> Result<bool>;

    /// Deletes all `llm_request` rows with `submission_id IS NULL` (crashed sequential or
    /// unsubmitted batch leases). Called on startup / after restore.
    pub fn release_unbatched_llm_requests(&self, cancel: &Cancel) -> Result<u64>;

    /// Atomically creates `llm_batch(state = 'unknown')` and attaches only the `request_ids`
    /// that are still `active`, `batch = 1`, and unattached. Returns the attached IDs.
    pub fn begin_llm_batch(
        &self,
        spec: &BeginLlmBatch<'_>,
        cancel: &Cancel,
    ) -> Result<Vec<RequestId>>;

    pub fn record_llm_batch_submitted(
        &self,
        submission_id: SubmissionId,
        receipt: &[u8],
        cancel: &Cancel,
    ) -> Result<bool>;

    pub fn record_llm_batch_unknown_ended(
        &self,
        submission_id: SubmissionId,
        ended_at: i64,
        cancel: &Cancel,
    ) -> Result<bool>;

    /// Marks `cancel_requested = 1` and turns all attached `active` items into `abandoned`.
    pub fn mark_llm_batch_cancel_requested(
        &self,
        submission_id: SubmissionId,
        cancel: &Cancel,
    ) -> Result<bool>;

    /// Marks all remaining un-processed items as `processed`/`abandoned` and sets `deleting`.
    pub fn mark_llm_batch_deleting(
        &self,
        submission_id: SubmissionId,
        cancel: &Cancel,
    ) -> Result<bool>;

    /// Deletes the `llm_batch` row and all attached `llm_request` rows once cleaned up.
    pub fn finish_llm_batch(&self, submission_id: SubmissionId, cancel: &Cancel) -> Result<bool>;

    /// Lists active in-flight requests (`batch` indicates sequential vs batch).
    pub fn list_active_llm_requests(
        &self,
        scope_ids: &[ScopeId],
        cancel: &Cancel,
    ) -> Result<Vec<ActiveLlmRequest>>;

    /// Lists all persisted batches (`unknown`, `submitted`, `deleting`) and their items.
    pub fn list_llm_batches(&self, cancel: &Cancel) -> Result<Vec<LlmBatchView>>;

    /// Reads pending/active counts and Vector readiness without leasing anything.
    pub fn llm_work_status(
        &self,
        query: LlmWorkQuery,
        scope_ids: &[ScopeId],
        cancel: &Cancel,
    ) -> Result<LlmWorkStatus>;
}
```

- **並列貸出**: `lease_llm_requests` は 1 つの会話から未完了・未貸出のチャンクを `chunk_index` の順に `limit` の範囲内で複数まとめて返せます（`limit = 1` の逐次実行では先頭の未完了チャンク 1 件だけを返します）。
- **入力上限を超えた対象（`request: None`）**: `lease_llm_requests` は `llm_request` に `'active'` 行を作った上で `request: None` を返します（`plan` の場合は `max_input_row_id` も固定済み）。呼び出し側は送ってよいかの確認（`admit`）に通ったら `fail_llm_request(request_id, Some(1))` で即失敗印を付け、拒まれたら `cancel_llm_request(request_id)`（または `fail_llm_request(request_id, None)`）で印を付けずに解放します。
- **`Core::run_llm_step` の位置づけ**: テストや単純な同期呼び出し向けに残す場合も、`lease_llm_requests(batch = false, limit = 1)` → `generate` → `record_llm_usage(batch = false)` → `complete_llm_request` / `fail_llm_request` を呼ぶ薄いラッパーとして実装します。
- **`list_outdated_conversations`・`rebuild_outdated_conversation`・`reopen_llm_judgments`・`clear_llm_failures`**: 既存の API はそのまま残ります（`clear_llm_failures` は該当 Scope・段階の `llm_retry_count` も削除します）。

## 5. 使用量の記録

`llm_usage` に、バッチで送った呼出しかどうかの列を足します。

```sql
batch INTEGER NOT NULL CHECK (batch IN (0, 1)),
```

- **`LlmUsageRecord` と `LlmUsageSummary` に `batch: bool` を足します。** `openai` の応答にはバッチの印がないため、Provider の返す値ではなく、呼び出し側（`llm_request.batch` に対応する値）が渡します。集計（`llm_usage`）も `batch` ごとに分け、単価半額のバッチと通常単価の逐次を混ぜずに費用を出せるようにします。
- **1件ごとに記録します。** `started_at` は送信時刻、`duration_ms` は送信からその項目の結果を読むまでの時間です（再起動をまたぐ時計の逆行に備え飽和減算します）。結果の到着が最大 24 時間以上遅れるため、過去期間の `llm_usage` 集計は結果回収後に後から増えることがあります。
- **結果（`LlmCallResult`）**:
  - 応答を受け取れていれば、`complete_llm_request` が `Stale`・`Invalid`・`MarkedFailed` を返しても `Completed` として記録します（同期経路と同じ）。
  - 取消し（`BatchItemEnd::Cancelled`）で戻った項目は記録しません（同期経路の規則と同じ）。
  - それ以外の項目失敗（`Refused`・`ProviderError`・`Expired`・`InvalidResponse` 等）は、Token 数が `None` であっても `Failed` として記録し、Provider が Token 数を返していれば併せて記録します。
- **制約と移行**: `anthropic` のキャッシュ書込み Token 数は引き続き入力 Token 数に加算しており、書込み単価の違いは別欄なしでは再現できません（9.3）。未リリースのためスキーマ移行は持たず、変更前の DB・バックアップは開けなくなります（[DBの設計](../design/database.md)）。

## 6. `api` のバッチのtrait

### 6.1 形

```rust
/// Sends generation requests as a Provider batch and collects the replies later.
pub trait BatchGenerator: Send + Sync {
    /// The Provider identifier recorded with LLM usage (1 to 256 scalars).
    fn provider_id(&self) -> &str;

    /// The model identifier recorded with LLM usage (1 to 256 scalars).
    fn model_id(&self) -> &str;

    /// The same value as [`Generator::input_limit_bytes`] of the synchronous path.
    fn input_limit_bytes(&self, stage: Stage) -> u32;

    /// The same value as [`Generator::generator_id`] of the synchronous path.
    fn generator_id(&self, stage: Stage) -> GeneratorId;

    /// Provider hard limit on requests per batch.
    fn max_items(&self) -> usize;

    /// Provider hard limit on wire payload bytes per batch.
    fn max_bytes(&self) -> usize;

    /// Fixed bytes per nonempty batch, in addition to the sum of item sizes.
    fn batch_overhead_bytes(&self) -> usize { 0 }

    /// Validates an item and returns its wire size including one separator.
    fn item_wire_bytes(&self, item: &BatchItem<'_>) -> Result<usize, BatchRefusal>;

    /// Checks the items as [`Self::submit`] does, without sending anything.
    fn check(&self, items: &[BatchItem<'_>]) -> Result<(), BatchRefusal>;

    /// Sends the items as one batch and returns the receipt to keep.
    fn submit(
        &self,
        submission: SubmissionId,
        items: &[BatchItem<'_>],
        cancel: &Cancel,
    ) -> Result<BatchReceipt, SubmitError>;

    /// Looks for the batch of a submission whose outcome was not learned.
    fn recover(
        &self,
        query: &RecoveryQuery<'_>,
        cancel: &Cancel,
    ) -> Result<Recovery, ApiError>;

    /// Whether the batch has ended, and how.
    fn poll(&self, receipt: &BatchReceipt, cancel: &Cancel) -> Result<BatchState, ApiError>;

    /// Streams results of an ended batch to `sink`, in no particular order.
    /// Runs `sink` outside the HTTP runtime so `sink` may perform blocking DB writes.
    fn results(
        &self,
        receipt: &BatchReceipt,
        sink: &mut dyn FnMut(BatchResult) -> std::ops::ControlFlow<()>,
        cancel: &Cancel,
    ) -> Result<BatchResults, ApiError>;

    /// Asks the Provider to stop a batch that has not ended.
    fn cancel_batch(&self, receipt: &BatchReceipt, cancel: &Cancel) -> Result<(), ApiError>;

    /// Deletes what the Provider keeps of an ended batch. Deleting twice succeeds.
    fn delete(&self, receipt: &BatchReceipt, cancel: &Cancel) -> Result<(), ApiError>;
}

/// The caller's random ID for one batch submission (16-byte UUID).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SubmissionId([u8; 16]);

pub struct BatchItem<'a> {
    /// The `RequestId` issued by `core`, unique in the batch.
    pub request_id: RequestId,
    pub request: &'a LlmRequest,
}

/// What the caller keeps to poll, collect, cancel and delete a batch.
/// `to_bytes` and `from_bytes` convert it for storage. It holds no secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchReceipt { /* private: provider/format, model_id, submission, batch_id, input_file_id */ }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchRefusal {
    Empty,
    TooManyItems,
    TooLarge,
    DuplicateKey,
    InputLimitMismatch,
    InvalidSchema,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitError {
    /// Cancelled before sending, or the Provider refused the batch (4xx). Nothing is left there.
    NotSent(ApiError),
    /// The items break a limit or schema rule; nothing was sent.
    Refused(BatchRefusal),
    /// The Provider may have accepted the batch (or cleanup failed). Use [`BatchGenerator::recover`].
    Unknown(ApiError),
}

/// Search window and exclusions for [`BatchGenerator::recover`].
pub struct RecoveryQuery<'a> {
    pub submission: SubmissionId,
    /// When `submit` started, in UTC Unix milliseconds.
    pub started_at: i64,
    /// When `submit` returned `Unknown` (or caller startup time after a crash), in UTC Unix milliseconds.
    pub ended_at: i64,
    /// Receipts of other batches already known, to avoid `NotYetKnown` livelocks.
    pub exclude: &'a [&'a BatchReceipt],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recovery {
    Found(BatchReceipt),
    /// No batch of this submission exists.
    NotFound,
    /// A batch that is still running (or not yet listed) may be this submission's. Ask again later.
    NotYetKnown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchState { Running, Ended(BatchEnd) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchEnd { Completed, Failed, Expired, Cancelled }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchResults {
    /// Reached the end of the Provider's results. Any missing item had no result.
    Complete,
    /// `sink` returned `ControlFlow::Break(())`; do not delete the batch yet.
    Stopped,
    /// The Provider's result file/endpoint expired (404/410) before collection.
    Expired,
}

pub struct BatchResult {
    pub request_id: RequestId,
    pub outcome: Result<BatchReply, BatchItemError>,
}

/// A reply without the generator ID; the caller keeps the ID recorded on `llm_request`.
pub struct BatchReply {
    pub text: String,
    pub usage: TokenUsage,
    pub stop_reason: Option<String>,
}

pub enum BatchItemError {
    /// The Provider refused this request as invalid (e.g. 400/422, invalid_request_error).
    Refused { status: Option<u16>, usage: TokenUsage },
    /// The Provider failed on its side (429/408/5xx), or the item expired or was cancelled.
    Retryable { end: BatchItemEnd, usage: TokenUsage },
    /// The reply was not what the API defines.
    InvalidResponse { usage: TokenUsage },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchItemEnd { ProviderError, Expired, Cancelled }
```

- **本文と応答読取りは、同期の経路と共通です。** `openai` は `/v1/chat/completions` の本文、`anthropic` は Messages の本文をそのまま 1 件として載せ、`generator_id(stage)` も同期経路と同一です。
- **送る前の検査と O(N) の箱詰め**: `item_wire_bytes` は `input_limit_bytes` 一致・Schema JSON の妥当性・実電文バイト数を返し、呼び出し側は `batch_overhead_bytes()` を初期値とし、各項目のサイズを足して `max_bytes()` と自身のソフト上限を守ることで $O(N^2)$ の再直列化を避けます。`check` と `submit` は空バッチ・件数・合計バイト数・`request_id` 重複・全件の `input_limit_bytes` / Schema を検査し、違反があれば何も送らず `Refused` を返します。
- **Provider に送る `custom_id` の符号化**: `SubmissionId`（16B）と `RequestId`（16B）を URL-safe base64 で固定長 `<22文字>-<22文字>` の 45 文字にし（`anthropic` の 64 文字制限・`[a-zA-Z0-9_-]` を両 Provider で満たす）、**デコード時は `-` を含み得る base64url を `split('-')` せず固定位置 `[..22]` / `b'-'` / `[23..]` でスライスして検証します**。
- **結果の突き合わせの責務分担**:
  - `BatchGenerator::results` の実装が捨てるもの: `custom_id` の書式不正、`receipt` の `SubmissionId` と不一致の項目、同一ストリーム内で 2 回目に出た同じ `request_id`。
  - 呼び出し側が判定するもの: `SubmissionId` は一致するが `llm_request` に存在しない未知の `request_id`（捨てます）と、`BatchResults::Complete` 後も未処理のまま残った（結果が届かなかった）`request_id`。
- **ストリーミングと Tokio 境界（`transport.rs`）**: `results` は 1 件ずつ JSONL を読み、`sink` が `ControlFlow::Break(())` を返せばその場で中断して `BatchResults::Stopped` を返します（この場合、削除へ進みません）。`sink` の内側で `core`（`synchronous = FULL`）の書込みを行うため、`transport.rs` の共有 Tokio ランタイム `block_on` の内側から `sink` を呼ばず、1 チャンク／1 行の受信だけを `block_on` で行って呼び出しスレッド上で `sink` を実行します（ランタイム再入パニックと `Cancel` 監視停止を防ぐため）。HTTP ストリームが末尾不完全行で途中切断された場合は `Err(ApiError)` とし、`Complete` にはしません。
- **控え（`BatchReceipt`）とモデル変更互換**: 秘密を含みません。`anthropic` ではバッチ ID、`openai` ではバッチ ID と入力ファイル ID を持ち、双方とも Provider（API 形式）・`model_id`・`SubmissionId` を持ちます。`poll`・`results`・`cancel_batch`・`delete` は API 形式のみに依存するため、`HttpGenerator` での適合拒否は **Provider（API 形式）の一致** までとし、`model_id` は照合・観測用のメタデータとして保持します。これにより `core` の更新で `GenerationModel` が入れ替わっても、進行中バッチを詰まらせずに回収・削除できます（出力・エラーのファイル ID は状態取得時に得られるため保持しません）。
- **`Cancel` と `cancel_batch`**: `Cancel` は現在の HTTP 呼出しだけを中断し、Provider が受け付けたバッチは止まりません。

### 6.2 Providerごとの実装

| 操作 | `anthropic` | `openai` |
| --- | --- | --- |
| 送信（`submit`） | `POST /v1/messages/batches` に `custom_id` と Messages 本文の組を送ります | JSONL ファイルを上げ（`POST /v1/files`, `purpose = "batch"`, 期限 25 時間, `.jsonl` 拡張子付きのファイル名に `SubmissionId`）、`POST /v1/batches` でバッチを作ります（`completion_window = "24h"`, `output_expires_after = 72時間 (259,200秒)`, `metadata` に `SubmissionId`） |
| 探し直し（`recover`） | 探索窓内のバッチ一覧を取り、終了済みバッチは `results_url` の先頭 1 行の `custom_id` で判別します（他アプリの `results_url == null`・404/410・巨大/不正行はスキップ）。不正な URL・別オリジン・圧縮応答などの異常はエラーとして返します。`exclude` 外の実行中バッチが窓内に残る間だけ `NotYetKnown` を返します | バッチ一覧から `metadata` の `SubmissionId` で判別します。バッチが見つからなければ、`ended_at` から5分間はバッチ一覧だけを確認し、`NotYetKnown` を返します。猶予後も見つからなければ入力ファイルを探し、該当ファイルをすべて削除して `NotFound` を返します。該当ファイルが0件でも同じです |
| 状態（`poll`） | `processing_status == "ended"` なら終了。`cancel_initiated_at` あり → `Cancelled`、`request_counts.succeeded > 0` → `Completed`、全件 `expired` → `Expired`、それ以外 → `Failed` | `status` が `completed` / `failed` / `expired` / `cancelled` なら対応する `BatchEnd` として終了 |
| 結果（`results`） | 終了後に `results_url` の JSONL を 1 行ずつ読みます。期限切れ（`results_url == null`・404/410）なら `BatchResults::Expired` | `output_file_id` と `error_file_id` を順に読みます（どちらも無い場合・`failed` バッチは 0 件渡して `Complete`、残項目は呼び出し側が扱う）。404/410 なら `BatchResults::Expired` |
| 取消し（`cancel_batch`） | `POST /v1/messages/batches/{id}/cancel` | `POST /v1/batches/{id}/cancel` |
| 削除（`delete`） | `DELETE /v1/messages/batches/{id}`（404 はべき等成功） | `GET /v1/batches/{id}` で終了状態を確認した上で、存在する入力・出力・エラーのファイルを `DELETE`（各 404 はべき等成功） |
| 1回の上限 | 100,000 件・256 MB | 50,000 件・200 MB・1 ファイルに 1 モデル |

- **`SubmitError` の厳密な分類**:
  - 送信開始前の `Cancel`、および Provider が明確に拒んだ 4xx（`Authentication` を含む）は `NotSent` を返します。`openai` では `POST /v1/batches` が 4xx を返した際に上げた入力ファイルをその場で `DELETE` しますが、その削除自体が失敗（通信断・5xx・送信中 `Cancel`）した場合は残存の恐れがあるため `Unknown` に倒します。
  - **送信開始後の `Cancel`**・タイムアウト・接続切断・**5xx**・読めない応答はすべて「Provider が受け付けた可能性がある」とみなし、`Unknown` を返して何も消しません。
- **`recover` の収束保証と境界条件**:
  - **単位と時計ズレ余裕**: `started_at` / `ended_at` は UTC Unix ミリ秒とし、Provider 側の `created_at` と比べる際はローカル端末との時計ズレを考慮して前後に余裕（例: ±10 分）を取ります。
  - **ページング上限**: 一覧 API の走査にはページ上限（例: 10 ページ / 1,000 件）を置きます。上限に達して探索窓の下限時刻まで辿り着けなかった場合、見落としによる二重送信を防ぐため `NotFound` には倒さず `Err(ApiError)` を返します。
  - **`exclude` によるライブロック回避**: 未着の `unknown` バッチが残った後に新しいバッチを送り続けても、`exclude` 済みのバッチと `ended_at + 余裕` より後のバッチは無視するため、`NotYetKnown` の無限ループに陥らず有限時間で収束します。
- **項目エラーの分類**:
  - `openai` の `status_code` が `429`・`408`・`5xx` の場合、または `rate_limit_exceeded` が報告された場合は、`Retryable { end: BatchItemEnd::ProviderError, .. }` を返します。`anthropic` の `rate_limit_error`・`overloaded_error`・`api_error`・`timeout_error` も同じ一時失敗として扱います。
  - `openai` の項目に未知の `error` があり、`status_code` が 2xx の場合は、本文の使用量を保持して `InvalidResponse` を返します。
  - 要求不正（`400`・`422`・`invalid_request_error`）を `Refused`、期限切れを `Retryable { end: BatchItemEnd::Expired, .. }`、取消しを `Retryable { end: BatchItemEnd::Cancelled, .. }` に分類します。
- **終了状態と結果回収**: `BatchEnd::Cancelled`・`Expired`・`Failed` のバッチであっても、完了済み項目や個別エラーが結果として返る場合があるため、`poll` が `Ended` を返したらまず `results` を呼びます。
- **通信の規則**:
  - 固定ホスト（`anthropic` の `results_url` へ `x-api-key` を送る前に、スキーム・ホスト・ポートが `HttpGenerator` のベース URL と一致することを検証）、リダイレクトをたどらない、自動再送しない、圧縮応答を受け付けない、改行（LF または CRLF）を除く 1 行 16 MiB 上限とストリーム全体の上限、受信アイドルタイムアウト＋長い全体タイムアウト、JSONL 用の `Accept` ヘッダと 0 バイト空出力ファイルの許容（結果ファイル中の空行は不正な JSON として扱う）、`multipart/form-data`、API キーをデバッグ出力に出さないことを守ります（[通信の規則](../design/api-clients.md#通信の規則)）。

## 7. 呼び出し側（Worker）との契約

`memnive` アプリ固有の運用定数（まとめ待ち時間・ソフト上限・ポーリング間隔など）や Admin RPC / CLI / Dashboard 仕様は `memnive` リポジトリ側で定めます。`memnive-core` が呼び出し側に求める契約は次のとおりです。

- **起動時および `Core::restore` 後の復旧**:
  1. `core.release_unbatched_llm_requests` を呼び、クラッシュや退避前に残っていた逐次・未バッチのリースを解放します。
  2. `core.list_llm_batches` で残っている `llm_batch`（`unknown`・`submitted`・`deleting`）を読み、それぞれ `recover`・`poll`/`results`・`delete` の手順へ戻します。
- **経路の振分けと有効期限（`ttl_ms`）**:
  - どの段階・条件のリクエストを `batch = true` / `false` で借りるかは呼び出し側が決めます（`contents` では忘却修復の `SectionRebuildOnly` と通常取込みの `DraftOnly` を分けられます）。
  - 逐次の `ttl_ms` は 1 回の呼出しに見合う短い値とし、バッチの `ttl_ms`（`expires_at`）は **Provider の最大処理時間＋結果保持期間以上（OpenAI なら 24 時間＋72 時間＝ 96 時間以上）** に設定します。
- **送信・回収・削除の手順**:
  1. **借り出しと箱詰め**: `lease_llm_requests(batch = true)` で借り、`request: None`（入力上限超過）は `admit` 確認後に `fail_llm_request(id, Some(1))`（`admit` 拒否時は `cancel_llm_request(id)`）を呼びます。`item_wire_bytes` と `check` でバッチを組み立て、使わなかった `request_id` は `cancel_llm_request` で解放します。
  2. **原子的なバッチ登録**: 送信直前に `core.begin_llm_batch` を呼びます。1 トランザクション内で今も `'active'` な `request_id` だけが `llm_batch(state = 'unknown')` に紐づくため、直前に忘却・作り直しされた項目は自動で除外され、アップロード中に `forget` 等をブロックする必要もありません。返された空でないリストで `submit` を呼びます。
  3. **`submit` 結果の反映**: `Ok(receipt)` なら `record_llm_batch_submitted`、`NotSent`/`Refused` なら `finish_llm_batch`（配下の未処理項目を一括解放＋削除）、`Unknown` なら `record_llm_batch_unknown_ended` を呼んで `recover` へ進みます。
  4. **探し直しと状態確認**: クラッシュ後に `unknown` の `ended_at` が空なら、復旧開始時刻を `record_llm_batch_unknown_ended` で一度だけ記録します。毎回の `recover` に保存済みの時刻を渡します。`recover` には `list_llm_batches` で得た他の既知 `BatchReceipt` を `exclude` に渡します。`Found(receipt)` で `record_llm_batch_submitted`、`NotFound` で `finish_llm_batch` を呼びます。`poll` で `Ended(end)` を確認します。
  5. **結果回収**: `results` を呼び、1 件ごとに `status != Processed` の項目について `record_llm_usage(batch = true)`（`call_id` べき等、`Cancelled` は非記録、`UnknownScope` が返っても止めず先へ進む）を呼んだ上で、成功応答は `complete_llm_request`、`Refused` は `fail_llm_request` に渡します。呼び出し側の `admit` が真のときだけ `max_invalid = Some(n)` を渡し、設定変更や `allow_generation` 無効化時・`InvalidResponse`・`Retryable` は `max_invalid = None` として誤った `llm_failure` を防ぎます。`BatchResults::Stopped` なら削除へ進まず再開を待ち、`Complete` 後の欠落項目や `Expired` 時は `mark_llm_batch_deleting` で未処理項目を解放します。
  6. **削除**: `mark_llm_batch_deleting` → `BatchGenerator::delete` → 成功時に `finish_llm_batch` を呼び、DB から `llm_batch` と配下 `llm_request` を消去します。
- **観測とキャンセルの土台**:
  - 呼び出し側は `list_active_llm_requests`（`batch` 列・`chunk_index` / `chunk_count` 付き）と `list_llm_batches` を組み合わせて処理中状態の参照 I/F を構成できます。
  - 個別キャンセルは `cancel_llm_request`（逐次は `Cancel` 発火と併用）、バッチ全体のキャンセルは `mark_llm_batch_cancel_requested` → `BatchGenerator::cancel_batch` → 終了後の完了分使用量記録 → `delete` → `finish_llm_batch` で行います。

## 8. Provider側に残るデータ

バッチでは、結果を回収して消すまで、要求と応答を後から取り出せる形で Provider に置くことになります。同期の呼出しでは、この形では置きません。Provider が内部でどう保持するかは、どちらの経路でも各社の規約によります。

| | `anthropic` | `openai` |
| --- | --- | --- |
| 残るもの | バッチ（要求と結果） | 入力・出力・エラーのファイル |
| 回収の後 | `delete` ですぐ消します | `delete` ですぐ消します |
| Worker が動いているとき | バッチが終わり（最長 24 時間）、結果処理後に `delete` で消すまで | 同じ |
| Worker が戻らないとき | 最長 29 日残ります。期限は指定できません | 入力は 25 時間、出力は作られてから **72 時間（3 日）** で消えます |
| 処理中の削除 | できません。先に取消しが要ります | 入力ファイルは消せます（バッチ終了後の `delete` まで触りません） |

- **`openai` の出力期限を 72 時間（3 日）にする理由**: 24 時間ではノート PC の週末スリープ（48〜72 時間の停止）などで結果が期限切れになり、完了済みバッチを再課金で送り直すリスクが高くなります。3 日にすることで通常の不在・スリープをまたいで結果を回収でき、かつ既定の 30 日より十分短い保持期間に抑えられます。
- **忘却・`clear_scope`・`delete_scope` との調停**:
  - `begin_llm_batch` が送信直前に失効済み `request_id` を弾き、アップロード・待機中は `forget` 等をブロックしません。
  - 送信中や待機中に忘却・作り直しが走った場合、バッチ自体は自動取消しせず完了まで待ちます。`core` が同一トランザクションで該当 `llm_request` を `'abandoned'` 化し `chunk_row_id`・子表を消去しているため、戻ってきた応答は必ず `Stale` になって保存されず、完了後の `delete` で Provider 側からも消えます。
- **停止後の再開**: `release_unbatched_llm_requests` で未送信分を解放し、`list_llm_batches` で残バッチを回収・削除へ進めます。`anthropic` の 29 日保持はこの手順で補い、控えのなかったバッチは `recover` で見つけます。

## 9. 採らなかった案と未決・対象外

### 9.1 採らなかった案

| 案 | 採らなかった理由 |
| --- | --- |
| `anthropic` だけに入れる | 片方の Provider だけ費用が半分になるのは中途半端です |
| `gpt-6-luna` は Flex で済ませる | 終了が予告された機能に頼ることになります |
| `openai` の Background mode | 値引きが 30〜40% でバッチより小さく、仕組みも調べていません |
| `entity`・`claim` もバッチにする | `entity` は同じ名前の Entity を 1 件ずつ順に判定するため N 件で N 回のバッチになります。2 段階を合わせても費用は全体の約 3% です |
| 札の直列化＋`LlmWorkCursor`＋Worker 予約表方式 | `core` 外で重複予約・カーソル飛び・忘却同期・初回 `plan` 失敗カウント・形式バージョン判定を組み立てる必要があり複雑になるため、`core` に `llm_request` を置く形へ改めました |
| Worker 側に 2 つ目の SQLite（バッチ管理表・失敗回数表）を持つ | `core` が DB の唯一の持ち主という原則に反し、8 列近い情報の二重管理・TTL 食い違い・バックアップ復元時の 2 DB 間ズレを招くため、`llm_batch` と `llm_retry_count` も `core` DB へ一元化しました |
| 結果 JSONL を一時ファイルへ全量落としてから DB へ書く | 忘却対象になり得る原文由来の応答を平文でディスクに残すことになり、物理消去の方針と衝突するため、`block_on` 外のメモリ上ストリームで処理します |
| 忘却時にその Scope のバッチ予約をすべて外す | 1 件の忘却で無関係な会話まで再送信・二重課金になるため採りません（`core` 側で影響対象だけ即時 `abandoned` 化します） |
| `openai` の出力期限を 24 時間にする | 週末の PC スリープ等で容易に期限切れ・再課金になるため、72 時間（3 日）としました |
| 長い会話のチャンクを 1 会話 1 件ずつ直列で送る | Haiku の 48 KiB 上限では 400 KiB の会話が約 10 往復となり数時間〜数日かかるため、チャンク間に持ち越しがない性質を活かして事前分割・並列送信を採りました |
| チャンクごとに独立して `contents`・公開まで進める | 原文は 10 チャンクでも Claim は 1 回に収まることが多く、チャンクごとに `contents` を分断すると Topic 乱立・`entity` 判定コスト増・`extraction_done` や忘却整合の複雑化を招くため、会話単位公開を維持しました |
| `input_limit_bytes` 変更時に未完了チャンクだけ枝番で再分割する | 1 会話に複数上限を混ぜても `list_outdated_conversations` の作り直し対象になり枝番管理も複雑になるため、`'active'` なリクエスト 0 件の状態で未完了ラウンドを切り直す方針としました |
| キャッシュを 1 時間にする | 書き込み単価が 2 倍になり、5 分のままで高い命中率が期待できるため |
| 送信中の項目に忘却がかかったらバッチごと取り消す | 同じバッチの無関係な項目まで再送・再課金になり、取消し待ちも増えるため、自動では取り消さず完了後に `delete` します |

### 9.2 実 API での確認結果（2026-11-28）

合成データだけを送信し、一覧のカーソルと応答を確認しました。

| 確認項目 | 観測結果 |
| --- | --- |
| Anthropic の一覧・結果 | 作成時刻の降順で `after_id` が次ページを返しました。2 件入りのバッチを 2 つ作成し、それぞれ JSONL の先頭 1 件を読んで接続を閉じ、バッチを削除しました。 |
| Anthropic の Rust クライアント | 合成入力 1 件で `HttpGenerator` の送信・状態取得・`results_url` からの結果照合・削除を通しました。 |
| OpenAI の一覧 | `GET /v1/batches` は降順で `after` を受け付け、作成時の `metadata.submission_id` を返しました。`GET /v1/files?purpose=batch&order=desc` でも `after` と降順を確認しました。 |
| OpenAI の保持期限 | 入力ファイルの `expires_at - created_at` は 90,000 秒でした。成功予定・失敗予定を 1 件ずつ含むバッチで `output_expires_after.seconds = 259200` が受理されました。11 月 28 日 10:35 JST の確認時点では `in_progress`（完了 0 件・失敗 0 件）で、出力・エラーファイルの実測と削除確認は保留です。 |

OpenAI の処理枠は `24h` で、`in_progress` は入力ファイルの検証が済んだ状態です。`output_expires_after` は成功出力とエラーファイルの両方に適用され、起点は各ファイルの作成時刻です。指定可能範囲は 3,600〜2,592,000 秒です。[Batch ガイド](https://developers.openai.com/api/docs/guides/batch)・[Batch 作成 API](https://developers.openai.com/api/reference/resources/batches/methods/create)

### 9.3 対象外と、確かめていないこと

- **チャンクの切り方自体の変更（固定バイト上限・発言数上限・時間ギャップ分割など）**: 今回は現行の `input_limit_bytes` ベース（Memory 単位優先・1 Memory 超過時のみ分割）をそのまま使い、切り方そのものは変えません。
- **遅れて付く失敗の印**: `plan` の失敗の印は会話に付きます。印の付いた会話は後から Memory を足しても一覧に出ず、範囲外の忘却後など前のリクエストが生きている場合を含め、失敗回数を `work_hash`（`max_input_row_id` 非依存）ごとに数える規則で抑えます。`core` 側での防止は別設計とします。
- **キャッシュに書いた Token 数の欄**: 費用を記録から正確に出すなら別途追加が要ります（5 章）。
- **バックアップ復元をまたいだ結果**: 復元で古い状態に戻った後、同じバッチ結果や復元前に有効だった `request_id` が通る場合があります。応答はその入力に対するものなので誤りではありません。
- **大きなバッチでのキャッシュ命中率・混雑時の往復時間**: 6 件での確認のみのため、実取込みで測ります。
- **`openai` の処理中入力ファイル削除・`custom_id` 512 文字上限**: 前者は未確認、後者は 45 文字の固定長 ID を使うため設計には影響しません。

## 10. 変更の一覧

| 場所 | 変更 |
| --- | --- |
| `schema.sql` | `extraction_draft` 改訂・`extraction_chunk`・`extraction_chunk_memory`・`extraction_chunk_claim`・`claim.chunk_index`・`llm_batch`・`llm_request`（`batch`・`status`・`submission_id`・`call_id`・`chunk_index`・`chunk_row_id`・`work_hash`・`expires_at` 等）・`llm_retry_count`・`llm_usage.batch` |
| `llm.rs`・`llm/request.rs`・`llm/batch.rs`・`llm/plan.rs`・`llm/contents.rs`・`llm/entity.rs`・`llm/claim.rs`・`llm/step.rs` | `Ticket`・`list_llm_work`・`prepare_llm_input`・`save_llm_response`・`mark_llm_failed` の廃止と、リクエスト・バッチ状態管理 API（`lease`/`complete`/`fail`/`cancel`/`release_unbatched`/`begin_llm_batch`/`record_*`/`mark_*`/`finish_llm_batch`/`list_active_llm_requests`/`list_llm_batches`/`llm_work_status`）への置換、チャンク事前分割・並列貸出・部分失敗時の `llm_failure` 保持・`input_limit_bytes` 変更時の切直し、`INPUT_FORMAT_REVISION`、薄いラッパーとしての `run_llm_step` |
| `delete.rs`・`delete/forget.rs`・`delete/scopes.rs` | 忘却・作り直し・Scope 削除／消去時の同一トランザクション内 `llm_request` 自動失効（バッチ所属の `abandoned` 化含む）と `llm_retry_count` 削除、および `delete_scope` の sweeper による隠し Scope の `llm_request` 掃除 |
| `usage.rs` | `LlmUsageRecord::batch`・`LlmUsageSummary::batch`・`batch` 別集計 |
| `api.rs` | `BatchGenerator` と関連公開型（`SubmissionId`・`BatchItem`・`BatchReceipt`・`BatchRefusal`・`SubmitError`・`RecoveryQuery`・`Recovery`・`BatchState`・`BatchEnd`・`BatchResults`・`BatchResult`・`BatchReply`・`BatchItemError`・`BatchItemEnd`） |
| `api/generation.rs` | `HttpGenerator` のベース URL 保持化と `BatchGenerator` 実装（本文・応答読取りは同期経路と共有、`BatchReceipt` の Provider 一致検査） |
| `api/transport.rs` | `GET`・`DELETE`・`multipart/form-data`、および `block_on` 外で `sink` を呼ぶ JSONL ストリーミングと受信アイドルタイムアウト |
| `ids.rs`・`lib.rs`・`examples/`・統合テスト | `RequestId`・`SubmissionId`、新規公開型の再エクスポート、SQL 直接参照テストと既存呼び出し側の更新 |

## 11. 文書の更新

実装のときに、次の文書を更新します。

- [EmbeddingとLLMのAPIの部品](../design/api-clients.md): `BatchGenerator`、Provider ごとの差、72 時間の期限、`BatchReceipt` のモデル変更互換、ストリーミングを含む通信の規則。
- [知識グラフ構築時のLLM呼出し](../design/llm-execution.md): `extraction_chunk` 事前分割・並列送信、`llm_request`・`llm_batch`・`llm_retry_count` を中心とした逐次・バッチ共通の流れ、自動失効、`INPUT_FORMAT_REVISION`、使用量の `batch` 区分。
- [Workerの責務](../design/worker-responsibilities.md): `core` のリクエスト・バッチ状態 API を使った配送・回収・キャンセル・復旧の契約、忘却との調停。
- [DBの設計](../design/database.md): `extraction_draft` 改訂、`extraction_chunk`・対象子表、`claim.chunk_index`、`llm_batch`・`llm_request`・`llm_retry_count`、`llm_usage.batch`。
- [Memoryと知識グラフのアーキテクチャ](../design/memory-and-knowledge-graph.md): 進行中リクエストの忘却時自動失効と使用量の記録。
- [過剰実装と判断した指摘一覧](../design/over-engineering.md): `core` がスケジューラを持たないまま DB の唯一の持ち主として `llm_request`・`llm_batch`・`llm_retry_count` を持つ方針への整理。

## 12. テスト

- **`core` のリクエスト・バッチ状態管理**:
  - `lease_llm_requests`・`complete_llm_request`・`fail_llm_request`・`cancel_llm_request`・`release_unbatched_llm_requests`・`list_active_llm_requests`・`llm_work_status`。
  - `batch` 列（`0`/`1`）の保持、部分一意索引 `llm_request_active_target` による同一チャンクへの二重割当て禁止、`abandoned` 化による枠の即時解放、`ContentsWorkKind` による `section_rebuild` 優先／分離。
  - `llm_batch` ライフサイクル（`begin_llm_batch` による忘却済み除外と `unknown` 永続化・`record_llm_batch_submitted`・`record_llm_batch_unknown_ended`・`mark_llm_batch_cancel_requested`・`mark_llm_batch_deleting`・`finish_llm_batch`・`list_llm_batches`）。
  - `llm_retry_count` の原子的加算・`max_invalid = None` での保護・`Saved`/`Published`/`clear_llm_failures` での消去。
  - 1 会話の複数 `plan` / `contents` チャンクの事前分割・並列貸出・順不同保存でも `claim` の時系列順（`chunk_index, row_id`）が保たれること。
  - 一部チャンクが `llm_failure` を付けた直後に別チャンクが成功しても、成功チャンクは `done` で保存されつつ `llm_failure` が消えず、`clear_llm_failures` 後は未完了チャンクだけ再実行されること。
  - `'active'` なリクエスト 0 件の状態で `input_limit_bytes` が変わったときに未完了ラウンドが破棄されて新上限で切り直されること（`'active'` 行が残っている間は破棄されないこと）。
  - `forget`・`rebuild_conversation`・`rebuild_topic`・`clear_scope`・`delete_scope`（sweeper の隠し Scope 掃除含む）・`reopen_llm_judgments` が同一トランザクションで該当 `llm_request` を失効（逐次削除／バッチ `abandoned`）させ、古い応答が `Stale` になること。
  - `INPUT_FORMAT_REVISION` 変更時に旧リクエストが `Stale` になること。
  - 初回 `plan` 中に別 Scope や別会話へ Memory を保存しても、同じ入力の `work_hash` が変わらないこと。
- **`api` のバッチ送信・事前検査・回復・結果**:
  - 要求本文（1 件が同期経路と一致）と `item_wire_bytes` / `check`（空・件数・バイト数・重複鍵・入力上限不一致・不正 Schema）。
  - `SubmitError`: 送信開始前 `Cancel` と 4xx で `NotSent`（`openai` では上げたファイルを削除）、送信開始後 `Cancel`・タイムアウト・切断・5xx・`openai` 削除失敗で `Unknown`。
  - `RecoveryQuery`: `started_at`/`ended_at` と時計ズレ余裕、`exclude` による収束、ページング上限到達時に `NotFound` に倒れないこと、`anthropic` の他アプリ異常行・`results_url == null` スキップ、`openai` の猶予時間と孤立入力ファイル削除。
  - `results`: `Complete`・`Stopped`（`ControlFlow::Break` で中断し `delete` しない）・`Expired`（404/410）、順不同、固定長 `custom_id` パース（`-` を含む base64url）、`SubmissionId` 不一致と重複鍵の破棄、途中切断でのエラー、空ファイル許容、`openai` `failed` バッチ、`429`/`408` の `Retryable` 分類、`results_url` のオリジン検証。
  - `BatchReceipt` のモデル変更互換（同一 Provider・別モデルの `HttpGenerator` でも `poll`/`results`/`cancel_batch`/`delete` が通り、別 Provider なら拒むこと）。
  - `delete`（404 べき等成功、`openai` の終了状態確認）と通信規則（リダイレクト不追跡、圧縮拒否、サイズ・アイドルタイムアウト上限）。
- **使用量**: `batch` 区分ごとの集計、`call_id` 重複のべき等性、取消し項目の非記録、失敗時 Token 数の記録。

## 13. 後からの変更

### Codex の敵対的レビュー（2026-11-24）

初版（札の直列化＋Worker 予約表方式）に対して指摘 11 件を受け、送信 ID と `recover`、忘却調停、一覧カーソル、項目単位の再開、`check` と通信規則、`batch` 欄、`InvalidResponse` 扱い、経路の選び方などを反映しました。

### 仕様レビュー・単純化・境界案 A による純化（2026-11-28）

仕様レビューとチャンク粒度・境界整理を経て、次のとおり刷新しました。

- **境界案 A による `memnive-core` / `memnive` 責務分離**: `core` が DB の唯一の持ち主という原則を徹底し、`extraction_chunk`・`llm_request`（`batch` 列・`status` 列付き）に加えて `llm_batch` と `llm_retry_count` も `core` DB へ一元化しました。Worker 側の二重テーブルや第 2 の SQLite を廃し、`memnive` 固有の運用定数や RPC/CLI/Dashboard 設計は `memnive` リポジトリ側の設計書へ分離しました。
- **チャンク粒度の設計**: 会話単位の公開と現行の切り方（`input_limit_bytes` ベース）を保ちつつ、`extraction_chunk` による事前分割・並列貸出（部分一意索引・`claim.chunk_index` 順序保全・モデル上限変更時の `'active'` 0 件切直し・部分失敗時の `llm_failure` 保護）を採用しました。
- **`api` 契約の補強**: `BatchGenerator` の `provider_id`/`model_id`/`max_items`/`max_bytes`/`item_wire_bytes`、`results` の `block_on` 外 `ControlFlow<()>` ストリーミングと `BatchResults::{Complete, Stopped, Expired}`、`RecoveryQuery` の収束保証、`SubmitError` の送信後 `Cancel`/5xx 分類、OpenAI `429`/`408` の `Retryable` 分類、`custom_id` 固定長パース、`results_url` オリジン検証、OpenAI `output_expires_after` 72 時間（および呼び出し側バッチ TTL 96 時間以上契約）、`BatchReceipt` の Provider 一致互換を明記しました。
