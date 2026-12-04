# PostgreSQL 直接接続と Environment 分離による複数環境横断参照の設計

- **作成日**: 2026-11-22
- **最終更新**: 2026-12-05（専用ハブサーバー＋定期増分アップロード方式から、PostgreSQL 直接接続＋SQLite / PostgreSQL 統一スキーマによる `Scope × Environment` 分離方式へ全面改訂）
- **ステータス**: 設計検討中（基本方針合意済み・敵対的レビュー反映済み）
- **関連文書**:
  - [Memoryと知識グラフのアーキテクチャ](../design/memory-and-knowledge-graph.md)
  - [検索構造](../design/search.md)
  - [知識グラフ構築時のLLM呼出し](../design/llm-execution.md)
  - [DBの設計](../design/database.md)
  - [Workerの責務](../design/worker-responsibilities.md)
  - [過剰実装と判断した指摘一覧](../design/over-engineering.md)

## 目次

- [1. 目的と確定した設計前提](#1-目的と確定した設計前提)
- [2. 基本アーキテクチャ](#2-基本アーキテクチャ)
- [3. Scope × Environment モデルと統一スキーマ設計](#3-scope--environment-モデルと統一スキーマ設計)
- [4. 横断検索・操作 API と LLM / Embedding の方針](#4-横断検索操作-api-と-llm--embedding-の方針)
- [5. SQLite / PostgreSQL 両対応のバックエンド設計](#5-sqlite--postgresql-両対応のバックエンド設計)
- [6. プライバシー・セキュリティと将来拡張](#6-プライバシーセキュリティと将来拡張)
- [7. 段階的ロードマップ](#7-段階的ロードマップ)
- [8. 実装着手前に確定する詳細事項（Open Questions）](#8-実装着手前に確定する詳細事項open-questions)

---

## 1. 目的と確定した設計前提

### 目的
複数環境（自宅 PC・会社 PC・VPS・コンテナ等）でそれぞれ蓄積した記憶について、**同じ論理 Scope に属する記憶を環境横断で検索・参照できること**、および**環境情報を含めて時系列に追えること**。

### 確定した設計前提

| 項目 | 決定内容 | 設計上の帰結 |
| --- | --- | --- |
| **接続アーキテクチャ** | 専用ハブサーバーや同期プロトコルは作らない。`memnive-core` が **SQLite** と **PostgreSQL エンドポイント** の双方に接続できるようにする | 定期増分アップロード・`delete_epoch`・フル置換・世代切替が不要になる。SQLite と PostgreSQL の使い分けやオフライン時の振る舞いはリポジトリ利用者（Worker・組み込み側）が決める |
| **主対象と拡張性** | 個人の複数端末（TLS / VPN 等経由の直接接続）を主対象とする。他の接続方式（API ゲートウェイ・ACL 等）は将来拡張とする | `Core` は認証・認可・接続状態を持たないステートレス設計を維持し、将来前段にゲートウェイや PostgreSQL RLS を載せてもモデルが破綻しないようにする |
| **Scope と Environment の関係** | 公開概念を `Scope`（論理 Scope）と `Environment` の 2 軸とし、データ実体を `(Scope × Environment)` パーティション単位で分離する | 同じ `Scope` なら複数 `Environment` を横断検索でき、環境間の矛盾は許容（グラフ同士をマージしない） |
| **書込みと読取りの原則** | 運用上、各環境は自分の `Environment` のみを書込み・削除し、他の `Environment` は読み取りのみとする。ただし `Core` 側で無駄な権限・運用制限はかけない | 削除・クリア・Vector 削除操作は `environment_id` 指定を基本とし、他環境データに触れない。横断読取りは `environment_ids` 省略時に読み取れる全環境を対象とし、明示指定による絞り込みも可能にする |
| **Environment の作成** | 初回作成する（DB 初期化時・新環境の初回接続時に作成） | SQLite 単一環境でも PostgreSQL 複数環境でも同じモデルで扱う |
| **LLM 抽出の実行場所** | 各クライアント（ローカル環境）が自分の `Environment` のみを処理する。1 台の常駐 Worker が全環境を一括処理する運用は想定しない | 環境ごとに異なる LLM モデルを使ってよい。`llm_request` / `llm_batch` の所有権・失効処理は `environment_id` で分離し、他端末の実行中リースやバッチへ干渉しない |
| **Embedding と横断意味検索** | `Core` は複数 `vector_target` の並存を許容し統一を強制しない（パターン C）。横断意味検索したい環境同士は同じモデル・設定（同一 `target_id`）に揃えることを推奨する | 共通 Embedding サーバーは必須ではない（モデル・次元・`max_chars` が一致すれば各端末計算でよい）。別 `target_id` や未計算の環境が混ざっていてもエラーにならず、字句検索で横断ヒットする |
| **`pgvector` の位置づけ** | PostgreSQL で Vector 保存・意味検索を使う場合は **`pgvector` 必須**。なくても Memory 保存・字句検索・LLM 抽出（`plan` / `contents`）は可能にする | PostgreSQL スキーマをベーススキーマ（`pgvector` 不要）と Vector 拡張スキーマ（`pgvector` 必須）の 2 段階に分離し、後から有効化できるようにする |
| **スキーマ統一と API 形態** | SQLite と PostgreSQL で統一スキーマ（`environment` / `scope_environment`）を同期して開発する。API は非同期の方が都合が良ければ非同期化も可 | リリース前のため SQLite 側も同時統一する。PostgreSQL 対応は Cargo feature（例: `postgres`）で有効化する |
| **バックエンド切替え（移行）** | SQLite → PostgreSQL 切替え時はデータアップロード、逆方向（PostgreSQL → SQLite）はダウンロードして新規 SQLite を作成しローカルへ切替え可能にする | `Core` は明示的な実行操作のみを提供し、定期同期や自動切替えは持たない。実行時機・書込み停止・接続先切替えの制御は使用者（Worker）が行う |

---

## 2. 基本アーキテクチャ

### 全体像：統一スキーマ＋直接 DB 接続（SQLite / PostgreSQL 選択式）

ローカル単独利用では従来どおり 1 つの SQLite ファイルを開き、複数環境で記憶を共有・横断参照したい場合は各端末のクライアント／Worker が共有 PostgreSQL エンドポイントへ直接接続する。

```text
[単独利用（ローカル）]
  Client / Worker ──▶ memnive-core (SQLite backend) ──▶ 1 SQLite ファイル
                                                        (単一 Environment)

[複数端末利用（PostgreSQL 直接接続）]
  端末 A (mac-home: Env A)
    Worker (自 Env のみ書込み / LLM・Embedding 実行)
    └──▶ memnive-core (Postgres backend) ──┐
                                           ▼
                                  共有 PostgreSQL DB
                                    ├─ ベーススキーマ (Scope × Environment / 字句 TEXT[] GIN / 知識グラフ)
                                    └─ Vector 拡張スキーマ (pgvector, 任意)
                                           ▲
  端末 B (vps-linux: Env B)                │
    Worker (自 Env のみ書込み / LLM・Embedding 実行)
    └──▶ memnive-core (Postgres backend) ──┘

[将来拡張（別接続方式の例）]
  各クライアント ──▶ 認証・ACL ゲートウェイ ──▶ memnive-core ──▶ PostgreSQL
```

### 旧設計（ハブサーバー＋定期増分アップロード）からの転換で得られる利点

- **同期プロトコルと整合性問題の消滅**: 定期増分アップロード、`delete_epoch`、フル置換（Replace）、世代切替（Generation Swap）、`local_scope_id` ↔ `server_scope_id` 変換表が丸ごと不要になる。
- **リアルタイム性と忘却の即時反映**: 保存・知識公開・`forget`・`rebuild_*`・`clear_scope` がトランザクション確定と同時に全環境へ反映され、同期ラグによる「消したはずの記憶が別環境から見える」問題が起きない。
- **現行 `memnive-core` の強みをそのまま活かせる**:
  - **横断 `search` の単一 RRF**: 1 つの論理 `Scope` に紐づく全環境のパーティションを 1 クエリで順位付けできる（IDF も候補集合内で計算しているため、環境追加が他 Scope の採点を歪めない）。
  - **横断 `find` の時系列ソートとステートレス cursor**: 複数環境の記録を 1 本の時系列として漏れなく辿れる。
  - **環境間のグラフ汚染が構造的にゼロ**: `entity_profile`・`entity_candidate`・`claim_evidence`・`dedupe_key` はすべて `(Scope × Environment)` パーティション内に閉じる。
  - **結果への環境ラベル付与が自明**: ヒット行のパーティションから `(scope_id, environment_id)` を直接返せる。
  - **協調的中断（`Cancel`）**: SQLite の `progress_handler`、PostgreSQL の `CancelToken`（`pg_cancel_backend`）で中断を伝播できる。

---

## 3. Scope × Environment モデルと統一スキーマ設計

### 3.1 2 軸の公開概念と内部パーティション（`scope_environment`）

「同じ論理 Scope でも Environment で区別し、同じ論理 Scope なら横断検索できる」構造を既存不変条件と両立させるため、**公開概念の `Scope`・`Environment` の間に、内部パーティション表 `scope_environment` を置く**。

```text
environment (environment_id, name, created_at)
scope       (scope_id, kind ['global'|'project'], name UNIQUE, created_at)
  └── scope_environment (partition_id, scope_id, environment_id, created_at)
        -- 以下の 16 下位テーブルが partition_id（単一列 FK）を持つ
        ├── memory_input
        ├── section / claim / topic / entity
        ├── entity_profile / entity_candidate
        ├── extraction_origin / extraction_draft / extraction_chunk
        ├── llm_request / llm_retry_count / llm_retry_reference / llm_failure / llm_judgment_round
        └── llm_usage（※clear_scope 時の保持扱いは 3.3 節参照）
```

この構造により得られる整合性：
- **下位 16 テーブルは単一列 FK のまま**: 現行の `scope_id` を `partition_id`（`scope_environment` への単一列外部キー）に置き換えるだけで、複合キー化によるクエリ・索引の肥大化を避けられる。
- **論理 `Scope` の一意制約を維持**: 現行 [schema.sql](../../crates/memnive-core/src/schema.sql#L64) の `scope_single_global`（Global Scope は DB 全体で 1 つ）と `scope.name UNIQUE` を論理 `scope` 表でそのまま維持できる。
- **パーティション内の不変条件がそのまま成立**: `UNIQUE (partition_id, dedupe_key)`、会話 ID と入力 ID の衝突チェック、`claim_evidence` の同一パーティション制約、共通プロフィール（`entity_profile`）の環境独立性がすべて構造的に保たれる。
- **隠し削除（Sweeper）の印を明確化**: `scope_environment` では `scope_id` と `environment_id` を揃えて `NULL` にすることで削除待ちの隠しパーティションを表す（`CHECK ((scope_id IS NULL) = (environment_id IS NULL))` および部分一意制約 `UNIQUE (scope_id, environment_id) WHERE scope_id IS NOT NULL`）。

### 3.2 別名（Alias）の環境共通／環境固有の分離

現行 `scope_alias`（[schema.sql](../../crates/memnive-core/src/schema.sql#L66-L72)）の `PRIMARY KEY (kind, value)` は単一環境前提のため、役割ごとに 2 表へ分離する。

| 種別 | 格納先 | 一意制約・整合制約 | 役割 |
| --- | --- | --- | --- |
| **環境共通の別名**（`git_remote`・`display_name`・`import_label` ※8 節で範囲を最終確認） | `scope_alias(scope_id, kind, value)` | `PRIMARY KEY (kind, value)` | 複数環境で同一の論理 `Scope` を自動同定・共有するための共通別名 |
| **環境固有の別名**（`project_path` 等） | `scope_environment_alias(partition_id, environment_id, kind, value)` | `PRIMARY KEY (environment_id, kind, value)`、`FOREIGN KEY (partition_id, environment_id) REFERENCES scope_environment(partition_id, environment_id)`（`scope_environment` に `UNIQUE (partition_id, environment_id)` を付与） | 環境ごとに異なる（または別端末で偶然同じになる）ローカルパスを環境単位で保持し、複合 FK で `partition_id` と `environment_id` の食い違いを構造的に防ぐ |

### 3.3 Environment・パーティション・論理 Scope のライフサイクルと O(1) クリア

- **Environment の初回作成**:
  - DB 初期化時（ローカル SQLite 利用を含む）または新しい端末の初回接続時に `Environment` を作成する。
  - SQLite 単一利用でも同じスキーマ上で 1 つの `Environment` を持つだけで動作する。
- **パーティションの確保**:
  - 論理 `Scope` と `Environment` の組に対して `scope_environment` 行を作成する（初回書込み時または明示作成 API）。
- **`clear_scope(scope_id, environment_id)` の O(1) パーティション入替え**:
  - 現行実装（[delete/scopes.rs](../../crates/memnive-core/src/delete/scopes.rs#L54-L90)）は全データ行の `scope_id` を `UPDATE` で書き換えているが、PostgreSQL では全行・全索引・GIN の大規模書換えと MVCC 肥大化を招く。
  - `scope_environment` の間接参照を活かし、**旧 `scope_environment` 行を隠し印（`scope_id = NULL, environment_id = NULL`）へ更新し、同じ `(scope_id, environment_id)` に対して新しい `partition_id` 行を 1 行作って `scope_environment_alias` を付け替える O(1) 入替え**にする（SQLite 側も同時に高速・簡素化される）。
  - **使用量（`llm_usage`）の保持**: 現行仕様では `clear_scope` 後も `llm_usage` は残す（[delete/scopes.rs](../../crates/memnive-core/src/delete/scopes.rs#L47)）。`llm_usage` は `(scope_id, environment_id)` を持つか、入替え時に新 `partition_id` へ付け替えることで既存仕様を維持する。
- **パーティション削除と論理 Scope 削除（「他 Environment は読み取りのみ」）**:
  - パーティション削除（`delete_scope(scope_id, environment_id)`）は指定した `(scope_id, environment_id)` パーティションのみを隠し削除し、その環境の `scope_environment_alias` を外す。他環境のパーティションには触れない。
  - 論理 `Scope` 自体（名前・共通別名）の削除は他環境のパーティションが残っていない状態でのみ対象とする（最後のパーティション削除時に自動整理するか明示操作とするかは 8 節で確定）。
  - `Core` 自体は認証や「どの端末がどの `environment_id` を指定してよいか」の権限チェックを持たない（呼び出し側・将来のゲートウェイの責務）。

### 3.4 `llm_batch`・`llm_request` と Vector 削除の環境分離

現行コードでは以下の操作が DB 全体を対象としており、複数端末が共有 PostgreSQL に接続すると「他 Environment は読み取りのみ」の原則に反する干渉が起きる。

1. **LLM リース・バッチ（[llm/request.rs](../../crates/memnive-core/src/llm/request.rs#L25-L31), [L437](../../crates/memnive-core/src/llm/request.rs#L437), [llm/batch.rs](../../crates/memnive-core/src/llm/batch.rs#L227)）**:
   - 現行の `release_unbatched_llm_requests`・`list_llm_batches`・期限切れ処理（`expire`）は DB 全体を対象としているため、端末 A の再起動や時計ずれが端末 B の実行中リースやバッチを破壊し得る。
   - **対策**: `llm_batch` に `environment_id` 列を追加し、**1 つの `llm_batch` 配下の `llm_request` はすべて同一 `environment_id` に属する**不変条件を課す。`release_unbatched_llm_requests(environment_id)`・`list_llm_batches(environment_id)` および期限切れ失効 `expire` はすべて `environment_id` で絞る。
2. **Vector 削除・失敗解除（[vector.rs](../../crates/memnive-core/src/vector.rs#L369-L398)）**:
   - 現行の `delete_vectors(target_id)` と `clear_vector_failures(target_id)` は全 Scope の対象を消す。パターン C に従い複数環境が同じ `target_id` を共有している場合、端末 A の `delete_vectors` が他環境の Vector まで全消去してしまう。
   - **対策**: `delete_vectors(environment_id, target_id)`・`clear_vector_failures(environment_id, target_id)` とし、指定 `environment_id` 配下のパーティションに属する Vector／失敗印のみを消す。`vector_target` の登録行は、全環境の Vector と失敗印が 0 件になったときだけ削除する。

---

## 4. 横断検索・操作 API と LLM / Embedding の方針

### 4.1 操作カテゴリごとの指定単位

`Core` はステートレスを維持し、全公開操作を次の単位で整理する。

| 操作カテゴリ | 主な操作 | 入力の指定単位 | 戻り値・挙動の特徴 |
| --- | --- | --- | --- |
| **横断読取り** | `search`, `search_explain`, `find`, `profiles`, `recent_conversations` | `scope_ids` ＋ 任意の `environment_ids: Option<Vec<EnvironmentId>>` | `environment_ids` 省略時は読み取れる全環境を対象、指定時はその環境群に絞り込み。各ヒットに `scope_id` と `environment_id` の両方を返す。`SearchInput::conversations` の会話絞り込みキーは環境間の会話 ID 衝突を防ぐため **`(scope_id, environment_id, conversation_id)`** とする |
| **単一パーティション起点の読取り** | `get`, `get_knowledge`, `related`, `profile_history`, `conversation_context`, `export_memories` | `(scope_id, environment_id)` | 横断検索のヒットに付いた `(scope_id, environment_id)` をそのまま渡せば、別環境の原文・前後会話・プロフィール履歴も辿れる |
| **書込み・忘却・再構築・パーティション削除** | `save`, `save_many`, `forget`, `rebuild_conversation`, `rebuild_conversations`, `rebuild_topic`, `clear_scope`, `delete_scope` | `(scope_id, environment_id)` | 指定パーティション内のみで完結する。他環境データには触れない |
| **LLM 抽出・リース・バッチ・状態管理** | `run_llm_step`, `lease_llm_requests`, `complete/fail/cancel_llm_request`, `release_unbatched_llm_requests`, `list_active_llm_requests`, `begin_llm_batch`, `record_llm_batch_*`, `list_llm_batches`, `finish_llm_batch`, `llm_work_status`, `clear_llm_failures`, `reopen_entity_judgments`, `list_conversations`, `list_outdated_conversations`, `rebuild_outdated_conversation` | `environment_id`（＋対象 `scope_id` / `scope_ids`） | 自環境のパーティションおよび自環境所有のリース・バッチのみを扱う |
| **Vector 実行・管理** | `run_vector_step`, `count_missing_vectors`, `clear_vector_failures`, `delete_vectors` | `environment_id`（＋対象 `scope_ids` / `target_id`） | 自環境のパーティションの Vector・失敗印のみを操作する |
| **使用量・監視** | `record_llm_usage`, `llm_usage`, `llm_usage_by_interval`, `pending_scope_deletions` | `record_llm_usage` は `(scope_id, environment_id)`。集計系は `scope_ids` + 任意 `environment_ids` | 環境別の使用量集計・全体集計の双方に対応 |
| **環境・Scope 管理** | `create_environment`, `list_environments`, `create_scope`, `update_scope`, `list_scopes` | `Environment` / `Scope` 単位 | 環境一覧および論理 Scope と各環境の紐付き状態を参照できる |
| **バックエンド間移行（切替え）** | 明示的なアップロード（SQLite → PostgreSQL）／ダウンロード（PostgreSQL → 新規 SQLite 作成） | 移行元・移行先の接続先（＋対象 `environment_id` 等） | 実行操作のみを `Core` が提供し、実行・切替え制御は使用者（Worker）が行う |

- 横断読取りの内部では、`(scope_ids, environment_ids)` を該当する `partition_id` 集合へ展開して単一クエリで検索する。
- `find` / `profiles` の cursor 条件ハッシュには、`scope_ids` に加えて指定された `environment_ids`（省略の有無を含む）を含める。

### 4.2 LLM と Embedding（`vector_target`）の扱い（パターン C 採用）

- **LLM（`plan`・`contents`・`entity`）**:
  - 環境ごとに完全に独立しており、端末ごとに異なるモデル・プロバイダを使って問題ない。公開済みの Claim・Topic・Entity・共通プロフィールはテキストとグラフ構造として共有され、他環境からそのまま横断検索できる。
- **Embedding（`vector_target`）— パターン C**:
  - **`Core` は現行どおり複数 `target_id` の並存を許容し、環境間の統一を強制しない**（無駄な制限をかけない）。
  - **横断で意味検索を効かせたい場合の推奨運用**: 対象となる各環境で**同じ Embedding モデル・設定（`dimensions`・`max_chars` を含む同一 `target_id`）**を使う。同じモデルであれば、共有 Embedding サーバーを経由する必要はなく、各端末がクラウド API やローカル Ollama で個別に計算しても同一の Vector 空間を共有できる。
  - **異なる `target_id` や未計算環境が混在する場合の挙動**: `search` に渡された `Embedder` の `target_id` と一致する Vector を持つ環境は **字句＋意味検索** でヒットし、別 `target_id`（または Vector なし）の環境はエラーにならず **字句検索で横断ヒット** する。
  - **将来拡張の余地**: 複数 `target_id` 並存スキーマを維持するため、将来的に「複数 `Embedder`（モデル別 `min_similarity` 付き）を渡してターゲットごとに順位付け・統合する横断意味検索」を追加したくなってもスキーマ変更なしで対応できる。

---

## 5. SQLite / PostgreSQL 両対応のバックエンド設計

### 5.1 機能領域ごとの SQLite / PostgreSQL マッピング

| 機能領域 | SQLite バックエンド | PostgreSQL バックエンド | 統一・整合ポイント |
| --- | --- | --- | --- |
| **スキーマ構造** | `environment` / `scope` / `scope_environment` を含む統一スキーマ | 同一の論理構造（指定 PostgreSQL schema 内に作成可能） | 表現するデータモデル・制約・公開 API を完全一致させる |
| **主キー・識別子** | `INTEGER PRIMARY KEY AUTOINCREMENT`, 16B/32B `BLOB` | `BIGINT GENERATED ALWAYS AS IDENTITY`, `UUID` / `BYTEA`（8 節で確定） | 公開 ID（16B UUID / 32B digest）の変換規則を統一 |
| **字句索引** | 既存の FTS5（`unicode61` に符号化語を格納、[DBの設計](../design/database.md#字句索引)） | **符号化語の `TEXT[]` + GIN（`&&` = `search` OR、`@>` = `find` AND）を第 1 候補**とする | ICU4X + IPADIC + NFKC_Casefold による ASCII 符号化語を完全共有し、**100% 同じ字句一致意味論**を再現（※`to_tsvector` は独自トークナイズが走るため不可、`tsvector` 自体にも 1MB 上限があり 1MiB 原文で溢れ得るため `TEXT[]` が安全） |
| **Vector 格納・検索** | `*_vector` の `BLOB` を読み込み Rust で cosine 計算 | **`pgvector` の `vector` 型（拡張スキーマ）**で事前絞込み＋Rust `math::similarity` で最終採点（5.2 節参照） | SQLite と `candidates` 件数・字句ヒット時の類似度付与・同点規則まで完全一致させる |
| **配列条件・実行計画** | `json_each` + `unhex`, `INDEXED BY` / `NOT INDEXED` / `CROSS JOIN` | `= ANY($1)`、統計ベースオプティマイザ | PostgreSQL はネットワーク RTT・転送量を考慮し、クエリの一括化および本文転送の削減（5.4 節）を行う |
| **スキーマ検証と互換性** | `PRAGMA application_id` / `user_version` + `sqlite_schema` 一致比較 | `core_state`（またはメタ表）で `schema_version` / `rules_version` を管理し、共有 DB 運用のため公開前にマイグレーション・互換範囲判定・字句索引再構築を用意（5.3 節） | 複数端末の段階アップグレードで他端末が開けなくなる事故を防ぐ |
| **取消し（`Cancel`）** | `progress_handler`（1,000 VM ステップごと） | `CancelToken`（`pg_cancel_backend`）によるクエリ中断 | 呼出し側の `Cancel` 契約を共通化 |

### 5.2 PostgreSQL での `pgvector` 任意対応（2 段階スキーマ）と検索整合性

PostgreSQL 環境で `pgvector` 拡張が未導入でも Memory の保存・字句検索・知識抽出を使えるようにするため、スキーマを 2 段階に分ける。

1. **ベーススキーマ（`pgvector` 不要）**:
   - `environment`, `scope`, `scope_environment`, `scope_alias`, `scope_environment_alias`, `core_state`, `memory_input`, 字句索引, `section`, `claim`, `claim_evidence`, `claim_time`, `topic`, `topic_member`, `entity`, `entity_claim`, `entity_candidate`, `entity_profile*`, `extraction_*`, `llm_*`, `section_rebuild`, `vector_target`, `*_vector_failure`。
2. **Vector 拡張スキーマ（`pgvector` 必須）**:
   - `memory_vector`, `claim_vector`, `entity_vector`（`embedding vector NOT NULL` 列を持つ）。

動作規則：
- **`Core` オープン時**: `pg_extension` で `vector` 拡張の有無を確認する。未導入でもベーススキーマのみで正常に開ける（既に `vector` 拡張があれば Vector 拡張スキーマも作成／検証する）。
- **`pgvector` 未導入時の操作**:
  - `save`・`find`・`search(..., embedder = None)`・`related`・`get`・`forget`・`plan` / `contents`・`clear_vector_failures` はすべて動作する。
  - `run_vector_step`・`delete_vectors`・`Embedder` 付きの `search` に加え、Entity Vector を前提とする **`entity` 段階（`LlmWorkQuery::Entity` / `run_llm_step` の `entity`）** は永久に `waiting_for_vectors` で滞留するのを防ぐため、明示的なエラー（例: `Error::PostgresUnsupported("pgvector")`）を返す。
- **後からの有効化**: 管理者が `CREATE EXTENSION vector;` を実行した後に開き直せば、Vector 拡張スキーマを作成してそのまま意味検索・`entity` 同一性判断へ進める。
- **複数次元の同居と類似度計算の厳密一致**:
  - 1 テーブルに複数 `target_id`（異なる次元数）を同居させるため、PostgreSQL の `embedding` 列は次元未指定の `vector` とし、距離計算クエリではプランナの条件評価順による次元不一致エラーを防ぐ条件ガード（`CASE WHEN target_id = $1 AND vector_dims(embedding) = $dim THEN ... END` 等）を入れる。
  - **重要（字句ヒット類似度と float 誤差への対処）**: 現行 [search/candidates.rs](../../crates/memnive-core/src/search/candidates.rs#L218-L231) は「字句で一致した記録は `min_similarity` 未満でも類似度を保持して返す」「複数チャンクは最大値・同点は開始位置小を採る」仕様になっている。DB 側で単純に `>= min_similarity` で切り捨てると字句ヒットの類似度が失われ、float 誤差で閾値付近の判定も SQLite とズレる。そのため PostgreSQL 検索では、**「(ε の余裕を持たせた DB 側事前絞込み) OR (字句ヒット済みの記録キー)」の候補の Vector を取得し、最終的な閾値判定・類似度値・チャンク選択は Rust 側の `math::similarity` で確定する**。

### 5.3 複数クライアント同時接続（PostgreSQL）での整合性・同時実行・互換性

現行実装（[db.rs](../../crates/memnive-core/src/db.rs), [vector.rs](../../crates/memnive-core/src/vector.rs), [find/query.rs](../../crates/memnive-core/src/find/query.rs)）は「単一プロセス・単一ライター」で不変条件を成り立たせている。PostgreSQL で複数端末から同時接続しても壊れないよう、次の設計規則を必須とする。

| 課題領域 | 現行の前提（SQLite） | PostgreSQL（複数クライアント同時接続）での設計 |
| --- | --- | --- |
| **書込み直列化と分離レベル** | `BEGIN IMMEDIATE` による単一ライター。時刻を付けない書込み（Vector 保存・Scope 名更新・lease 等）も直列化され、確認→挿入の不変条件や `find` の `row_id <= memory_max` 境界が保たれる | **Phase 2 初版はすべての書込みトランザクション冒頭で固定キーの `pg_advisory_xact_lock` を取得し、SQLite と同じ単一ライター意味論を厳密に再現する**（`IDENTITY` 採番とコミット順の逆転・デッドロック・`check-then-insert` 競合を一括防止）。読取りトランザクションは **`REPEATABLE READ READ ONLY`** に固定する。並行度向上（パーティション単位ロック等）は実測ボトルネック確認後に検討する |
| **時刻の単調性と時計ずれ防止** | 各プロセスの OS 時計（`record_clock`）と `core_state.last_write_at` の `max(clock, last + 1)`。`llm/request.rs` の `expire` も OS 時計 | 端末間の時計ずれで全環境の `saved_at` / `known_from` が未来に飛ばされたり他端末の有効リースが失効するのを防ぐため、**PostgreSQL では記録時刻および lease 期限判定を PostgreSQL サーバー時計（`clock_timestamp()`）に一本化**し、`core_state.last_write_at` を単一ライターロック下で単調更新する |
| **削除と読取りの重なり（`delete_seq` 相当）** | 読取り開始前後でインメモリ `delete_seq` を比較し、削除確定と重なったら再読取りする（`forget` 完了後に返る読取りは消去内容を含まない契約） | MVCC スナップショットだけでは削除前の古いスナップショットを返してしまうため逆効果。削除トランザクション内で `core_state.content_deletions` を加算し、**読取りトランザクション終了後に別文（最新スナップショット）で `content_deletions` を読み直し、開始時と違っていれば読取りを再実行する**契約にする |
| **`vector_save` の 2 トランザクション跨ぎ排他** | インメモリ `vector_save: Mutex<()>` が読取り（`prepare_save`）と書込みの 2 トランザクションを囲み、Entity Vector の相互見落としを防ぐ（[vector.rs](../../crates/memnive-core/src/vector.rs#L303-L333)） | 書込み側だけの `pg_advisory_xact_lock` では読取り同士の並行による見落としを防げない。**`prepare_save` から書込みまでを 1 つの書込みトランザクションにまとめる**か、**1 接続に固定したセッションレベル `pg_advisory_lock`** で囲む |
| **`query_vector_cache` の他端末削除検知** | 自プロセスの `forget` / `delete_scope` / `clear_scope` / `delete_vectors` 完了時にメモリを消去 | `core_state` の `vector_deletions` および `content_deletions` を検索時の読取りで確認し、変化していれば自プロセスのキャッシュを破棄する |
| **隠しパーティション削除（Sweeper）** | 単一プロセス専用スレッドが順に削除 | 書込みロック配下（または将来並行化時に `FOR UPDATE SKIP LOCKED`）で複数クライアント間の重複実行を防ぐ |
| **ネットワーク越しの書込み再試行と確定結果不明** | ローカルファイルのため通信切断なし（`Core::write` は `FnOnce`） | `COMMIT` 途中の接続断ではエラーが返っても確定済みになり得る。`Core::write` のリトライ設計（`FnMut` 化するか、一時断は呼び出し側再試行に委ねるか）と、書込み冪等性（`dedupe_key` の推奨、`forget` の冪等再送）を明文化する |
| **複数端末の段階アップグレード（スキーマ／語規則の版）** | リリース前はスキーマ文字列完全一致・`RULES_VERSION` 一致のみ（不一致は `SchemaMismatch`） | 共有 PostgreSQL では 1 台だけアップグレードすると他端末が開けなくなる。PostgreSQL 実運用・公開前に **`schema_version`＋マイグレーション・互換バージョン範囲判定・原文および公開済み知識からの字句索引再構築操作** を整備する |

### 5.4 ネットワーク RTT・本文転送量・物理消去・バックアップ・移行

- **ネットワーク RTT と本文転送量への配慮**:
  - 単一ライターロックの保持時間は「トランザクション内の DB 往復回数 × RTT」に比例するため、`save_many`・知識公開・バッチ削除・詳細取得の N+1 クエリを `ANY($1)`・一括 `INSERT`・パイプライン化で削減する。
  - **WAN 越しの字句検索における本文転送量**: 現行 [search/candidates.rs](../../crates/memnive-core/src/search/candidates.rs#L589-L591) は OR 字句ヒットごとに最大 1MiB の `body` を全候補分読み込んでいる。リモート PostgreSQL で問題化しないよう、DB 側で一致語集合（またはトークン配列）を先に返して 1 次採点し、上位候補のみ本文を取得する 2 段階化を設計視野に入れる。
- **物理消去の保証差分**:
  - SQLite は従来どおり `PRAGMA secure_delete = ON` + FTS5 `secure-delete` + `wal_checkpoint(TRUNCATE)` によるファイル単位の物理消去を維持する（[DBの設計](../design/database.md#削除とファイル)）。
  - PostgreSQL は MVCC の仕様上、`DELETE` 直後のディスクバイト上書きを保証できず、`autovacuum` 待ち領域に加えて WAL アーカイブ・PITR ベースバックアップ・レプリカにも削除前のデータが残り得る。PostgreSQL バックエンドでは「削除確定と同時に全クエリから論理的に完全不可視とし、物理消去・保護は PostgreSQL 側の運用（ストレージ暗号化・WAL/バックアップ保持方針・autovacuum）に委ねる」と仕様上明確に区別し、実装時に [DBの設計](../design/database.md)・[Memoryと知識グラフのアーキテクチャ](../design/memory-and-knowledge-graph.md) の忘却保証をバックエンド別に更新する。
- **バックアップとバックエンド間移行（双方向切替え）**:
  - `backup` / `Core::restore` は SQLite ファイル専用操作とし、PostgreSQL では非対応エラーを返す（PostgreSQL は `pg_dump` / PITR 等で運用）。
  - ローカル SQLite と PostgreSQL の間で運用を切り替える際、`export_memories` 経由では知識グラフ・`saved_at`・`known_from` 履歴・Vector が失われ LLM 再抽出コストが発生するため、**公開済み知識グラフ・履歴・Vector を保持した双方向の明示的移行操作**を提供する：
    - **SQLite → PostgreSQL（アップロード）**: ローカル SQLite のデータを指定した PostgreSQL エンドポイントへアップロードし、PostgreSQL 運用へ切り替え可能にする。
    - **PostgreSQL → SQLite（ダウンロード）**: PostgreSQL 上の対象データをダウンロードして新しい SQLite ファイルを作成し、ローカル運用へ切り替え可能にする。
  - **責務分離**: 定期同期や自動切替えは持たず、**`Core` は明示的な実行操作を提供するだけ**とする。いつ実行するか、切替え前後の書込み停止・接続先変更・旧ファイルの扱いなどは使用者（Worker）側が制御する。

### 5.5 同期 API vs 非同期 API とクレート構成

- **クレート・feature 構成**:
  - デフォルトは SQLite のみ（余計な依存を増やさない）。PostgreSQL バックエンドは Cargo feature（例: `postgres`）で有効化する。
  - DB 非依存のドメイン層（[text/](../../crates/memnive-core/src/text) の字句処理・[search/conditions.rs](../../crates/memnive-core/src/search/conditions.rs) の 3 値時間論理・RRF・原文 Rerank・プロンプト構築と検証）と、バックエンド永続化層（SQLite / PostgreSQL）の責務を分離する。
- **公開 API の同期／非同期の比較**:
  - **非同期化案**: `tokio-postgres` + 接続プール + `CancelToken` および HTTP 部品（`HttpEmbedder` / `HttpGenerator`）をスレッド占有や内部ランタイム二重持ちなしに統合できる（SQLite バックエンドのみ内部で `spawn_blocking`）。
  - **同期維持案**: 同期ラッパーである `postgres` クレートも `CancelToken` をサポートしており、現行 [api/transport.rs](../../crates/memnive-core/src/api/transport.rs) と同じ方針で既存約 40 ファイルの同期 API とテストを保ったまま導入できる。
  - 非同期化による変更コストと、接続プール・HTTP 統合の恩恵を比較し、Phase 1 着手前に確定する（8 節）。

---

## 6. プライバシー・セキュリティと将来拡張

- **クライアント側伏字化（Redaction）の維持**: 現行どおり秘密情報は保存前に呼び出し側（Worker 等）が伏字化する原則（[Memoryと知識グラフのアーキテクチャ](../design/memory-and-knowledge-graph.md#全体構成)）を維持し、平文の秘密がローカル DB・ネットワーク・PostgreSQL のいずれにも出ないようにする。
- **PostgreSQL 接続セキュリティと脅威モデルの明文化**:
  - リモート接続時は証明書検証を行う **`sslmode=verify-full`** を既定・推奨とし（`require` は中間者攻撃を防げないため非推奨）、個人利用でも Tailscale / WireGuard / VPN 等のプライベートネットワーク経由を推奨する。
  - **脅威モデルの前提変化**: 単一ローカル SQLite（[過剰実装と判断した指摘一覧](../design/over-engineering.md#判断の前提共通の線引き)）と異なり、全端末に同一の PostgreSQL 権限を渡す最小構成では、最も守りが弱い端末（VPS・コンテナ等）が侵害されると他環境の記憶の読取り・削除まで波及し得る。この前提変化を設計文書へ明記し、対策を段階的に選べるようにする：
    - **最小構成**: 信頼済み個人端末群＋`verify-full`＋VPN。
    - **運用強化（任意・推奨）**: 環境ごとの PostgreSQL ロール＋`scope_environment.environment_id` を基準に**書込み・削除を自環境のみに強制する RLS（Row-Level Security）**を DB 側で適用可能にする（`Core` は全書込みを自環境の `partition_id` に閉じる設計のため RLS と干渉しない）。
- **将来拡張への布石**:
  - **別接続方式（API ゲートウェイ・MCP サーバー・複数ユーザー共有）**: `Core` が接続状態も認可も持たないステートレス設計のため、前段に認証・ACL 層を挟んで操作ごとに許可済みの `scope_ids` / `environment_id` を渡す構成へそのまま拡張できる。
  - **大規模 Vector 検索（HNSW）**: `target_id` ごとの部分式インデックスで段階的に導入できる。ただし `pgvector` の `vector` 型 HNSW は **2,000 次元上限**（`halfvec` は 4,000 次元上限）のため、3,072 次元モデル等を使う場合の制約と、ANN 導入時の `candidates` 概算許容契約に留意する。
  - **複数 `Embedder` 横断意味検索**: スキーマを変えずに `search` 入力の拡張だけで対応可能。
  - **グラフ特化分析（外部投影）**: 必要になれば PostgreSQL を正本として外部グラフ DB 等へ非同期投影できる。

---

## 7. 段階的ロードマップ

### Phase 1: 統一スキーマ（`Scope × Environment`）と境界整理（SQLite 先行）
1. 公開 API の同期／非同期方針、および `Environment`・論理 `Scope`・パーティションの操作仕様を確定する。
2. SQLite スキーマへ `environment`・`scope_environment`・`scope_environment_alias`（複合 FK）・`llm_batch.environment_id`・`core_state.content_deletions` を導入し、下位 16 テーブルを `partition_id` へ移行、`clear_scope` を O(1) パーティション入替えへ刷新する。
3. 横断読取り（`scope_ids` + 任意 `environment_ids`、ヒットへの `environment_id` 付与、`(scope_id, environment_id, conversation_id)` 指定）と、環境単位の書込み・削除・リース／バッチ分離・Vector 削除分離を実装する。
4. 純粋ドメインロジックと永続化アクセス層の境界を切り出し、PostgreSQL 実装を差し込める構造にする。

### Phase 2: PostgreSQL バックエンド（ベーススキーマ＋字句検索・全機能）
1. `postgres` feature として接続プール・単一ライター直列化（`pg_advisory_xact_lock`）・`REPEATABLE READ READ ONLY` 読取り＋削除カウンタ再読取り・サーバー時計（`clock_timestamp()`）・`CancelToken`・スキーマ初期化を実装する。
2. 符号化語の `TEXT[]` + GIN による字句検索と、ネットワーク RTT を考慮した主要クエリの一括化を実装する。
3. `pgvector` 未導入の PostgreSQL 上で、SQLite と同一の契約テストスイート（字句一致・3 値時間論理・忘却・複数環境横断・複数クライアント同時実行）で動作互換を検証する。
4. 共有 DB 運用の前提となる `schema_version`・互換判定・マイグレーション・字句索引再構築、および SQLite ↔ PostgreSQL 間の明示的なアップロード／ダウンロード（新規 SQLite 作成）操作を整備し、既存設計文書（忘却保証・脅威モデル）をバックエンド別に更新する。

### Phase 3: `pgvector` 拡張スキーマ（Vector 保存・意味検索・Entity 候補）
1. `pgvector` 拡張検出・Vector 拡張テーブルの遅延作成・未導入時の明示エラー（`entity` 段階含む）を実装する。
2. 次元一致ガード付きの DB 事前絞込み（ε 余裕＋字句ヒットキー）＋ Rust 側 `math::similarity` 最終採点、および `vector_save` の 2 トランザクション跨ぎ排他を実装する。
3. SQLite と同一の Vector・意味検索・Entity 同一性判断・異 `target_id` 混在（パターン C）テストで整合性を検証する。

### Phase 4: 実測チューニングと必要に応じた拡張
- WAN / リモート RTT 環境での実測（ロック保持時間・OR 字句検索時の 2 段階本文取得・パーティション単位ロック緩和の要否）、大規模データ時の `target_id` 別部分 HNSW（2,000 次元制約/`halfvec` 考慮）検討、必要に応じたゲートウェイ／RLS 運用の整備へ進む。

---

## 8. 実装着手前に確定する詳細事項（Open Questions）

- [ ] **公開 API の同期／非同期**: 約 40 ファイルの非同期化コストと、`tokio-postgres` / `HttpEmbedder` / `HttpGenerator` 統合の利点を天秤にかけ、非同期化するか `postgres` クレート（`CancelToken` 対応）で同期維持するかを決定する。
- [ ] **PostgreSQL の ID 型と `partition_id` の型**: 公開 UUID を `UUID` 型にするか SQLite と同じ `BYTEA` に揃えるか。`partition_id` は整数サロゲートキー（`BIGINT` / `INTEGER`）にするか UUID にするか。
- [ ] **環境共通別名の範囲**: `git_remote` は環境横断の共通鍵として自然だが、`display_name` や `import_label` まで環境共通にすると別プロジェクトの同名衝突が起き得る。共通別名を `git_remote` 等に限定するか、現行どおり全種別を共通にするかを決定する。
- [ ] **論理 `Scope`・Global パーティション・`Environment` の終了処理**:
  - 最後のパーティション削除時に論理 `Scope` 行を自動で消すか、明示的な論理 `Scope` 削除操作（残存パーティション 0 のときのみ成功）を分けるか。
  - 環境単位の Global パーティションは削除不可（現行 `GlobalScopeUndeletable`）を維持するか、環境退役（`delete_environment`）時のみ削除を許すか。
  - 端末再インストール等で `EnvironmentId` を失った際の保存場所・引き継ぎ運用（Worker 側責務）。
- [ ] **環境ごとの Entity 重複の UX 許容**: 環境ごとに独立した Entity を持つため、`profiles` では同一実体が環境数ぶん並び、`related` は単一パーティション内に閉じる。この挙動を仕様として許容する（必要なら UI / MCP 側で環境ラベル付き表示する）ことを確認する。
- [ ] **書込みリトライと同一 `Environment` 二重起動防止**: ネットワーク切断時の `Core::write` 再試行方針（`FnMut` 化するか呼び出し側冪等再送に委ねるか）、および同一 `Environment` への誤った二重 Worker 起動を `Core` のセッションロックで防ぐか Worker 側責務に留めるか。
- [ ] **ストレージ抽象の粒度**: 既存コードの SQL を「方言差分だけ吸収する薄い層」で共通化するか、「操作グループ単位のバックエンド trait」で分離するか。
