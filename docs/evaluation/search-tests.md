# 検索ランキングの評価データと使い方

`memnive-core` の `search` について、字句・意味・関係・時間条件・記録時点の順位付けを定量的に測り、ランキング変更の前後を比べるための評価データと実行手順をまとめます。

- **関連文書**: 現行の検索仕様は [検索構造](../design/search.md)、ランキング拡張の設計とフェーズ計画は [時間を扱う検索方式と RRF の順位（設計案）](../proposals/temporal-search-ranking.md)、プロンプト評価の手順は [プロンプトのテスト項目](prompt-tests.md) を参照してください。

## 目次

- [ファイル構成](#ファイル構成)
- [走らせ方](#走らせ方)
  - [オフライン評価](#オフライン評価)
  - [単体テスト（契約・キャッシュ・フェーズ検証）](#単体テスト契約キャッシュフェーズ検証)
  - [Vector キャッシュの再生成（`--embed`）](#vector-キャッシュの再生成--embed)
  - [キャッシュの再現性検証（`--verify-vectors`）](#キャッシュの再現性検証--verify-vectors)
  - [引数と環境変数](#引数と環境変数)
- [指標と出力の見方](#指標と出力の見方)
- [ベースラインと Phase 0〜4 の比較記録](#ベースラインと-phase-04-の比較記録)
  - [firstHit 未達 2 問の閾値検証](#firsthit-未達-2-問の閾値検証)
  - [Embedding モデルを差し替えた比較](#embedding-モデルを差し替えた比較)
  - [旧値「30日」に直接一致する現行規則との比較](#旧値30日に直接一致する現行規則との比較)
- [評価データの設計と更新手順](#評価データの設計と更新手順)

---

## ファイル構成

評価データ本体は [`crates/memnive-core/search-cases/`](../../crates/memnive-core/search-cases) に置き、ローダー・検証・指標計算を `testing` モジュールと `example` で共有しています。

| ファイル | 役割 |
| --- | --- |
| [`search-cases/corpus.json`](../../crates/memnive-core/search-cases/corpus.json) | 日英混在の時系列コーパス。2 Scope（`project`・`other`）と 4 つの記録時点チェックポイント（`t1_initial`〜`t4_final`）で、背景ノイズ・希少語・長文・訂正/撤回・閉じた判断・区間重なり・共通プロフィール統合を定義 |
| [`search-cases/queries.json`](../../crates/memnive-core/search-cases/queries.json) | 評価クエリ 41 問。カテゴリ・対象フェーズ・段階的関連度（grade 1〜3）・構造アサーション（1 位・必須包含/除外・ペア順序・抜粋検証・未確認不変性）を定義 |
| [`search-cases/vectors.json`](../../crates/memnive-core/search-cases/vectors.json) | ローカル Embedding モデルで事前計算した Vector キャッシュ。モデル名・次元数・`min_similarity` と、各テキストの SHA-256 およびリトルエンディアン `f32` の Base64 を保持 |
| [`src/testing/search_eval.rs`](../../crates/memnive-core/src/testing/search_eval.rs) | 厳格スキーマ検証（`deny_unknown_fields`）、SHA-256 整合検証、`TestDb` 構築、IR 指標計算、`min_similarity` キャリブレーション、オフライン単体テスト |
| [`examples/search_eval.rs`](../../crates/memnive-core/examples/search_eval.rs) | 評価レポート表示・`HttpEmbedder` による `--embed` 再生成・`--verify-vectors` 再検証を行う CLI |

普段のテストや CI では同梱済みの `vectors.json` を読むため、ローカル Embedding サーバーを起動せずに完全オフライン・1 秒未満で決定論的に実行できます。

---

## 走らせ方

### オフライン評価

同梱の `vectors.json` を使って全 41 問を評価し、カテゴリ別・フェーズ別の集計表を出します。

```sh
cargo run --offline -p memnive-core --example search_eval --features testing
```

各クエリの上位ヒット・`fused` スコア・有効チャネル順位内訳（`[Lex#1 Sem#2 Ovl#1 Rec#1 Prx#1]` 等）・字句スコア・Vector 類似度・失敗したアサーションの内訳を見るには `--verbose` を付けます。特定のカテゴリだけに絞る場合は `--category` を、旧ベースラインとの比較表を出す場合は `--compare-baseline` を使います。

```sh
# ベースライン（Phase 3・4 無効・非同点順位）と現行（Phase 0〜4）を比較
cargo run --offline -p memnive-core --example search_eval --features testing -- --compare-baseline

# 全クエリの詳細を表示
cargo run --offline -p memnive-core --example search_eval --features testing -- --verbose

# 特定カテゴリだけ詳細表示（idf / correction / overlap / bitemporal / known_since / vector_hybrid / guard / recency / near_time）
cargo run --offline -p memnive-core --example search_eval --features testing -- --category idf --verbose
```

### 単体テスト（契約・キャッシュ・フェーズ検証）

通常の `cargo test` でも `testing::search_eval::tests` が自動で走ります。

```sh
cargo test --offline -p memnive-core --lib testing::search_eval
```

このテストは次を検証します。

1. `corpus.json`・`queries.json` のスキーマ厳格一致と、全 ID・チェックポイント・時刻文字列の参照整合。`targetPhase` が下の一覧にない値のクエリは、読み込み時にエラーにします。
2. `TestDb` 構築後の SQLite 外部キー整合（`pragma_foreign_key_check == 0`）。
3. `vectors.json` が存在する場合、全エントリの次元数・有限性・非ゼロノルム、および**各テキストの SHA-256 が `corpus.json`・`queries.json` と完全一致すること**。DB に保存するテキスト（Memory・Claim・Entity の名前と説明）が `maxChars` を超えて 1 チャンクに収まらない場合もエラーにします。
4. ベースライン構成の基準15問と、現行構成の全41問を確認します。`corr-07-hybrid-now` は訂正先の1位、`corr-08-old-value` は直接一致する証明書が訂正先より上に来ることを要求します。Vector を使わない通常の `Core::search` でも、訂正前後の各時点で先頭の1件を検証します。
5. 同梱ベクトルで1位条件が未達なのは `hyb-03` のみです。回帰テストでは、現在の2位ならその失敗が正しく報告されることを確認し、3位以下への後退や他の条件の失敗を検出します。

### Vector キャッシュの再生成（`--embed`）

`corpus.json` や `queries.json` のテキストを変更したとき、または別の軽量ローカル Embedding モデルで評価し直したいときは、OpenAI 互換の `/v1/embeddings` サーバー（[live.rs](../../crates/memnive-core/examples/live.rs) と同じ `HttpEmbedder` 経由）に対して `--embed` を実行します。

```sh
# 既定（http://127.0.0.1:5455/v1 の text-embedding-bge-m3）で再生成
cargo run --offline -p memnive-core --example search_eval --features testing -- --embed

# 別モデルで再生成（LM Studio のモデル ID を指定）
MEMNIVE_EMBEDDING_URL=http://127.0.0.1:5455/v1 \
MEMNIVE_EMBEDDING_MODEL=text-embedding-granite-embedding-107m-multilingual \
MEMNIVE_EMBEDDING_REVISION=<任意のモデルリビジョンやタグ> \
cargo run --offline -p memnive-core --example search_eval --features testing -- --embed
```

- 同一テキストは送信前に重複排除してバッチ送信します。
- 生成時に `vector_hybrid` カテゴリの正解（grade 3）と背景ノイズ（`c_bg_*`・`m_bg_*`）の `(cos + 1) / 2` 類似度分布を測り、中点を `min_similarity` の推奨値として `vectors.json` に自動記録します。明示指定したい場合は `MEMNIVE_EMBEDDING_MIN_SIMILARITY` を渡します。
- 生成直後に同じコマンド内で評価レポートも表示します。

### キャッシュの再現性検証（`--verify-vectors`）

チェックイン済みの `vectors.json` が指定ローカルモデルの出力と一致するかを実測で確かめます。

```sh
cargo run --offline -p memnive-core --example search_eval --features testing -- --verify-vectors
```

成功すると検証件数・最小 cosine 類似度・要素ごとの最大絶対誤差が表示されます（同じ環境・同じモデルなら `min_cosine=1.000000, max_abs_diff=0.000000e0`）。

### 引数と環境変数

| 引数 | 意味 |
| --- | --- |
| `--verbose` / `-v` | クエリごとの上位 6 件（ID・`fused`・チャネル順位・`lex`・`sim`・`unverified`）と失敗理由を表示 |
| `--category <name>` | 指定したカテゴリのクエリだけを実行（`verifiedPrefixMatches` が別カテゴリのクエリを指すときは、比較のためにそのクエリも実行し、集計には含めません） |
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
| `MEMNIVE_EMBEDDING_MIN_SIMILARITY` | `vectors.json` に保存する `min_similarity`（`0.0`〜`1.0`）を自動キャリブレーション値から上書き | 自動算出 |

---

## 指標と出力の見方

| 列 | 意味 |
| --- | --- |
| `Pass` | 実行したクエリ（`Pend` を除く）のうち、`assertions` をすべて満たした件数 |
| `Pend` | 未実装の入力項目を使うため待機中の件数（Phase 0〜4 完了時点で 0 件） |
| `MRR` | 関連度 grade ≥ 1 の正解が最初に現れた順位の逆数（平均）。1.000 が最高 |
| `NDCG@5` / `NDCG@10` | 段階的関連度（grade 1〜3）を使った上位 5 件・10 件の正規化割引累積利得 |
| `Rec@10` | 関連度 grade ≥ 1 の正解のうち上位 10 件に入った割合 |
| `Pairs` | `preferOrder` で定義した「上位に来てほしい記録 > 下位に置きたい記録」のペア達成数 |

`TargetPhase` は、そのクエリがどの段階で合格する想定かを表します。

- `baseline`（15 問）: 基準となるクエリ。現行実装では 14 問合格し、`hyb-03` が 1 位条件を満たしません。
- `phase0`（4 問）: `known_since` 実装で検証する記録時間区間クエリ（実装済み・合格）。
- `phase3_correction`（6 問）: 訂正・撤回先への伝播で改善を測るクエリ。現行実装では6問すべて合格します。
- `phase3_overlap`（3 問）: `validity: Period` 時の区間重なり順位（既定オン）で改善を測るクエリ（実装済み・合格）。
- `phase3_idf`（7 問）: IDF 重み付き被覆率（既定オン）で改善を測るクエリ（実装済み・合格）。
- `phase4`（5 問）: 新しさ（`at`・`valid_from`・`expiry`）・時間近接（`near_time`）の検証クエリ（実装済み・5/5 合格・`Pend=0`）。
- `correction_ranking`（1 問）は、旧値に直接一致する現行規則と訂正先の順序を検証します（実装済み・合格）。

---

## ベースラインと Phase 0〜4 の比較記録

2026-11-25 時点（`vectors.json` は `text-embedding-bge-m3`・1024 次元・128 エントリ・`min_similarity = 0.73`、`search_eval --compare-baseline` で実測）の比較結果です。`phase0`（`known_since`）は `SearchInput::known_since` として実装済みのため、`--baseline` でも 4/4 が実行対象になります。

| TargetPhase | Pass (B → C) | MRR (B → C) | NDCG@5 (B → C) | Pairs (B → C) |
| --- | --- | --- | --- | --- |
| `baseline` | 14/15 → 14/15 | 0.793 → 0.933 (+0.140) | 0.826 → 0.909 (+0.084) | 4/4 → 4/4 |
| `phase0` | 4/4 → 4/4 | 1.000 → 1.000 (+0.000) | 1.000 → 1.000 (+0.000) | 0/0 → 0/0 |
| `phase3_correction` | 0/6 → 5/6 | 0.194 → 0.792 (+0.597) | 0.022 → 0.765 (+0.743) | 0/0 → 0/0 |
| `phase3_idf` | 3/7 → 7/7 | 0.670 → 0.893 (+0.222) | 0.662 → 0.919 (+0.257) | 7/12 → 12/12 |
| `phase3_overlap` | 0/3 → 3/3 | 1.000 → 1.000 (+0.000) | 0.748 → 1.000 (+0.252) | 3/8 → 8/8 |
| `phase4` | 2/5 → 5/5 | 0.900 → 0.900 (+0.000) | 0.719 → 0.921 (+0.202) | 4/10 → 10/10 |
| **OVERALL** | **23/40 → 38/40** | **0.717 → 0.908 (+0.191)** | **0.658 → 0.902 (+0.244)** | **18/34 → 34/34** |

`firstHit` は返却された先頭の ID を照合します。`corr-07-hybrid-now` の正解 `c_ret_v2` は旧構成の 6 位から 2 位に上がりました。`hyb-03` の正解 `c_hyb_oncall` は両構成とも 2 位でした。

### firstHit 未達 2 問の閾値検証

2026-11-25、コミット `4c3ad89` の同梱ベクトルと現行の RRF 重みを固定し、`min_similarity` だけを変えて各設定で全40問を再評価しました。全設定でペア順序は34/34、保留は0問でした。

| `min_similarity` | `corr-07-hybrid-now` の正解順位 | `hyb-03` の正解順位 | 合格 | MRR | NDCG@5 | 既定で合格した38問のうち未達になったもの |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| 0.67 | 3 | 2 | 38/40 | 0.904 | 0.886 | なし |
| 0.68 | 3 | 2 | 38/40 | 0.904 | 0.886 | なし |
| **0.73（既定）** | **2** | **2** | **38/40** | **0.908** | **0.902** | — |
| 0.74 | 1 | 2 | 39/40 | 0.921 | 0.911 | なし |
| 0.76 | 1 | 2 | 38/40 | 0.921 | 0.899 | `hyb-02` |
| 0.77 | 1 | 1 | 38/40 | 0.895 | 0.890 | `hyb-01`・`hyb-02` |
| 0.78 | 4 | 1 | 37/40 | 0.875 | 0.875 | `hyb-01`・`hyb-02` |

- `corr-07-hybrid-now` では、既定で1位の `c_idf_kinmokusei` の類似度は `0.739880` です。閾値 `0.74` でこの候補の意味チャネルの寄与が消え、意味・訂正がともに1位の `c_ret_v2`（類似度 `0.776852`）が先頭になります。`0.78` では正解自身も意味チャネルから外れ、訂正のみで4位です。
- `hyb-03` の正解 `c_hyb_oncall`（類似度 `0.676213`）は、閾値 `0.67` で意味チャネルに入ってもそこで38位です。字句・関係の各1位と合算しても `0.04299` で、`c_ret_v1` の `0.04841` に届きません。閾値 `0.77` で逆転するのは、`c_ret_v1`（類似度 `0.760984`）も意味チャネルから外れるためです。同じ設定では、日本語の言い換え `hyb-01` と英日検索 `hyb-02` が必須の正解を返せなくなります。

再現するには、作業用に複製したチェックアウトで `crates/memnive-core/search-cases/vectors.json` の `minSimilarity` だけを表の値に変え、以下を実行します。

```sh
cargo run --locked --offline -p memnive-core --example search_eval --features testing -- --compare-baseline --verbose
```

### Embedding モデルを差し替えた比較

2026-11-25、同じコミット `4c3ad89` の40問を、Vector なしとローカルの3モデルで比較しました。各モデルの下限は、既存の手順で `vector_hybrid` 3問の正解と背景ノイズから算出しました。閾値の算出と評価に同じ3問が含まれるため、以下は同梱コーパスでの結果です。

| 条件 | 下限 | 合格 | 訂正 `corr-07-hybrid-now` | オンコール `hyb-03` | 言い換え `hyb-01` | 英日 `hyb-02` | MRR | NDCG@5 | Rec@10 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Vector なし | — | 37/40 | 4位 | 1位 | 圏外 | 圏外 | 0.875 | 0.875 | 0.947 |
| BGE-M3（Q8_0、1024次元） | 0.73 | 38/40 | 2位 | 2位 | 2位 | 3位 | 0.908 | 0.902 | 1.000 |
| Granite Embedding 107M Multilingual（Q8_0、384次元） | 0.80 | 39/40 | 2位 | 1位 | 2位 | 4位 | 0.921 | 0.905 | 0.987 |
| EmbeddingGemma 300M QAT（Q4_0、768次元） | 0.73 | 38/40 | 4位 | 2位 | 1位 | 7位 | 0.872 | 0.870 | 1.000 |

順位は各問の grade 3 の正解が返った位置です。Vector なしでは `hyb-01` は0件、`hyb-02` は別の記録1件だけを返しました。全条件でペア順序は34/34、保留は0問です。検索時に Vector を要求しない33問は、全条件で返却順と合否が一致しました。

- **訂正検索**では、全4条件で監査ログの転送方法（`c_idf_kinmokusei`）が1位でした。保存上限を90日に延長した正解（`c_ret_v2`）は常に訂正チャネル1位・字句一致0で、BGE と Granite では意味チャネルの寄与も得て2位になりました。
- **オンコール検索**では、3モデルとも「北星の本番ログ保持期間」の意味類似度が正解の「初報の手順」を上回りました。Granite では正解も下限を超えて意味2位に入り、字句1位・関係1位と合わせて総合1位です。下限を全モデルで `0.73` にそろえても、総合1位は Granite だけでした。このとき Granite の訂正・言い換え・英日の正解はそれぞれ3位・1位・8位です。

**訂正前後の補足観測。** Vector を外し、`corr-07-hybrid-now` の条件のうち `knownAt` だけを訂正前の `t1_initial` と訂正後の `t3_closed` で切り替えました。「北星 本番ログ 保持期間」では旧版が1位、新版が4位でした。検索語を旧値の「30日」に替えると、訂正前は旧版が1位、訂正後は新版が既に1位（`Lex#1 Cor#1`）でした。この4回は40問の集計外です。

再現には作業用コピーを使います。Vector なしでは `vectors.json` を退避して `search_eval --verbose` を実行します。別モデルでは下限の環境変数を未設定にし、`MEMNIVE_EMBEDDING_MODEL` に `text-embedding-granite-embedding-107m-multilingual` または `text-embedding-embeddinggemma-300m-qat` を指定して `search_eval --embed --verbose` を実行します。表示上位6件より後の順位は `QueryEvalResult::ranked_ids` で確認できます。BGE の同梱128ベクトルは `--verify-vectors` でローカル出力と全要素が一致しました。

### 旧値「30日」に直接一致する現行規則との比較

2026-11-26、41問目に `corr-08-old-value` を追加しました。既存の証明書メモを根拠に、有効期間が明示された Claim「クライアント証明書の更新周期は 30 日である」を `t4_final` までに公開します。この記録時点で、2026-06-15 に有効と確認できる情報を `30日` で検索します。Vector は使いません。

| 修正前 → 修正後 | 現在有効な Claim | 字句の一致度 | 順位の内訳 | RRF 合計 |
| ---: | --- | ---: | --- | ---: |
| 1位 → 2位 | ログの保存上限を90日に延長（`c_ret_v2`） | 0.312 | 字句2位・訂正1位 | 0.03252 |
| 2位 → 1位 | 証明書の更新周期は30日（`c_cert_rotation`） | 1.000 | 字句1位 | 0.01639 |

修正後は、有効な証明書が全語に直接一致して1位、ログの90日が全語に一致した旧版経由で2位になり、訂正済みのログ旧版は除外されます。「北星 本番ログ 保持期間」では、BGE-M3 でも Vector なしでも90日の新版が1位です。優先順が適用された結果では、`--verbose` に直接全語一致を `full-match=direct`、旧版経由を `full-match=predecessor` と表示します。[並べ方](../design/search.md#並べ方)

同梱41問は **38/41 → 40/41**、ペア順序は **34/35 → 35/35**。未達は `hyb-03` の1位条件だけです。`search_eval --category correction --verbose` で訂正9問を再現できます。前節と同じ40問・モデル別の保存済みベクトルでも再評価し、ログの新版が BGE-M3・Granite・EmbeddingGemma・Vector なしのすべてで1位になることを確認しました。

---

## 評価データの設計と更新手順

### タイムラインとチェックポイント（`corpus.json`）

評価DBは記録時刻の起点を `2026-11-25T00:00:00Z` に固定し、時刻を記録するトランザクションごとに 1 ミリ秒ずつ進めます。`corpus.json` の各 `checkpoint` は、その時点の `core_state.last_write_at` を保存します。これにより、同じコーパスであれば `knownAt` と `knownSince` は毎回同じ時刻を指し、新しさ・失効の順位を比較できます。

| チェックポイント | 含まれる状態 | 主な検証用途 |
| --- | --- | --- |
| `t1_initial` | 背景文書（18 件＋未抽出 Memory 4 件）、IDF 対象、訂正前の初期 Claim、区間重なり 7 件、`occurred_period` 3 件、ハイブリッド・ガード対象 | 訂正前スナップショット（`bt-01`）、共通プロフィール統合前（`bt-03-profile-before`）、`known_since` 下限 |
| `t2_updates` | 1 段/2 段訂正（`c_ret_v2`・`c_port_v2`・`c_port_v3`）、撤回（`c_trip_cancel`）、一時訂正（`c_temp_corr_v2`）、`Hokusei` プロフィール統合、新 Topic から旧 Claim へのリンク、最新雑談ノイズ | バイテンポラル（`bt-02`）、開いている判断の伝播（`corr-05-open`）、`(t1_initial, t2_updates]` の増分参照（`since-01`〜`03`） |
| `t3_closed` | `c_temp_corr_v2 → c_temp_corr_v1` の判断を `closeJudgment` で閉じた状態 | 閉じた判断の非伝播（`corr-05-closed`）、IDF・訂正・区間重なりの基準時点 |
| `t4_final` | 別 Scope（`other`）への希少語ノイズ 8 件、および `project` Scope への `t3_closed` 以降の未来ノイズ 8 件と証明書の30日更新を示す Claim を追加 | 読取り Scope 外・記録時点後の書込みが `t3_closed` の IDF や順位を汚染しないことの確認、空区間 `(t4_final, t4_final]`（`since-04`）、旧値に直接一致する現行規則（`corr-08-old-value`） |

### クエリのカテゴリ内訳（`queries.json`・41 問）

| カテゴリ | 件数 | 主な検証観点 |
| --- | --- | --- |
| `idf` | 8 | 2〜3 語の汎用語＋希少語、1,042 字長文の抜粋選択、英語＋パーツ分割（`walg_backup.sh`）、Memory/Claim 横断一貫性、Entity 複数行重複排除、1 語不変性、実 Vector 併用 |
| `correction` | 9 | 1 段訂正、2 段連鎖（`v1 ← v2 ← v3`）、撤回、通常検索（`include_changed_claims=true`）、開/閉判断の時点再現、逆向き非伝播、方式 B（実 Vector 併用）、旧値に直接一致する現行規則との順位比較 |
| `overlap` | 4 | `Overlap`（期間一致・通年・無期限・前半・3 日・境界外・未確認）、`Covers`（密着度順）、実 Vector 併用、`occurred_period` の完全包含 vs 部分重なり |
| `bitemporal` | 5 | 記録時点スナップショット、`known_at × validity`、共通プロフィール統合前後、`applies_to` |
| `known_since` | 4 | 新規記録のみ抽出、既存入口 Entity 経由の新 Claim 取得、新 Topic 経由の旧 Claim 除外、空区間 |
| `vector_hybrid` | 3 | 字句一致ゼロの日本語言い換え、英語クエリ→日本語 Claim クロスリンガル、字句＋意味＋関係の三経路合算 |
| `guard` | 3 | 古い普遍的手順が新しい雑談に負けないこと、`include_unknown` 切替えによる確かな候補列の不変性 |
| `recency` / `near_time` | 5 | Phase 4 の新しさ（`at`・`valid_from`・`expiry`）・時間近接（`near_time` の 5月/1月 切替え）の検証クエリ |

### ケースを追加・変更するとき

1. [`corpus.json`](../../crates/memnive-core/search-cases/corpus.json) または [`queries.json`](../../crates/memnive-core/search-cases/queries.json) を編集します。新しい `targetPhase` を使うときは、[search_eval.rs](../../crates/memnive-core/src/testing/search_eval.rs) の `TARGET_PHASES` にも足します。
2. テキストを追加・修正した場合は、ローカル Embedding サーバーを起動して `--embed` で [`vectors.json`](../../crates/memnive-core/search-cases/vectors.json) を再生成します（テキストを変えたのに再生成しないと、単体テストが SHA-256 不一致で失敗します）。
3. `cargo test --offline -p memnive-core --lib testing::search_eval` と `cargo run --offline -p memnive-core --example search_eval --features testing -- --verbose` で整合と指標変化を確認します。
