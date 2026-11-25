# 時間を扱う検索方式と RRF の順位（設計案）

- **作成日**: 2026-11-25
- **最終更新**: 2026-11-26（2.2 の訂正順位を同梱41問で再評価。2.3 の Entity 下限指定を Core に実装し、3モデルで検証）
- **ステータス**: Phase 0〜4 実装済み（現行仕様の正本は [検索構造](../design/search.md)）
- **関連文書**:
  - [検索構造](../design/search.md)（「並べ方」「知識の条件」「記録時点」）
  - [検索ランキングの評価データと使い方](../evaluation/search-tests.md)（41 問の評価データ・`search_eval` 手順）
  - [過剰実装と判断した指摘一覧](../design/over-engineering.md)（「判断の前提」）
  - [Workerの責務](../design/worker-responsibilities.md)（「読取りの入口」）
  - [Memoryと知識グラフのアーキテクチャ](../design/memory-and-knowledge-graph.md)（「候補の組と固定する理由」）
  - [サーバークライアント型時系列知識グラフへの拡張設計](client-server-temporal-knowledge-graph.md)（定期増分アップロード）

## 目次

- [1. 実装済み範囲の要約（正本は search.md）](#1-実装済み範囲の要約正本は-searchmd)
- [2. 残タスク](#2-残タスク)
- [3. 採らなかった案・見送り事項](#3-採らなかった案見送り事項)

---

## 1. 実装済み範囲の要約（正本は search.md）

Phase 0〜4 はすべて実装・検証済みです。詳細な仕様・境界条件・重みは [検索構造](../design/search.md)、評価結果とベンチマーク手順は [検索ランキングの評価データと使い方](../evaluation/search-tests.md) を正本としています。

### 時系列検索方式の対応状況

| 方式 | 状態 | 現行の対応先 |
| --- | --- | --- |
| A〜F（通常 / 現在有効 / 記録・有効スナップショット / バイテンポラル / 有効時間区間） | 実装済み | [検索構造](../design/search.md#知識の条件)（`known_at`・`SearchValidity`・`include_changed_claims`・`Worker` 入口） |
| G（記録時間の区間参照 `(t1, t2]`） | 実装済み | [検索構造](../design/search.md#記録時点)（`SearchInput::known_since`） |
| H（差分一覧参照） | 先送り | [2.1 先送り: 差分一覧の操作（`changes_between`）](#21-先送り-差分一覧の操作changes_between) |

### Phase 0〜4 の概要

| Phase | 内容 | 参照先 |
| --- | --- | --- |
| Phase 0 | `SearchInput::known_since`（`(known_since, known_at]` フィルタ。入口にはかけず結果候補で適用） | [記録時点](../design/search.md#記録時点) |
| Phase 1 | 40 問の評価データ（[search-cases/](../../crates/memnive-core/search-cases)・事前計算 Vector キャッシュ）・[search_eval.rs](../../crates/memnive-core/examples/search_eval.rs)・`Core::search_explain` | [評価データと使い方](../evaluation/search-tests.md) |
| Phase 2 | 最大 7 チャネルの重み付き RRF（寄与の大きい順の加算・競技順位）・`Candidate` への `ClaimTimes` キャッシュ | [並べ方](../design/search.md#並べ方) |
| Phase 3（既定オン・重み `1.0`） | `Correction`（開いている訂正・撤回先への多段 BFS 伝播）、`Overlap`（`validity: Period` 時の重なり・密着度順位）、横断共通 `N_matched` による IDF 重み付き被覆率（1 語省略、`SearchHit::lexical` 更新） | [候補の集め方](../design/search.md#候補の集め方)・[並べ方](../design/search.md#並べ方) |
| Phase 4（オプトイン・重み `0.5`） | `SearchRanking { recency, near_time }`（`At`/`Recorded`/`ValidFrom`/`Expiry` と離散距離の RRF 順位のみ、軸なし中立） | [並べ方](../design/search.md#並べ方) |

## 2. 残タスク

### 2.1 先送り: 差分一覧の操作（`changes_between`）

2 つの記録時点の間で起きた変化を漏れなく新しい順に返す操作は未実装です。利用可能なデータは `saved_at` / `known_from` と、`claim_judgment`・`entity_profile_member`・`entity_profile_name` の開閉履歴（[schema.sql:241](../../crates/memnive-core/src/schema.sql#L241)、[schema.sql:275](../../crates/memnive-core/src/schema.sql#L275)、[schema.sql:290](../../crates/memnive-core/src/schema.sql#L290)）で、忘却・作り直しに墓標がないため削除済みレコードは返せません。

`cursor` は `find` / `related` にそろえる想定ですが、要件が [サーバークライアント型拡張設計](client-server-temporal-knowledge-graph.md#4-定期増分アップロードの設計db-非依存の同期契約) の定期増分アップロード・`delete_epoch` と重なるため、同期機能の設計時に合わせて仕様を確定・実装する方針として先送りします。

### 2.2 検証項目: 既知の `firstHit` 未達 2 問

2026-11-25 の `search_eval --compare-baseline` では当時の 40 問中 `38/40` 合格（MRR `0.908`・NDCG@5 `0.902`・Pairs `34/34`・Pend `0`）で、未達の 2 問はいずれも正解が **2 位** です（[ベースラインとの比較記録](../evaluation/search-tests.md#ベースラインと-phase-04-の比較記録)）。

- `corr-07-hybrid-now`: 本命 `c_ret_v2` は `Sem#1 Cor#1`（`0.03279`）だが字句一致 0 のため、3 チャネル合算の `c_idf_kinmokusei`（`Lex#2 Sem#4 Rel#2 = 0.04788`）が 1 位。
- `hyb-03`: 本命 `c_hyb_oncall` が `sim=0.676 < min_similarity=0.73` で `Sem` チャネルに乗らず `Lex#1 Rel#1`（`0.03279`）となり、`c_ret_v1`（`Lex#4 Sem#1 Rel#1 = 0.04841`）が 1 位。

**同梱データでの検証は完了しました（2026-11-25）。** BGE-M3 の `min_similarity` を `0.74` にすると訂正の問題が1位に上がり、全体は39/40問合格しました。`0.77` では対象の2問とも1位になりますが、言い換えと英日検索の2問で正解が結果から外れ、全体は38/40問でした。[閾値別の順位と合否](../evaluation/search-tests.md#firsthit-未達-2-問の閾値検証)

モデル別に下限を算出すると、オンコール検索は Granite で1位、BGE-M3 と EmbeddingGemma で2位でした。修正前の訂正検索では、3モデルと Vector なしの全条件で訂正先が候補に入り、いずれも1位には届きませんでした。[モデル別の順位と訂正前後の比較](../evaluation/search-tests.md#embedding-モデルを差し替えた比較)

**訂正順位は実装・検証済みです（2026-11-26）。** 現在有効な情報を求める検索では、全語に直接一致する現行の記録と、全語に一致した旧版から届く訂正先を区別します。[現行の並べ方](../design/search.md#並べ方)

| 検索語 | このコーパスで確認した結果 |
| --- | --- |
| 北星 本番ログ 保持期間 | 訂正を知る前は旧版「30日」が1位。訂正を知った後は新版「90日」が1位。Vector なしでも満たす。 |
| 30日 | 有効な証明書の「30日」が1位、旧版経由で見つかるログの「90日」が2位。訂正済みの旧版は返さない。 |

「30日」は旧版を覚えている人の手がかりにも、別の規則の現行値にもなります。旧版への一致は開いている訂正関係を通じた根拠として扱い、新版の本文への字句一致とは区別します。Embedding の下限は引き続き呼び出し側がモデルに合わせて指定し、共通の第2閾値と RRF の一律の重み変更は見送ります。

修正後の同梱評価は40/41問合格、ペア順序は35/35です。残る `hyb-03` はオンコール検索の意味順位に関する継続検証項目です。[旧値「30日」での実測](../evaluation/search-tests.md#旧値30日に直接一致する現行規則との比較)

### 2.3 Entity 候補のしきい値を接続先ごとに指定する

**A案を採用し、Core API を実装しました（2026-11-26）。** 既存の `save_vectors` は既定の `0.80` を使い、呼び出し側は `save_vectors_with_options` で接続先に合う Entity 用の下限を渡せます。値は新しく保存する名前・説明の候補選択に適用します。過去に保存した候補は保持します。[現行仕様](../design/memory-and-knowledge-graph.md#候補の組と固定する理由)

判断の根拠は、同じ正解9件を含むデータで、既定値での比較候補数が BGE-M3 で18件、Granite で54件、EmbeddingGemma で41件に分かれたことです。`0.90` に上げると BGE-M3 だけが正解を2件取りこぼしました。モデル別の値は呼び出し側が選べる参考値として記録しました。[モデル・次元別の参考値と再現手順](../evaluation/entity-thresholds.md)

検索はすでに Worker が接続先の値を渡しており、Core の省略時既定は `0.78` です。Claim の Vector 候補は1回の保存につき絶対下限なしの上位10件です。今回の変更範囲は Core API とその検証・文書までで、Worker の Entity 用設定は別リポジトリの作業です。[Worker の検索入力](https://github.com/sabit63/memnive/blob/964657a164a738f931c39c6bbef4b161d7e5ccd0/crates/memnive/src/worker/work/vector.rs#L163)

## 3. 採らなかった案・見送り事項

| 案 | 採らなかった理由 / 見送り方針 |
| --- | --- |
| FTS5 の `bm25()` を字句順位に使う | 索引内の語頻度が常に `1` で、統計が全 Scope・全時点を混ぜるため `known_at` を固定しても順位が安定しません |
| IDF の母集団 `N` を全可視件数の `COUNT(*)` にする | 40,000 件規模で 2 語以上の希少語検索に全件走査の遅延が生じ、`idf-02` 等で汎用語 2 語の和が希少語 1 語を上回るため `N_matched` を採用しました |
| 新しさ（`recency`）を常に有効にする | 古くても今も当てはまる事実を下げ、弱い一致の最新記録を押し上げる副作用があるため `SearchRanking` のオプトインにしました |
| Phase 4 に RRF 後の連続減衰ブースト／ペナルティ乗算を使う | ペナルティ乗算では軸を持たない記録（Memory 等）が `× 1.0` で不当に優遇されます。また Phase 4 はシンプルさを優先し RRF の順位のみ（重み `0.5`）で確定しました |
| `SearchRanking::prefer_validity: bool` で `validity` を上書きする | ハード制約とソフト優先度が混在して組み合わせが曖昧になるため、直交な `near_time: Option<i64>` に分けました |
| 訂正伝播を既存 `Relation` チャネルに混ぜる | Vector を持たない Topic と Claim の入口尺度が崩れ既存順位に影響するため、専用チャネル `Correction` に分離しました |
| Phase 3 の公開 API トグルや `SearchHit` への `testing` フィールド追加 | 有効性確認済みのため既定オンで公開 API を簡潔に保ち、評価用の説明出力と切替えは `Core::search_explain` に分離しました |
| 条件付きチャネル（`related_to` 順位・原文→Claim 伝播）と多段一般グラフ / PageRank | 費用増や必要性が未検証のため現時点では採用しません（[判断の前提](../design/over-engineering.md#判断の前提共通の線引き)） |
| `RRF_K = 60.0` と RRF チャネル重み（`1.0` / `0.5`）の公開設定化 | RRF は類似度の生値ではなく順位のみを使うため Embedding モデルのスコア分布差に影響されず、モデル差は `min_similarity` で吸収できるため固定を維持します（[search/rank.rs:11](../../crates/memnive-core/src/search/rank.rs#L11)、[search/rank.rs:41](../../crates/memnive-core/src/search/rank.rs#L41)。2.2 の検証でも RRF の一律重み変更は見送り）。見直すのは `recency` の効きを用途別に変えたい等の検索 UX 要件が出たときのみです |
| 候補上限件数（Claim `10`・Entity `5`・`MAX_NAME_CANDIDATES = 5`）の公開設定化 | Top-K の順位ベースであり Embedding モデルの帯域差で破綻しにくいため、設定面と検証コストを増やさず実測で問題化するまで固定を維持します（[vector/storage.rs:294](../../crates/memnive-core/src/vector/storage.rs#L294)、[llm/entity/candidates.rs:9](../../crates/memnive-core/src/llm/entity/candidates.rs#L9)） |
