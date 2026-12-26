# 検索・Embedding 評価ガイド

`memnive-core` の検索ランキング（字句・意味・関係・時間条件・記録時点・原文片単位の並べ替え）と、Embedding モデルごとの類似度下限（検索時の `min_similarity` と Entity 候補保存時の `entity_min_similarity`）を定量評価・調整するためのデータと手順をまとめます。

- **関連文書**: 現行の検索・ランキング・意味の下限仕様は [検索・読取り設計](../design/search.md)、Vector 保存と Entity 候補組の仕様は [知識グラフ構築パイプラインとAPI部品](../design/knowledge-pipeline.md#候補の組と固定する理由)、LLM・プロンプト評価は [LLM 評価とモデル設定](llm-evaluation.md) を参照してください。

## 目次

- [評価ツール一覧](#評価ツール一覧)
- [1. 検索ランキング評価（`search_eval`・32 問）](#1-検索ランキング評価search_eval32-問)
  - [ファイル構成](#ファイル構成)
  - [走らせ方](#走らせ方)
  - [指標と `TargetPhase` の見方](#指標と-targetphase-の見方)
  - [現行 32 問のベースライン比較結果](#現行-32-問のベースライン比較結果)
  - [評価データの設計と更新手順](#評価データの設計と更新手順)
- [2. 手元の DB で Memory の順位を測る（`search_db`）](#2-手元の-db-で-memory-の順位を測るsearch_db)
  - [LongMemEval-S で根拠の会話を検索する](#longmemeval-s-で根拠の会話を検索する)
- [3. Embedding モデル比較と類似度下限の選定](#3-embedding-モデル比較と類似度下限の選定)
  - [2 つの独立した類似度下限](#2-つの独立した類似度下限)
  - [ローカル 3 モデルの比較要点（検索）](#ローカル-3-モデルの比較要点検索)
  - [Entity 候補下限のモデル別参考値](#entity-候補下限のモデル別参考値)
  - [同梱ケースで Entity 候補下限を検証する](#同梱ケースで-entity-候補下限を検証する)
  - [`Core` に渡す](#core-に渡す)

---

## 評価ツール一覧

| ツール / テスト | 対象 | ネットワーク | 主な用途 |
| --- | --- | --- | --- |
| [`examples/search_eval.rs`](../../crates/memnive-core/examples/search_eval.rs) / `testing::search_eval` | 同梱コーパス＋32 問（`search-cases/`） | 既定オフライン（`--embed`・`--verify-vectors` 時のみローカル Embedding API） | ランキング変更前後の定量比較、回帰テスト、事前計算 Vector キャッシュの更新・再現性検証 |
| [`examples/search_db.rs`](../../crates/memnive-core/examples/search_db.rs) | 手元の DB の写し＋任意の問い JSON | ローカル Embedding API | 実データ規模での Memory 検索順位と片単位 Rerank パラメータ調整 |
| [`examples/longmemeval`](../../crates/memnive-core/examples/longmemeval/main.rs) | LongMemEval-S | `--cache` 指定時のみ Embedding API | 質問ごとの根拠セッションの検索順位 |
| [`measure_entity_candidate_thresholds`](../../crates/memnive-core/src/llm/tests/entity_threshold.rs) | 同梱 Entity 20 ケース（`prompt-cases/entity.json`） | ローカル Embedding API | Embedding モデル・次元ごとの `VectorPolicy::entity_min_similarity` 選定 |

---

## 1. 検索ランキング評価（`search_eval`・32 問）

### ファイル構成

評価データ本体は [`crates/memnive-core/search-cases/`](../../crates/memnive-core/search-cases) に置き、ローダー・検証・指標計算を `testing` モジュールと `example` で共有しています。

| ファイル | 役割 |
| --- | --- |
| [`search-cases/corpus.json`](../../crates/memnive-core/search-cases/corpus.json) | 日英混在の時系列コーパス。2 Scope（`project`・`other`）と 4 つの記録時点チェックポイント（`t1_initial`〜`t4_final`）で、背景ノイズ・希少語・長文・区間重なり・共通プロフィール統合を定義 |
| [`search-cases/queries.json`](../../crates/memnive-core/search-cases/queries.json) | 評価クエリ 32 問。カテゴリ・対象フェーズ・段階的関連度（grade 1〜3）・構造アサーション（1 位・必須包含/除外・ペア順序・抜粋検証・未確認不変性）を定義 |
| [`search-cases/vectors.json`](../../crates/memnive-core/search-cases/vectors.json) | ローカル Embedding モデルで事前計算した Vector キャッシュ。モデル名・次元数・`min_similarity` と、各テキストの SHA-256 およびリトルエンディアン `f32` の Base64 を保持 |
| [`src/testing/search_eval.rs`](../../crates/memnive-core/src/testing/search_eval.rs) | 厳格スキーマ検証（`deny_unknown_fields`）、SHA-256 整合検証、`TestDb` 構築、IR 指標計算、`min_similarity` キャリブレーション、オフライン単体テスト |
| [`examples/search_eval.rs`](../../crates/memnive-core/examples/search_eval.rs) | 評価レポート表示・`HttpEmbedder` による `--embed` 再生成・`--verify-vectors` 再検証を行う CLI |

普段のテストや CI では同梱済みの `vectors.json` を読むため、ローカル Embedding サーバーを起動せずに完全オフライン・1 秒未満で決定論的に実行できます。

### 走らせ方

#### オフライン評価

同梱の `vectors.json` を使って全 32 問を評価し、カテゴリ別・フェーズ別の集計表を出します。

```sh
# 現行構成で全 32 問を評価
cargo run --offline -p memnive-core --example search_eval --features testing

# 旧ベースライン（Phase 3・4 無効・非同点順位）と現行（Phase 0〜4）を比較
cargo run --offline -p memnive-core --example search_eval --features testing -- --compare-baseline

# 全クエリの上位ヒット・fused スコア・チャネル順位内訳・失敗理由を表示
cargo run --offline -p memnive-core --example search_eval --features testing -- --verbose

# 特定カテゴリだけ詳細表示（idf / overlap / bitemporal / known_since / vector_hybrid / guard / recency / near_time）
cargo run --offline -p memnive-core --example search_eval --features testing -- --category idf --verbose
```

#### 単体テスト（契約・キャッシュ・フェーズ検証）

通常の `cargo test` でも `testing::search_eval::tests` が自動で走ります。

```sh
cargo test --offline -p memnive-core --lib testing::search_eval
```

このテストは次を検証します。

1. `corpus.json`・`queries.json` のスキーマ厳格一致と、全 ID・チェックポイント・時刻文字列の参照整合。`TARGET_PHASES` にない `targetPhase` のクエリは読み込み時にエラーにします。
2. `TestDb` 構築後の SQLite 外部キー整合（`pragma_foreign_key_check == 0`）。
3. `vectors.json` が存在する場合、全エントリの次元数・有限性・非ゼロノルム、および**各テキストの SHA-256 が `corpus.json`・`queries.json` と完全一致すること**。DB に保存するテキスト（Memory・Claim・Entity の名前と説明）が `maxChars` を超えて 1 チャンクに収まらない場合もエラーにします。
4. ベースライン構成の基準 13 問と、現行構成の全 32 問を確認します。
5. 同梱ベクトルで 1 位条件が未達なのは `hyb-03` のみです。回帰テストでは現在の 2 位ならその失敗が正しく報告されることを確認し、3 位以下への後退や他の条件の失敗を検出します。

#### Vector キャッシュの再生成（`--embed`）と再現性検証（`--verify-vectors`）

`corpus.json` や `queries.json` のテキストを変更したとき、または別モデルで評価し直したいときは、OpenAI 互換の `/v1/embeddings` サーバー（[live.rs](../../crates/memnive-core/examples/live.rs) と同じ `HttpEmbedder` 経由）に対して `--embed` を実行します。

```sh
# 既定（http://127.0.0.1:5455/v1 の text-embedding-bge-m3）で再生成
cargo run --offline -p memnive-core --example search_eval --features testing -- --embed

# 別モデルで再生成
MEMNIVE_EMBEDDING_URL=http://127.0.0.1:5455/v1 \
MEMNIVE_EMBEDDING_MODEL=text-embedding-granite-embedding-107m-multilingual \
MEMNIVE_EMBEDDING_REVISION='local-v1' \
cargo run --offline -p memnive-core --example search_eval --features testing -- --embed

# チェックイン済みの vectors.json とローカルモデル出力の一致度を実測検証
cargo run --offline -p memnive-core --example search_eval --features testing -- --verify-vectors
```

- `--embed` では同一テキストを重複排除してバッチ送信し、`vector_hybrid` カテゴリの正解（grade 3）の**最小**類似度と背景ノイズ（`c_bg_*`・`m_bg_*`）の**最大**類似度の中点（`(cos + 1) / 2` 尺度、`0.50`〜`0.95` に収めて小数 2 桁丸め）を `min_similarity` 推奨値として自動記録します（明示指定は `MEMNIVE_EMBEDDING_MIN_SIMILARITY`）。生成直後に同じコマンド内で評価レポートも表示します。
- `--verify-vectors` は検証件数・最小 cosine 類似度・要素ごとの最大絶対誤差を表示します（同環境・同モデルなら `min_cosine=1.000000, max_abs_diff=0.000000e0`）。

#### 引数と環境変数

| 引数 | 意味 |
| --- | --- |
| `--verbose` / `-v` | クエリごとの上位 6 件（ID・`fused`・チャネル順位・`lex`・`sim`・`unverified`）と失敗理由を表示 |
| `--category <name>` | 指定カテゴリのクエリだけを実行（`verifiedPrefixMatches` が別カテゴリを指すときは比較用にそのクエリも実行し、集計には含めない） |
| `--baseline` | Phase 3 以前の旧ベースライン構成（`SearchEvalOptions::baseline()`）で評価 |
| `--compare-baseline` | 旧ベースライン構成と現行構成を両方実行し、差分表と現行レポートを表示 |
| `--embed` | ローカル Embedding サーバーで全テキストを再計算し `vectors.json` を上書きしてから評価 |
| `--verify-vectors` | 実ローカルモデルで再計算し、既存の `vectors.json` との一致度（`min_cosine`・`max_abs_diff`）を表示 |
| `--help` / `-h` | 使い方を表示 |

| 環境変数 | 意味 | 既定 |
| --- | --- | --- |
| `MEMNIVE_EMBEDDING_URL` | `--embed` / `--verify-vectors` で接続する OpenAI 互換エンドポイント | `http://127.0.0.1:5455/v1` |
| `MEMNIVE_EMBEDDING_MODEL` | Embedding モデル名（`vectors.json` の `model` にも記録） | `text-embedding-bge-m3` |
| `MEMNIVE_EMBEDDING_REVISION` | 再現用のモデルリビジョン・タグ・ダイジェスト（任意、`vectors.json` の `revision` に記録） | なし |
| `MEMNIVE_EMBEDDING_API_KEY` | 認証が必要なエンドポイント向けの API キー（任意） | なし |
| `MEMNIVE_EMBEDDING_MIN_SIMILARITY` | `vectors.json` に保存する `min_similarity`（`0.0`〜`1.0`）を自動算出値から上書き | 自動算出 |

### 指標と `TargetPhase` の見方

| 列 | 意味 |
| --- | --- |
| `Pass` | 実行したクエリ（`Pend` を除く）のうち、`assertions` をすべて満たした件数 |
| `Pend` | 未実装の入力項目を使うため待機中の件数（Phase 0〜4 完了時点で 0 件） |
| `MRR` | 関連度 grade ≥ 1 の正解が最初に現れた順位の逆数（平均）。1.000 が最高 |
| `NDCG@5` / `NDCG@10` | 段階的関連度（grade 1〜3）を使った上位 5 件・10 件の正規化割引累積利得 |
| `Rec@10` | 関連度 grade ≥ 1 の正解のうち上位 10 件に入った割合 |
| `Pairs` | `preferOrder` で定義した「上位に来てほしい記録 > 下位に置きたい記録」のペア達成数 |

`TargetPhase` は、そのクエリがどの段階で合格する想定かを表します。

- `baseline`（13 問）: 基準となるクエリ。現行実装では 12 問合格し、`hyb-03` が 1 位条件を満たしません。
- `phase0`（4 問）: `known_since` 実装で検証する記録時間区間クエリ（実装済み・合格）。
- `phase3_overlap`（3 問）: `validity: Period` 時の区間重なり順位（既定オン）で改善を測るクエリ（実装済み・合格）。
- `phase3_idf`（7 問）: IDF 重み付き被覆率（既定オン）で改善を測るクエリ（実装済み・合格）。
- `phase4`（5 問）: 新しさ（`at`・`valid_from`・`expiry`）・時間近接（`near_time`）の検証クエリ（実装済み・5/5 合格・`Pend=0`）。

### 現行 32 問のベースライン比較結果

2026-12-08（コミット `38bc484`）時点で、同梱の `vectors.json`（`text-embedding-bge-m3`・1024 次元・128 エントリ・`min_similarity = 0.73`）を使って `search_eval --compare-baseline` を実行した結果です。`phase0`（`known_since`）は `SearchInput::known_since` として実装済みのため、`--baseline` でも 4/4 が実行対象になります。

| TargetPhase | Pass (B → C) | MRR (B → C) | NDCG@5 (B → C) | Pairs (B → C) |
| --- | --- | --- | --- | --- |
| `baseline` | 12/13 → 12/13 | 0.762 → 0.885 (+0.123) | 0.799 → 0.893 (+0.094) | 4/4 → 4/4 |
| `phase0` | 4/4 → 4/4 | 1.000 → 1.000 (+0.000) | 1.000 → 1.000 (+0.000) | 0/0 → 0/0 |
| `phase3_idf` | 3/7 → 7/7 | 0.670 → 0.833 (+0.163) | 0.662 → 0.876 (+0.214) | 7/12 → 12/12 |
| `phase3_overlap` | 0/3 → 3/3 | 1.000 → 1.000 (+0.000) | 0.748 → 1.000 (+0.252) | 3/8 → 8/8 |
| `phase4` | 2/5 → 5/5 | 0.900 → 0.900 (+0.000) | 0.719 → 0.921 (+0.202) | 4/10 → 10/10 |
| **OVERALL** | **21/32 → 31/32** | **0.803 → 0.894 (+0.091)** | **0.762 → 0.911 (+0.150)** | **18/34 → 34/34** |

- 現行構成の全体指標は `Rec@10 = 1.000`、`NDCG@10 = 0.914`、`Pend = 0`、`Pairs = 34/34` です。
- 唯一の未達は `hyb-03`（オンコール初報手順の検索）の `firstHit` 条件で、同梱 BGE-M3 ベクトルでは正解 `c_hyb_oncall` が 2 位になります。下限を `0.67` まで下げても意味チャネルで 38 位に留まり、逆に `0.77` まで上げると `hyb-01`・`hyb-02` が落ちるため、下限調整だけでは解消できません（表示上位 6 件より後の順位は `QueryEvalResult::ranked_ids` で確認可能。モデルごとの傾向は [ローカル 3 モデルの比較要点（検索）](#ローカル-3-モデルの比較要点検索)）。

### 評価データの設計と更新手順

#### タイムラインとチェックポイント（`corpus.json`）

評価 DB は記録時刻の起点を `2026-11-25T00:00:00Z` に固定し、時刻を記録するトランザクションごとに 1 ミリ秒ずつ進めます。`corpus.json` の各 `checkpoint` はその時点の `core_state.last_write_at` を保存するため、同じコーパスなら `knownAt` と `knownSince` は毎回同じ時刻を指し、新しさ・失効の順位を再現できます。

| チェックポイント | 含まれる状態 | 主な検証用途 |
| --- | --- | --- |
| `t1_initial` | 背景文書（18 件＋未抽出 Memory 4 件）、IDF 対象、初期の Claim、区間重なり 7 件、`occurred_period` 3 件、ハイブリッド・ガード対象 | 後続 Claim の公開前（`bt-01`）、共通プロフィール統合前（`bt-03-profile-before`）、`known_since` 下限 |
| `t2_updates` | 保持期間・ポート・出張予定などの後続 Claim、`Hokusei` プロフィール統合、新 Topic から旧 Claim へのリンク、最新雑談ノイズ | バイテンポラル（`bt-02`）、`(t1_initial, t2_updates]` の増分参照（`since-01`〜`03`） |
| `t3_closed` | `t2_updates` の後、別 Scope の記録や後続 Memory を追加する前の状態 | IDF・区間重なりの基準時点 |
| `t4_final` | 別 Scope（`other`）への希少語ノイズ 8 件、`project` Scope への `t3_closed` 以降の未来ノイズ 8 件、証明書の 30 日更新 Claim を追加 | 読取り Scope 外・記録時点後の書込みが `t3_closed` の IDF や順位を汚染しないことの確認、空区間 `(t4_final, t4_final]`（`since-04`） |

#### クエリのカテゴリ内訳（`queries.json`・32 問）

| カテゴリ | 件数 | 主な検証観点 |
| --- | ---: | --- |
| `idf` | 8 | 2〜3 語の汎用語＋希少語、1,042 字長文の抜粋選択、英語＋パーツ分割（`walg_backup.sh`）、Memory/Claim 横断一貫性、Entity 複数行重複排除、1 語不変性、実 Vector 併用 |
| `overlap` | 4 | `Overlap`（期間一致・通年・無期限・前半・3 日・境界外・未確認）、`Covers`（密着度順）、実 Vector 併用、`occurred_period` の完全包含 vs 部分重なり |
| `bitemporal` | 5 | 記録時点スナップショット、`known_at × validity`、共通プロフィール統合前後、`applies_to` |
| `known_since` | 4 | 新規記録のみ抽出、既存入口 Entity 経由の新 Claim 取得、新 Topic 経由の旧 Claim 除外、空区間 |
| `vector_hybrid` | 3 | 字句一致ゼロの日本語言い換え（`hyb-01`）、英語クエリ→日本語 Claim クロスリンガル（`hyb-02`）、字句＋意味＋関係の三経路合算（`hyb-03`） |
| `guard` | 3 | 古い普遍的手順が新しい雑談に負けないこと、`include_unknown` 切替えによる確かな候補列の不変性 |
| `recency` | 3 | 新しさ（`at`・`valid_from`・`expiry`）の順位付け |
| `near_time` | 2 | 時間近接（`near_time` の 5 月 / 1 月切替え）の順位付け |

#### ケースを追加・変更するとき

1. [`corpus.json`](../../crates/memnive-core/search-cases/corpus.json) または [`queries.json`](../../crates/memnive-core/search-cases/queries.json) を編集します。新しい `targetPhase` を使うときは [search_eval.rs](../../crates/memnive-core/src/testing/search_eval.rs) の `TARGET_PHASES` にも足します。
2. テキストを追加・修正した場合は、ローカル Embedding サーバーを起動して `--embed` で [`vectors.json`](../../crates/memnive-core/search-cases/vectors.json) を再生成します（再生成しないと単体テストが SHA-256 不一致で失敗します）。
3. `cargo test --offline -p memnive-core --lib testing::search_eval` と `cargo run --offline -p memnive-core --example search_eval --features testing -- --verbose` で整合と指標変化を確認します。

---

## 2. 手元の DB で Memory の順位を測る（`search_db`）

`search_db` は実データ規模の DB で Memory 検索順位や片単位の並べ替え（[原文の並べ替え](../design/search.md#原文の並べ替え)）を評価する CLI です。写しには Vector 接続先が少なくとも 1 件登録されている必要があります。複数ある場合は `--target` で対象の ID（16 進数）を指定します。

> [!WARNING]
> `--db` にはバックアップなどで作った一貫した **DB の写し**を渡してください。`Core::open` は書込み接続も開きます。実データ・問い・出力はリポジトリの外に置きます。

`--cases` には評価用の JSON ファイルを渡します。`relevant` に正解 Memory の `input_id` を列挙します（`kinds` の既定は `["memory"]`）。

```json
[{"id":"q1","query":"障害時の連絡先","relevant":["12345678-1234-4234-8234-123456789abc"],"kinds":["memory"]}]
```

```sh
CARGO_BUILD_JOBS=4 cargo run --locked -p memnive-core --example search_db --features testing -- \
  --db /tmp/evaluation/core.db --cases /tmp/evaluation/cases.json --compare --verbose
```

- **主なオプション**:
  - `--scope <UUID>`: 複数指定可。省略すると全 Scope を検索します（通常の検索と同じく、公開済み Claim が代表する原文は対象外）。
  - `--embedding-url <URL>` / `--embedding-model <name>`: DB の Vector を作ったモデルと接続先を指定します（既定は `http://127.0.0.1:5455/v1`・`text-embedding-bge-m3`。認証が必要な場合は環境変数 `MEMNIVE_EMBEDDING_API_KEY`）。
  - `--target <hex ID>`: 登録済み Vector 接続先が複数ある場合に、表示された 16 進 ID から選択します。
  - `--min-similarity <0..1>`: 意味候補の下限（既定 `0.73`）。
  - `--limit <5..100>`: 1 問あたりの取得件数（既定 `10`）。
  - `--ignore <path>`: Memory の `input_id` の JSON 配列（ハイフンあり・なし可）を渡すと、`--db` を読取り専用で開いて `VACUUM INTO` で一時ディレクトリへコピーし、該当 Memory を Scope ごとに `Core::forget` してから検索・正解集合からも除外します（一時コピーは終了時に削除）。`--verbose` では評価前に `ignored` と `missing` を表示し、`missing >= 1` なら通常出力にも表示します。
  - Rerank パラメータ（`--pool`・`--k1`・`--b`・`--sigma`・`--w-sem`・`--w-bm25`・`--w-prox`・`--w-syn`・`--propagation`・`--full-length`・`--channel-weight`）は `--help` で確認できます。
- **出力指標**: 各問の先頭正解順位（未取得は `-`）、`Hit@1`、`Hit@5`、上位 `--limit` 件の `MRR`、二値関連度の `NDCG@5` と各平均を表示します。`--compare` の差分は Rerank ありから、ほかの設定をそろえた Rerank なしを引いた値です。正解集合が空の問いは「採点なし」とし、平均は採点できた問いだけで計算します（全問が採点なしなら平均は非表示）。

### LongMemEval-S で根拠の会話を検索する

[longmemeval_s_cleaned.json](https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned/resolve/98d7416c24c778c2fee6e6f3006e7a073259d48f/longmemeval_s_cleaned.json)（MIT、277,383,467 bytes）を Git の対象外の場所（`reports/` など）に保存します。SHA-256 は `d6f21ea9d60a0d56f34a05b609c79c88a451d2ae03597821ea3d5a9678c3a442` です。実行後の表示と照合してください。

```sh
data="$HOME/longmemeval_s_cleaned.json"
# 字句のみで全問
cargo run --release --locked -p memnive-core --features testing --example longmemeval -- "$data"
# 意味検索を併用し、種別の比率に合わせた固定標本を評価
MEMNIVE_EMBEDDING_MODEL=text-embedding-bge-m3 MEMNIVE_EMBEDDING_MIN_SIMILARITY=0.73 \
  cargo run --release --locked -p memnive-core --features testing --example longmemeval -- \
  "$data" --cache "$HOME/longmemeval.sqlite" --sample 50 --jobs 4 --jsonl /tmp/ranks.jsonl
```

`--cache` で Embedding を有効にし、再実行時も同じファイルから本文と質問の Vector を再利用します。モデルの重みを同じ名前のまま更新したときは区別できないため、キャッシュのファイルを分けてください。上記のモデルと下限が既定です。接続先は `MEMNIVE_EMBEDDING_URL`（既定 `http://127.0.0.1:5455/v1`）、認証には `MEMNIVE_EMBEDDING_API_KEY` を使います。`--jobs` は質問の並列数（既定 4）です。`--jsonl` は入力順に最初の正解順位（圏外は `null`）と上位 10 セッションまでを出力し、既存のファイルは上書きしません。

質問ごとに一時 DB を作り、話者・セッション日時（UTC）・会話 ID を付けて 1 発言ずつ `save` します。中身が空の発言（全体で 12 件）は保存できないため読み飛ばします。Vector 使用時は `run_vector_step` を完了させ、質問文だけで `search` します。上限 100 件の Memory を会話の初出順にまとめ、答えのない `_abs` を除いて全体と種別ごとに平均します。Hit@k は上位 k 件に根拠が 1 つ以上入る割合、RecallAll@k はすべて入る割合です。MRR は最初の根拠の逆順位（圏外は 0）の平均、NDCG@10 は根拠を 1、それ以外を 0 として順位で割り引いた利得を理想順位の利得で割った値です。

英語の日常会話が中心で、検索対象は 1 問約 50 セッションです。回答生成や LLM 採点は行いません。質問種別で検索方法を切り替える他製品などの公表値とは条件が異なります。質問の日時では絞らず、付属の会話をすべて検索します。同じ日の質問より後の時刻の会話が 69 問にあり、うち 41 問では根拠に含まれるため、質問した時点での検索性能を表すものではありません。

2026-12-25 に、検索の実装がコミット `ef778ac` の時点で測った結果です。Embedding は `text-embedding-bge-m3`、下限は `0.73` です。

| 条件 | 問数 | Hit@1 | Hit@5 | Hit@10 | RecallAll@5 | RecallAll@10 | MRR | NDCG@10 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 字句のみ | 470 | 0.851 | 0.957 | 0.985 | 0.815 | 0.891 | 0.897 | 0.881 |
| 意味検索あり | 470 | 0.902 | 0.994 | 0.994 | 0.896 | 0.957 | 0.940 | 0.939 |

根拠がすべて上位に入った割合を、質問の種別ごとに示します。

| 種別 | 問数 | 字句のみ RecallAll@5 | 意味検索あり RecallAll@5 | 意味検索あり RecallAll@10 |
| --- | ---: | ---: | ---: | ---: |
| `knowledge-update` | 72 | 0.958 | 0.986 | 1.000 |
| `multi-session` | 121 | 0.628 | 0.793 | 0.926 |
| `single-session-assistant` | 56 | 1.000 | 1.000 | 1.000 |
| `single-session-preference` | 30 | 0.733 | 0.967 | 0.967 |
| `single-session-user` | 64 | 1.000 | 1.000 | 1.000 |
| `temporal-reasoning` | 127 | 0.756 | 0.827 | 0.921 |

字句のみの値は、言い換えられた根拠を引けない条件での基準値です。意味検索を加えると、根拠がすべて 5 位以内に入る質問は 41 問増え、3 問減りました。5 位以内にそろわなかった 49 問のうち、25 問は `multi-session`、22 問は `temporal-reasoning` です。

採点・標本・キャッシュのテストは、通常の `cargo test` では走りません。次で実行します。

```sh
cargo test --locked -p memnive-core --features testing --example longmemeval
```

---

## 3. Embedding モデル比較と類似度下限の選定

### 2 つの独立した類似度下限

`core` には Embedding 類似度に対する下限が 2 つあり、**互いに独立**です。どちらも `(cosine + 1) / 2`（有限な `0.0..=1.0`）の尺度で、下限と同じスコアも含みます。

| 下限 | API / 設定場所 | 既定値 | 適用範囲と運用 |
| --- | --- | ---: | --- |
| 検索時の意味候補下限 | `SearchInput::min_similarity` | `0.78` | 検索要求ごとに指定。cosine 分布はモデルごとに異なるため、Worker が接続先モデル別に設定して渡す（[意味の下限](../design/search.md#意味の下限)） |
| Entity 候補の類似度下限 | `VectorPolicy::entity_min_similarity` | `0.80` | Embedding 接続先ごとに指定。次回保存する Entity の名前・説明に適用され、既存の候補組は保持される（[候補の組と固定する理由](../design/knowledge-pipeline.md#候補の組と固定する理由)） |

なお、`search_eval` の同梱 `vectors.json` と `search_db --min-similarity` の既定値がいずれも **`0.73`** なのは、既定モデル（BGE-M3）で自動校正した値を使っているためです。`core` 側の既定 `0.78` はモデル別に検証した値ではありません（[意味の下限](../design/search.md#意味の下限)）。

### ローカル 3 モデルの比較要点（検索）

2026-11-25 にコミット `4c3ad89` 時点の旧 40 問（現在は廃止された訂正系クエリを含む）で、Vector なしとローカル 3 モデル（`text-embedding-bge-m3` Q8_0・1024 次元、`text-embedding-granite-embedding-107m-multilingual` Q8_0・384 次元、`text-embedding-embeddinggemma-300m-qat` Q4_0・768 次元）を比較した際の知見は次のとおりです。各モデルの下限算出と評価に同じ `vector_hybrid` 3 問が含まれるため、同梱コーパス内での傾向として参照してください。

- **Vector の必要性**: Vector なしでは字句一致ゼロの日本語言い換え（`hyb-01`）と英日クロスリンガル（`hyb-02`）を引けません。一方、検索時に Vector を要求しないクエリは全条件で返却順と合否が一致します。
- **モデル別の閾値調整とトレードオフ**: 同梱コーパスの自動キャリブレーションで算出された検索下限は BGE-M3・EmbeddingGemma が `0.73`、Granite 107M が `0.80` とモデルによって大きく異なります。下限を高くすると無関係な意味候補の混入は減りますが、上げすぎると言い換え（`hyb-01`）や英日（`hyb-02`）の正解まで落ちるトレードオフがあります。
- **3 モデルの傾向**:
  - **Granite Embedding 107M Multilingual（Q8_0・384 次元・下限目安 `0.80`）**: オンコール検索（`hyb-03`）でも正解が下限を超えて総合 1 位になり、下限を全モデル `0.73` にそろえても `hyb-03` で総合 1 位になったのは Granite だけでした。
  - **BGE-M3（Q8_0・1024 次元・下限目安 `0.73`）**: 同梱 `vectors.json` と `--embed` の既定モデルです（`Rec@10 = 1.000`、`hyb-03` のみ 2 位）。
  - **EmbeddingGemma 300M QAT（Q4_0・768 次元・下限目安 `0.73`）**: 日本語の言い換え（`hyb-01`）に強い一方、英日検索（`hyb-02`）の順位が他 2 モデルより下がる傾向がありました。

### Entity 候補下限のモデル別参考値

2026-11-26 に同じローカル 3 モデルで実測した結果です。下表の参考値は、同梱の正解 9 件を元のケースと背景を加えたケースの両方で保持できた、**試した 3 値（`0.80`・`0.85`・`0.90`）のうち最も高い値**です。新しい接続先では既定の `0.80` と参考値を比較してください。

| ローカルのモデル ID | 実測した出力次元 | Entity の参考値 | `0.80` | `0.85` | `0.90` |
| --- | ---: | ---: | ---: | ---: | ---: |
| `text-embedding-bge-m3` | 1024 | **0.85** | 9 / 18 | 9 / 15 | 7 / 11 |
| `text-embedding-granite-embedding-107m-multilingual` | 384 | **0.90** | 9 / 54 | 9 / 32 | 9 / 15 |
| `text-embedding-embeddinggemma-300m-qat` | 768 | **0.90** | 9 / 41 | 9 / 17 | 9 / 13 |

- 各セルは背景を加えた 9 ケースでの「正解プロフィールが候補に残った件数 / 候補プロフィールの延べ件数」です（例：BGE-M3 の `9 / 18` は候補 18 件に正解 9 件すべてが含まれたことを表す）。
- BGE-M3 の `0.90` では「北星K2 → K2」と「汀羽さん → 汀羽紗月」が落ちました。
- 測定対象は同一性判断の前に保存される候補であり、本番での誤結合率や LLM 費用は未測定です。同じモデルで次元数だけを変えた場合は未検証のため、モデルのリビジョン・量子化・入力への接頭辞・出力次元を変えたときは再測定してください。

### 同梱ケースで Entity 候補下限を検証する

1. OpenAI 互換の Embedding サーバーに対象モデルを用意し、リポジトリルートで実行します（`MEMNIVE_EMBEDDING_MODEL` は必須、`MEMNIVE_EMBEDDING_URL` は既定 `http://127.0.0.1:5455/v1`、認証が必要な場合は `MEMNIVE_EMBEDDING_API_KEY`）。

   ```sh
   MEMNIVE_EMBEDDING_URL=http://127.0.0.1:5455/v1 \
   MEMNIVE_EMBEDDING_MODEL=text-embedding-bge-m3 \
   cargo test --locked -p memnive-core --lib measure_entity_candidate_thresholds -- --ignored --nocapture
   ```

2. 出力の `model` と `dimensions` を確認します。`original` は同梱 20 ケース（正解の結合先あり 9 件・なし 11 件）、`background` は正解あり 9 ケースに別ケースの背景プロフィールを 8 件ずつ追加した評価です（背景は結合先なしケースの先頭候補を名前重複を除き出現順に使用。元の比較対象は延べ 25 件、背景込み 9 ケースは延べ 85 件。[同梱データ](../../crates/memnive-core/prompt-cases/entity.json)）。
3. 各下限の `retained`（候補に残った正解数）、`missed`（取りこぼしたケース ID）、`candidates`（候補総数）を比較します。評価コードは名前・説明を個別に埋め込み、ケースと下限ごとに新しい DB を作って既存プロフィールの後に比較元を保存し、同名一致と Vector 候補を合わせたユニーク候補プロフィール数を数えます（既定値 `0.80` の `original` は全モデルで `retained=9/9`、候補総数は表の順に 24・25・25 件。[検証コード](../../crates/memnive-core/src/llm/tests/entity_threshold.rs)）。
4. 運用値を選ぶときは、実際に扱う略称・別言語表記の同一 Entity と同名・別対象の例を含む別データでも比較します。上位 5 件が競合する数の背景プロフィールを入れ、必要な正解が残る値の中で候補総数を見て選びます。保存済み記録は次の Vector 対象から外れるため、下限ごとに同じ入力から評価用 DB を作ります。

### `Core` に渡す

```rust
use memnive_core::VectorPolicy;

let policy = VectorPolicy { entity_min_similarity: Some(0.85), ..VectorPolicy::default() };
let step = core.run_vector_step(&scope_ids, &embedder, &admit, &policy, &cancel)?;
```

`entity_min_similarity` を省略したときは `0.80` を使います。変更した値は、その呼出しで新しく保存する Entity の名前・説明に適用され、既存の候補の組は保持されます。
