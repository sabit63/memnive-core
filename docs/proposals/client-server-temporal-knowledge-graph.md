# サーバークライアント型時系列知識グラフへの拡張設計（環境別記憶の横断参照）

- **作成日**: 2026-11-22
- **最終更新**: 2026-11-22（2026-11-24 にリンクと現行モデルとの差分注記を整理）
- **ステータス**: 設計検討中（基本方針・DB ターゲット整理済み）
- **関連文書**:
  - [Memoryと知識グラフのアーキテクチャ](../design/memory-and-knowledge-graph.md)
  - [検索構造](../design/search.md)
  - [知識グラフ構築時のLLM呼出し](../design/llm-execution.md)
  - [DBの設計](../design/database.md)
  - [Workerの責務](../design/worker-responsibilities.md)

> [!NOTE]
> この設計案は、Entity 同一性判断に `entity_judgment`（`same` / `different` の連結成分・矛盾検出）を用いていた時点の検討です。現行の `core` は共通プロフィール方式（`entity_profile`・`entity_profile_member`・`entity_profile_name`、[entity_profiles.rs](../../crates/memnive-core/src/entity_profiles.rs)）へ移行しているため、実装に着手する際は同期対象やグラフ関係取得を共通プロフィール方式に合わせて見直します。

## 目次

- [1. 目的と確定した前提](#1-目的と確定した前提)
- [2. 基本アーキテクチャ](#2-基本アーキテクチャ)
- [3. Scope 連携モデル（サーバー側カタログ層）](#3-scope-連携モデルサーバー側カタログ層)
- [4. 定期増分アップロードの設計（DB 非依存の同期契約）](#4-定期増分アップロードの設計db-非依存の同期契約)
- [5. Embedding（`vector_target`）を連携時点で揃える 2 パターン](#5-embeddingvector_targetを連携時点で揃える-2-パターン)
- [6. サーバー側ストレージ抽象化と DB バックエンド方針](#6-サーバー側ストレージ抽象化と-db-バックエンド方針)
- [7. 検索・プライバシー・運用の設計](#7-検索プライバシー運用の設計)
- [8. 段階的ロードマップ（過剰実装を避ける進め方）](#8-段階的ロードマップ過剰実装を避ける進め方)
- [9. 残っている設計確認事項（Open Questions）](#9-残っている設計確認事項open-questions)

---

## 1. 目的と確定した前提

### 目的
複数環境（自宅 PC・会社 PC・VPS・コンテナ等）でそれぞれ蓄積した記憶について、**別環境の記憶を横断して参照・思い出しできること**、および**環境情報を含めて時系列に追えること**。

### 現時点で確定した設計前提

| 項目 | 決定内容 | 設計上の帰結 |
| --- | --- | --- |
| **主用途** | 参照・思い出しが主。環境別に横断検索でき、環境情報も時系列に追える | 複数環境の検索結果を環境ラベル付きで統合できればよく、書き込み統合は不要 |
| **LLM 抽出の実行場所** | 各クライアント（ローカル環境） | 各環境が自分の `memnive-core`（SQLite）と LLM 抽出パイプラインを所有する |
| **Scope の連携方法** | ローカルからサーバーへ接続する際に、連携対象の Scope を追加・紐付けする | Opt-in の選択的 Scope 連携。ローカル専用 Scope を残せる |
| **環境別データと矛盾** | 同じ論理 Scope でも環境別に独立したデータを持つ。環境間の矛盾は許容する | グラフの単位を `(論理 Scope × 環境)` で分離し、グラフ同士のマージ・衝突解決を行わない |
| **オフライン参照** | 不要（別環境がオフラインの際のライブ問い合わせや、他環境データのローカル複製はしない） | オンライン時にサーバーへ上がっている各環境のデータを参照する構成で十分 |
| **Embedding の扱い** | サーバーに Embedding エンドポイントを設定するなど、連携時点で `vector_target` を揃える | 全環境で同一の Vector 空間を共有でき、1 回のクエリ Vector 生成で横断意味検索できる |
| **同期方式** | 各クライアントからサーバーへ、一定時間ごとに増分アップロードする | 各 `(論理 Scope × 環境)` は単一ライターの一方向 Push 同期で完結する |
| **サーバー DB ターゲット** | **SQLite** と **PostgreSQL** を狙う（**Neo4j は参考程度**） | クライアント↔サーバー同期契約とドメインロジックを DB 非依存にし、サーバーの永続化層を SQLite / PostgreSQL で差し替え可能にする |

---

## 2. 基本アーキテクチャ

### 全体像：ローカル主権（環境別独立グラフ）＋ サーバー横断参照ハブ

各クライアントはローカルの `memnive-core`（SQLite）で保存・抽出・忘却まで完結させ、連携対象 Scope の公開済みデータを定期的にサーバーへ増分アップロードする。

サーバー側は **`(論理 Scope × 環境)` ごとに独立したレプリカ Scope** を保持し、横断検索・取得を提供する。バックエンドは **SQLite（軽量・単一ノード構成）** と **PostgreSQL（同時アクセス・スケール構成）** の双方をターゲットとする。

```text
[クライアント: mac-home]                    [サーバー]
  ローカル Core (SQLite)                      API / 認証 / カタログ層
  ├─ Scope(project-A) ──定期増分Upload──▶     (environment / logical_scope / binding)
  ├─ Scope(global)    ──定期増分Upload──▶         │
  └─ Scope(private)   (未連携・ローカルのみ)      ▼
                                              DB 非依存ドメイン層
[クライアント: vps-linux]                     (字句採点 / 3値時間論理 / RRF)
  ローカル Core (SQLite)                          │
  ├─ Scope(project-A) ──定期増分Upload──▶         ▼
  └─ Scope(global)    ──定期増分Upload──▶     ReplicaStore (差し替え可能)
                                                ├─ SQLite バックエンド (memnive-core)
                                                └─ PostgreSQL バックエンド (+ pgvector)
                                                ※ 参考: Neo4j へのグラフ投影（将来拡張）
```

### この構成でそのまま活かせる `memnive-core` の強み

- **横断 `search` の単一 RRF**: 論理 Scope に紐づく全環境のレプリカ Scope 群をまとめて 1 クエリで順位付けできる（環境ごとの RRF を後から結合する歪みが起きない）。
- **横断 `find` の時系列ソートとステートレス cursor**: 複数環境の記録を 1 本の時系列として漏れなく辿れる。
- **環境間のグラフ汚染が構造的にゼロ**: `claim_judgment`・`entity_profile`（検討当時の `entity_judgment` を含む）はすべて `(論理 Scope × 環境)` の Scope 内に閉じるため、別環境同士の誤撤回や Entity 汚染が起きない。
- **結果への環境タグ付けが自明**: 各ヒットが属するサーバー側 `scope_id` から `(logical_scope, environment)` を引き直して返せる。
- **協調的中断（`Cancel`）**: クライアント切断・タイムアウトをサーバー側のクエリ実行へ伝播できる（[db.rs](../../crates/memnive-core/src/db.rs#L88-L98)）。

---

## 3. Scope 連携モデル（サーバー側カタログ層）

サーバーはレプリカデータとは別にカタログ層を持ち、ローカル Scope と論理 Scope の紐付けを管理する（PostgreSQL 採用時は同一 DB 内の管理テーブルとして一体運用できる）。

```text
LogicalScope（例: project "memnive-core", global）
  ├── Environment "mac-home"  ── ScopeBinding ── server_scope_1 (local_scope: A)
  ├── Environment "mac-work"  ── ScopeBinding ── server_scope_2 (local_scope: B)
  └── Environment "vps-linux" ── ScopeBinding ── server_scope_3 (local_scope: C)
```

### カタログの主要エンティティ
- **`environment`**: `environment_id`, `name`（表示名）, 認証主体との紐付け, `last_synced_at`
- **`logical_scope`**: `logical_scope_id`, `kind`（`global` / `project`）, `name`, 共通別名（`git_remote` 等）
- **`scope_binding`**: `(logical_scope_id, environment_id)` → `server_scope_id`, `local_scope_id`, `active_generation`, `synced_write_at`, `synced_delete_epoch`, 権限・有効状態

### 設計上のポイント
- **`project_path` の扱い**: 現行 `scope_alias` の `project_path`（[schema.sql](../../crates/memnive-core/src/schema.sql#L65-L71)）は環境ごとに異なるため、サーバー側のグローバル一意制約には入れずローカル解決専用とする。サーバー側で同一 `logical_scope` を束ねる鍵には `git_remote` や明示指定の `logical_scope_id` / 名前を使う。
- **`scope_single_global` 制約への対処**: 現行 [schema.sql](../../crates/memnive-core/src/schema.sql#L63) は `kind = 'global'` を DB 全体で 1 行に制限している。サーバー側で複数環境の Global Scope を受け入れるため、レプリカ用の種別（例: `replica`）を許容するか、論理種別（`global` / `project`）の管理をカタログ層へ寄せる。
- **環境の退役・連携解除**: 環境を破棄する際は、該当する `scope_binding` を解除しサーバー側 `server_scope_id` を削除するだけで他環境に影響なく消去できる。

---

## 4. 定期増分アップロードの設計（DB 非依存の同期契約）

SQLite と PostgreSQL（および将来の別バックエンド）のどれでもクライアント実装を変えずに済むよう、**クライアント↔サーバー間の同期プロトコルは公開 UUID ベースの論理グラフ契約**として定義する（SQLite の `row_id`・ページ差分・FTS5 内部形式はワイヤープロトコルに出さない）。

### 4.1 同期対象を「確定済み原文＋公開済み知識」に限定する

サーバー側のレプリカ Scope は検索・取得専用であり、サーバー上で LLM 抽出を回さないため、ローカルの作業途中状態は送らない。

- **アップロード対象**:
  - `memory_input`（確定済み原文）
  - 公開済みの `section` / `claim` / `claim_evidence` / `claim_time` / `topic` / `topic_member` / `entity` / `entity_claim`（`known_from IS NOT NULL`）
  - `claim_judgment` / `entity_profile` / `entity_profile_member` / `entity_profile_name`（`known_from`・`known_to` を含む履歴。※検討当時は `entity_judgment` も含んでいたが現行では廃止。※検討当時の `claim` の段階と `claim_judgment`・`claim_candidate` も現行では廃止）
  - 共通 `vector_target` の `memory_vector` / `claim_vector` / `entity_vector`（5 節の採用方式による）
- **アップロード対象外**:
  - `extraction_draft`・未公開の Claim / Topic / Entity（`known_from IS NULL`）
  - `entity_candidate` / `claim_candidate`
  - `llm_failure` / `vector_failure` / `llm_usage`

### 4.2 物理削除の伝播：墓標を作らず `delete_epoch` でフル置換へ倒す

`memnive-core` は `forget`・`rebuild_conversation`・`rebuild_topic`・`clear_scope` で墓標を残さず物理削除する（[Memoryと知識グラフのアーキテクチャ](../design/memory-and-knowledge-graph.md#忘却)）。削除 ID ごとの差分同期（CDC）や墓標テーブルを持ち込む代わりに、ローカル Scope ごとに **`delete_epoch`（削除・再構築・復元が起きたらインクリメントする整数）** を 1 列持つ。

| ローカルの状態変化 | 定期アップロードの方式 |
| --- | --- |
| 通常の保存・抽出公開・判断更新のみ（`delete_epoch` 変化なし） | **増分アップロード**: 前回同期の `synced_write_at` 以降に追加・`known_to` 更新されたレコードのみ送信して適用 |
| `forget` / `rebuild_*` / `clear_scope` / `restore` が発生（`delete_epoch` が進んだ） | **対象 Scope のみフル置換（Replace）**: 対象 Scope の現存公開データを送り、サーバー側レプリカを入れ替え |

### 4.3 時刻・整合性・世代切替
- **元時刻の保持**: クライアント側の `saved_at`・`known_from`・`known_to` をそのまま保存し、環境ごとの時系列と過去時点検索を維持する。サーバー側の `last_write_at` は取り込みデータの最大時刻以上に進めて（`max`）、`find` の `known_at` 切り詰め整合性を保つ。
- **フル置換の原子性**: SQLite / PostgreSQL では小規模 Scope は 1 トランザクションで `DELETE + INSERT` できる。大規模 Scope やロック競合を避けたい場合（また将来別バックエンドを載せる場合）に備え、新 `generation` を投入してからカタログの `active_generation` を原子的に切り替え、旧世代を非同期 GC する **世代切替（Generation Swap）** を採れる設計にしておくと無停止で安全に入れ替えられる。

---

## 5. Embedding（`vector_target`）を連携時点で揃える 2 パターン

サーバーに Embedding エンドポイントを設定して全環境の `vector_target` を揃える実装には、Vector 計算の担当場所により 2 パターンがある。

| パターン | 仕組み | メリット | 注意点 |
| --- | --- | --- | --- |
| **A. サーバーが Embedding プロキシを提供し、クライアントが計算して送る** | 連携時にサーバーが認証付き Embedding エンドポイントと `vector_target` 仕様を配布。クライアントはローカル検索にも同じ Vector を使い、増分アップロード時に Vector も同梱する | ・Embedding 呼出しが 1 回で済む（コスト最小）<br>・API キーを各クライアントへ配らずに済む<br>・ローカルとサーバーで意味検索の挙動が完全一致 | ・アップロード帯域に float32 Vector が乗る<br>・クライアントの Embedding 実行がサーバー到達性に依存する |
| **B. テキスト・知識のみアップロードし、サーバー側で共通 Vector を生成する** | クライアントは原文・公開済み知識のみ増分アップロード。サーバー側の Worker が共通 Embedding エンドポイントで Vector を生成する | ・アップロードが非常に軽量<br>・クライアント側はローカルモデル（Ollama 等）でオフライン完結できる | ・ローカルとサーバーで Embedding 計算が二重になる<br>・アップロード直後〜サーバー Vector 生成完了まで一時的に字句検索のみになる |

---

## 6. サーバー側ストレージ抽象化と DB バックエンド方針

SQLite と PostgreSQL の双方を無理なく支え、将来の拡張余地も残すため、**純粋ドメインロジック**と**永続化・候補抽出層（`ReplicaStore`）**を分離する。

### 6.1 責務の境界

- **DB 非依存で共通化するドメイン層（Rust 共有ロジック）**
  - 語の抽出・符号化・文単位字句採点・抜粋生成（[text/](../../crates/memnive-core/src/text)）
  - 4 時間軸の境界解決と 3 値論理判定（[conditions.rs](../../crates/memnive-core/src/search/conditions.rs)）
  - RRF スコア合成・並べ替え規則
  - 共通プロフィール参照ロジック（[entity_profiles.rs](../../crates/memnive-core/src/entity_profiles.rs)。※検討当時の `same`/`different` 矛盾検出は廃止済み）
  - レプリカ差分フォーマットの型定義・バリデーション
- **バックエンドごとに実装する `ReplicaStore` 層**
  - 同期適用（増分適用／フル置換・世代切替）
  - 候補抽出（符号化トークン一致、Vector 近傍探索、期間＆Scope 絞込み）
  - 関係取得（`claim_judgment`・`entity_profile`・`entity_profile_member`・`entity_profile_name`・`topic_member`）
  - `get` / `get_knowledge` / `find` のページング取得

### 6.2 ターゲット DB（SQLite / PostgreSQL）の設計マッピング

| 機能領域 | SQLite バックエンド | PostgreSQL バックエンド | 仕様の統一ポイント |
| --- | --- | --- | --- |
| **主な用途** | 個人マルチデバイス・軽量セルフホスト・最小運用 | 複数環境からの同時アップロード・チーム共有・大容量運用 | クライアント・API 契約は完全共通 |
| **カタログ層** | サーバー管理テーブル（同一または隣接 SQLite） | レプリカと同じ PostgreSQL 内のスキーマ | `environment` / `logical_scope` / `scope_binding` |
| **字句検索（語の完全一致）** | 既存の FTS5（`unicode61` に符号化語を格納、[DBの設計](../design/database.md#字句索引)） | 同じ符号化語列を `TEXT[]` + GIN（または `simple` 設定の `tsvector` + GIN）へ格納 | 言語別 stemmer を使わず、ICU 符号化語の完全一致で 100% 同じ検索意味論を再現 |
| **Vector 検索** | `memory_vector` 等の全件 cosine 計算 | `pgvector`（`vector` 型 + HNSW / IVFFlat インデックス、Scope・時刻条件との併用） | API の `total_candidates` は ANN 時の概算／下限も許容する契約にしておく |
| **グラフ関係取得** | `scope_id` 単位のインデックス参照＋Rust 側関係展開 | 同左、または `WITH RECURSIVE` による走査 | 共通プロフィール所属・`claim_judgment` 判定は共通ドメイン層で統一 |
| **同時実行・ロック** | 単一ライター＋読取り接続プール（`READERS` 設定化） | MVCC による高並列読み書き、Scope 単位の論理時刻管理 | SQLite のグローバル 1 行 `core_state` 依存をサーバー API へ漏らさない |

### 6.3 Neo4j（参考・将来の選択肢）

Neo4j は初期実装の対象には含めず、**将来「環境を跨いだ多ホップ探索」「訂正・撤回チェーンの追跡」「時系列知識グラフの可視化」などのグラフ特化要件が強くなった場合の参考構成**として位置づける。

- **自然なマッピング**:
  - ノード: `(:Environment)`, `(:LogicalScope)`, `(:Memory)`, `(:Topic)`, `(:Claim)`, `(:Entity)`, `(:EntityProfile)`
  - リレーション: `[:EVIDENCED_BY]`, `[:IN_TOPIC]`, `[:MENTIONS {is_target}]`, `[:JUDGED_CLAIM {decision, known_from, known_to}]`, `[:HAS_MEMBER {known_from, known_to}]`
- **現実的な組み込み方**:
  - 最大 1MiB の原文（`memory_input.body`）の大量保管や 1 トランザクションでの大規模 Scope 置換はグラフ DB 単体では負荷が高くなりやすいため、**PostgreSQL を正本（原文・カタログ・厳密時系列・同期受口）とし、公開済み知識グラフ部分だけを Neo4j へ非同期投影するハイブリッド構成**が最も扱いやすい。
  - 上記 4 節の公開 UUID 論理契約と世代切替（`generation`）を押さえておけば、後から Neo4j 投影を追加する際もクライアントや同期 API を変更せずに済む。

---

## 7. 検索・プライバシー・運用の設計

### 横断検索と参照の UX
- **検索クエリ**: `logical_scope`（複数可）＋ 任意の `environment_ids` フィルタ（全環境／特定環境のみ／自環境除外など）を受け取り、カタログ層でサーバー側 `scope_id` 一覧へ展開して検索を実行する。
- **返却メタデータ**: すべてのヒットに `logical_scope_id`・`environment_id`・`environment_name` を付与する。
- **詳細取得（`get` / `get_knowledge`）**: 検索結果の参照札（`ref`）に `environment_id` を含めることで、別環境のヒットから原文全文や知識詳細をそのまま辿れるようにする。

### セキュリティとプライバシー境界
- **伏字化（Redaction）**: 現行どおりクライアント側で保存前に伏字化する原則（[Memoryと知識グラフのアーキテクチャ](../design/memory-and-knowledge-graph.md#全体構成)）を維持し、平文の秘密情報がローカル DB・ネットワーク・サーバーのいずれにも出ないようにする。
- **認証・認可**: サーバー境界で環境／ユーザーごとの認証と `logical_scope`・`scope_binding` に対する ACL（読み取り・アップロード・連携解除）を強制する。

---

## 8. 段階的ロードマップ（過剰実装を避ける進め方）

### Step 1: 契約定義と `memnive-core` の最小拡張
1. **DB 非依存のレプリカ転送スキーマ定義**: 公開 UUID ベースの増分バッチ／フルスナップショット形式を確定する。
2. **ローカル側 `memnive-core` 拡張**:
   - Scope ごとの `delete_epoch` 追加（`forget`・`rebuild_*`・`clear_scope`・`restore` で更新）。
   - `(scope_id, since_write_at)` からの増分エクスポートと Scope フルスナップショット出力 API を追加。
3. **共通ドメインロジックの切り出し整理**: サーバー側でも再利用する字句処理・3 値時間論理・RRF・共通プロフィール参照の境界を明確にする（[db.rs](../../crates/memnive-core/src/db.rs#L31) の `READERS` 設定化、サーバー側での複数 Global レプリカ許容を含む）。

### Step 2: サーバー（横断参照ハブ）と SQLite バックエンド実装
1. **カタログ層・認証・Scope 連携 API**: `environment` / `logical_scope` / `scope_binding` 管理と接続時連携フロー。
2. **`ReplicaStore` trait と SQLite 実装**: 増分適用・フル置換（または世代切替）・横断 `search` / `find` / `get` / `get_knowledge`。
3. **クライアント定期アップロードワーカーと Embedding 統一**: 一定間隔で `delete_epoch` / `synced_write_at` を比較して同期。
4. **API / MCP 公開**: HTTP/gRPC または Streamable HTTP MCP で環境メタデータ付き結果を返却し、切断を `Cancel` へ伝播。

### Step 3: PostgreSQL バックエンド（+ `pgvector`）の実装
1. 同一の `ReplicaStore` trait と同期 API のまま、PostgreSQL スキーマ・符号化語の GIN 索引・`pgvector` 検索・カタログ統合を実装する。
2. SQLite バックエンドと同一のテストスイート（字句一致・3 値時間論理・忘却後の完全消去・横断検索結果の整合性）で互換性を検証する。

### Step 4: （必要になった場合のみ）Neo4j 投影などの拡張
- 環境横断の多ホップ探索やグラフ可視化の要求が具体化した段階で、PostgreSQL 正本からの Neo4j グラフ投影を検討する。

---

## 9. 残っている設計確認事項（Open Questions）

- [ ] **初期実装のサーバー DB 順序**: Step 2 でまず SQLite バックエンドから動かして Step 3 で PostgreSQL を足すか、最初から PostgreSQL バックエンドを主軸にするか。
- [ ] **Embedding の計算場所（5 節のパターン A vs B）**: クライアントもサーバーの Embedding プロキシ経由で計算して Vector を送るか、クライアントはテキストのみ送りサーバー側で共通 Vector を生成するか。
- [ ] **普段の検索経路と未アップロード分の扱い**: 自環境のみの検索はローカル `Core` を引き別環境参照時だけサーバーへ行くか、常にサーバー経由にするか（常にサーバー経由の場合、定期アップロード間隔のタイムラグを許容するか、検索前に軽量フラッシュするか）。
- [ ] **認証・共有範囲**: 個人の複数端末間のみ（単一ユーザー＋端末トークン）か、複数ユーザー間での論理 Scope 共有（ACL 管理）まで見据えるか。
- [ ] **アップロード間隔とサイズ上限**: 定期アップロードの既定間隔、1 回のバッチサイズ上限、フル置換時の分割転送・世代切替（Generation Swap）の要否。
