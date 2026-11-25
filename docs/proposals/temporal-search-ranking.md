# 時間を扱う検索方式と RRF の順位（設計案）

- **作成日**: 2026-11-25
- **最終更新**: 2026-11-25（Phase 0〜4 を実装・検証済み。8.3 `changes_between` のみ増分エクスポート設計に合わせて別タスク）
- **ステータス**: Phase 0〜4 実装済み（8.3 `changes_between` のみ未着手・別タスク）
- **関連文書**:
  - [検索構造](../design/search.md)（「並べ方」「知識の条件」「記録時点」）
  - [検索ランキングの評価データと使い方](../evaluation/search-tests.md)（評価データ・`search_eval` の実行とキャッシュ再生成手順）
  - [過剰実装と判断した指摘一覧](../design/over-engineering.md)（「判断の前提」）
  - [Workerの責務](../design/worker-responsibilities.md)（「読取りの入口」）
  - [サーバークライアント型時系列知識グラフへの拡張設計](client-server-temporal-knowledge-graph.md)（増分エクスポート）

## 目次

- [1. 背景](#1-背景)
- [2. 今の実装](#2-今の実装)
- [3. 検索方式](#3-検索方式)
- [4. 順位の候補](#4-順位の候補)
- [5. 検索方式ごとの組み合わせ](#5-検索方式ごとの組み合わせ)
- [6. 順位ごとの実装可能性](#6-順位ごとの実装可能性)
- [7. 合わせ方の変更](#7-合わせ方の変更)
- [8. 差分参照と記録時間の区間](#8-差分参照と記録時間の区間)
- [9. 実装の前に決めること](#9-実装の前に決めること)
- [10. 進め方](#10-進め方)
- [11. テスト](#11-テスト)
- [12. 採らなかった案](#12-採らなかった案)
- [13. 後からの変更](#13-後からの変更)

---

## 1. 背景

時系列知識グラフの検索として、次の 2 つを確かめました（2026-11-25）。

- 時間を扱う検索方式（現在有効な情報、時刻 t のスナップショット、バイテンポラル、区間参照、差分参照）が使えるか。
- RRF が合わせる順位に、ベクトル・BM25・グラフ近傍・新しさ・時間近接・区間重なりが入っているか。

この文書は、確かめた結果と、検索方式ごとに役に立つ順位、その実装可能性と実装方針をまとめます。

## 2. 今の実装

### 2.1 検索方式

| 方式 | 状態 | 今の指定と制限 |
| --- | --- | --- |
| 現在有効な情報だけ | 一部 | 専用の指定はありません。`validity: At(now)`・`include_changed_claims: false`・`include_unknown: false` を組み合わせます。訂正しても古い Claim の適用期間は閉じないので、訂正の判断で外すしかありません。`include_unknown: false` では、適用期間を持たない Memory・Topic・Entity がすべて外れます |
| 時刻 t のスナップショット | 実装済み | 記録時間は `known_at`（`search`・`find`・`related`・`get_knowledge`）、有効時間は `SearchValidity::At(t)` で指定します |
| バイテンポラル | 実装済み（制限あり） | `known_at` と `validity` を同じ要求で指定できます。有効時間を持つのは Claim だけです。Claim・Topic・Entity には `known_to` がなく、記録時間の上で終わりません。忘却と作り直しは物理削除なので、過去の記録時点でも消した記録は戻りません。Vector は記録時点の対象ではありません |
| 区間参照（有効時間） | 実装済み | `SearchValidity::Period`（`Overlap`・`Covers`）、`occurred_period`、`period`（発言日時） |
| 区間参照（記録時間） | 未実装 | `known_at` は 1 点だけです。`period` が公開した時刻で判定するのは Topic・Entity だけです |
| 差分参照 | 未実装 | 2 つの時刻の間の変化を返す操作はありません。結果の `changes`（記録時点で開いている訂正・撤回）と `known_from` が近い情報です |

参照: [search.rs:128](../../crates/memnive-core/src/search.rs#L128)（`SearchValidity`）、[db.rs:241](../../crates/memnive-core/src/db.rs#L241)（記録時点の既定と切り詰め）、[knowledge/visibility.rs](../../crates/memnive-core/src/knowledge/visibility.rs)（可視性）。

### 2.2 RRF の順位

`search` は 3 つの順位（[candidates.rs:52](../../crates/memnive-core/src/search/candidates.rs#L52) の `ranks: [Option<usize>; 3]`）を `1/(60+順位)` で足します（[rank.rs:81](../../crates/memnive-core/src/search/rank.rs#L81)）。順位ごとの重みはありません。

| 順位の候補 | 状態 | 今の扱い |
| --- | --- | --- |
| ベクトル | 入っている | 似ている度合い `(cos+1)/2` の高い順。下限（既定 0.78）より低ければ順位なし（[rank.rs:16](../../crates/memnive-core/src/search/rank.rs#L16)）。記録の値は、片ごとの Vector の似ている度合いの最大値です（[candidates.rs:122](../../crates/memnive-core/src/search/candidates.rs#L122)） |
| BM25 | 入っていない | 字句の順位は、一番多くの検索語を含む文での検索語の割合（被覆率）で決めます（[lexical.rs:58](../../crates/memnive-core/src/text/lexical.rs#L58)）。語の重み（IDF）・語の頻度・文書の長さの補正はありません。FTS5 の `MATCH` は候補を集めるだけで、`bm25()` は使いません |
| グラフ近傍 | 一部 | 直接見つかった Topic・Entity を入口にし、1 歩先の Claim に一番よい入口の順位を渡します。Entity は共通プロフィールのメンバーまで広げます（[relations.rs:57](../../crates/memnive-core/src/search/relations.rs#L57)、[rank.rs:50](../../crates/memnive-core/src/search/rank.rs#L50)）。2 歩以上・辺の重み・中心性はありません |
| 新しさ | 入っていない | 合わせた値が同じときにだけ新しい順に並べます（[rank.rs:92](../../crates/memnive-core/src/search/rank.rs#L92) の `tie_key`） |
| 時間近接 | 入っていない | `validity: At(t)` は含むかどうかで絞るだけです（[conditions.rs:141](../../crates/memnive-core/src/search/conditions.rs#L141)） |
| 区間重なり | 入っていない | `Overlap`・`Covers`・`occurred_period` は一致・除外・未確認に分けるだけで、重なった割合は計算しません（[conditions.rs:141](../../crates/memnive-core/src/search/conditions.rs#L141)、[conditions.rs:172](../../crates/memnive-core/src/search/conditions.rs#L172)） |

知識の条件で未確認になった候補は、確かな候補をすべて並べた後に置きます。順位は 2 つのグループで別々に付けます（[candidates.rs:207](../../crates/memnive-core/src/search/candidates.rs#L207)）。`find` と `related` は漏れなく新しい順に返す操作で、RRF を使いません。

## 3. 検索方式

この文書では、検索方式を記録時間と有効時間の指定で次のように分けます。

| 記号 | 方式 | 答える問い | 記録時間 | 有効時間 | 今の指定 |
| --- | --- | --- | --- | --- | --- |
| A | 通常の検索 | X について何が分かっているか | 最新 | なし | 既定 |
| B | 現在有効な情報 | 今も当てはまることは何か | 最新 | 今 | `At(now)` と 2 つの除外（2.1） |
| C | 記録時間のスナップショット | 時刻 t の時点で何を知っていたか | t | なし | `known_at: t` |
| D | 有効時間のスナップショット | 時刻 t に何が当てはまっていたか | 最新 | t | `validity: At(t)` |
| E | バイテンポラル | 時刻 t1 の時点で、時刻 t2 に何が当てはまると記録していたか | t1 | t2 | `known_at: t1` と `At(t2)` |
| F | 有効時間の区間参照 | 期間 P に当てはまっていたことは何か | 最新か指定 | P | `validity: Period`、`occurred_period`、`period` |
| G | 記録時間の区間参照 | t1 より後、t2 までに記録されたことは何か | (t1, t2] | なし | なし |
| H | 差分参照 | t1 から t2 で何が変わったか | t1 と t2 | なし | なし |

`find` と `related` はこの表に入れません。漏れなく新しい順に返すことが約束で、順位を合わせる対象ではないためです。

## 4. 順位の候補

### 4.1 ベクトル（今もある）

今のままで使えます。変える点はありません。Vector は記録時点の対象ではないので、後から Vector が届くと同じ記録時点でも順位が変わります。これは今の仕様と同じです（[検索構造](../design/search.md#記録時点)）。

### 4.2 BM25

FTS5 の `bm25()` をそのまま使うのは勧めません。理由は 2 つです。

- **語の頻度が常に 1 です。** 索引には記録ごとに重複を除いた語を入れています（[words.rs:62](../../crates/memnive-core/src/text/words.rs#L62) の `index_words`）。BM25 のうち効くのは、語の重み（IDF）と文書の長さの補正だけです。
- **統計が読取りの範囲と合いません。** FTS5 は全行数・語ごとの行数・平均の長さを表全体で数えます。`memory_fts` は全 Scope の Memory、`knowledge_fts` は全 Scope の Claim・Topic 見出し・Entity の呼称と説明・プロフィール名を 1 つの表に入れています（[schema.sql:21](../../crates/memnive-core/src/schema.sql#L21)、[schema.sql:383](../../crates/memnive-core/src/schema.sql#L383)）。読取り Scope の外の記録や、記録時点より後に公開した記録で値が変わるので、記録時点を固定しても順位が変わります。

代わりに、Rust 側で語の重みを計算できます。FTS5 が返した行はもう全件を解析し直しているので（[lexical.rs:58](../../crates/memnive-core/src/text/lexical.rs#L58)）、材料の多くはそろっています。ただし、数える範囲（母集団）と計算手順を次のように設計する必要があります。

- **FTS5 が返す行の範囲**: 字句の SQL が返すのは、検索語のどれかを含み、記録時点で見えていて、読取り Scope にある行です（[candidates.rs:261](../../crates/memnive-core/src/search/candidates.rs#L261)、[candidates.rs:282](../../crates/memnive-core/src/search/candidates.rs#L282)）。Memory では、さらに期間（`period`）と、Claim の根拠になった原文の除外をこの SQL の中でかけます。知識の側では、期間・訂正済みの除外・知識の条件は SQL の後でかけます（[candidates.rs:181](../../crates/memnive-core/src/search/candidates.rs#L181)）。Topic と Entity は、結果に出さない検索でも Claim の入口として検索します（[candidates.rs:138](../../crates/memnive-core/src/search/candidates.rs#L138)）。
- **語ごとの文書数**: FTS5 が返した行で数えます。最終の候補で数えると、`include_unknown` を切り替えただけで文書数が変わり、確かな候補の字句の順位まで変わります。これは「未確認を含めても外しても確かな候補の順は変わらない」という今の約束（[検索構造](../design/search.md#並べ方)）を破ります。
- **母集団の単位（検索対象横断の共通 IDF を推奨）**: `direct_ranks` は Memory と Claim を同じ 1 本の字句順位に並べます。種類ごとに別の IDF を使うと、同じ検索語の部分集合に一致した Memory と Claim でスコアが変わり、順位が逆転し得ます。検索で走査した種類全体で共通の `N` と `df(t)` を合算し、各検索語に 1 つの重みを付ける方が、種類をまたいだ比較の一貫性を保てます。
- **1 パス解析＋メモリ上 2 パス採点**: 今の `best_lexical_match`（[lexical.rs:58](../../crates/memnive-core/src/text/lexical.rs#L58)）は、`lex` で `index_words`（内部で `index_tokens`）を呼び、最良更新時に位置取得のため `index_tokens` をもう 1 回呼んでいます。代わりに FTS5 行の走査（パス 1）で各文を `index_tokens` 1 回だけ回し、**(a) 文ごとの一致検索語インデックス集合と最初の一致位置**、**(b) `Key` 単位の一致検索語の和集合（= 文書単位の `df`）** を同時に集めます。これにより、Entity の呼称・説明・プロフィール名の複数行も `Key` 単位で自然に 1 文書へ集約され、保存済みの `fts.terms` を読み直す必要もありません。パス 2 では IDF を確定した後、メモリ上で各候補の一致文から IDF 重み付き被覆率が最も高い文（同点は先頭の文）を選びます。IPADIC の呼び出し回数は増えず、むしろ減ります。
- **1 語クエリの省略**: IDF 重み付き被覆率では、検索語が 1 語だけのとき重みが約分されて常に `1.0` になります。そのため `terms.len() == 1` の検索では `COUNT(*)` と IDF 計算を丸ごと省けます。
- **`COUNT(*)` の性能注意点**: 全体の数 `N` は FTS5 が返す行と同じ条件で `COUNT(*)` を実行しますが、`memory_input` には `saved_at` を含む索引がなく（[schema.sql:49](../../crates/memnive-core/src/schema.sql#L49)）、`!include_represented` では `NOT EXISTS (claim_evidence ...)` も伴います（[candidates.rs:269](../../crates/memnive-core/src/search/candidates.rs#L269)）。40,000 件の Scope で 2 語以上の希少語検索（従来は FTS5 で数行しか読まず 1ms 未満）を行う場合、`COUNT(*)` の全件走査が遅延の支配項になる恐れがあります。実装前に `examples/perf.rs` で実測し、重い場合は `N` の定義（`NOT EXISTS` を省いた可視件数など）や索引の要否を判断します。
- **`SearchHit::lexical` の扱い（既定オン）**: 評価で優位性を確かめたうえで、現行の単純被覆率を IDF 重み付き被覆率で置き換え、公開 API にオン／オフの切替えは設けません。値域は今の被覆率と同じ `0..=1` であり、抜粋の選定・字句の順位・返却値の単調性をそろえるため、`SearchHit::lexical` も重み付き被覆率に更新します。
- **境界の場合**: 読取り Scope が空、検索語から語が抽出できない、文書数が 0 の語（例: スムージング `ln((N + 1) / (df + 1)) + 1` で正の値を保つ）、を仕様に入れます。

計算の形は 2 案あります。

| 案 | 計算 | 長所 | 短所 |
| --- | --- | --- | --- |
| IDF で重みを付けた被覆率 | 一番よい文に含まれる検索語の IDF の和 ÷ 検索語全体の IDF の和 | 文ごとの採点と抜粋の基準が今と同じです。値が 0〜1 に収まり、1 語クエリでは `COUNT(*)` を省けます | 語の頻度と長さは使いません |
| BM25 | 記録全体か文ごとに、語の頻度・IDF・長さの補正を使う | 一般的な手法で、長い Memory の扱いを調整できます | 値の範囲が統計で変わり、Memory と Claim を 1 つの順位で比べにくくなります。抜粋の基準と採点の単位がずれ、1 語クエリでも統計が要ります |

会話の文は短く、長さの補正は文ごとの採点ですでに効いています。そのため、まず IDF で重みを付けた被覆率を勧めます。効かない語（よく出る語）と効く語（固有名詞など）を区別することが、BM25 の効果の大部分です。

### 4.3 グラフ近傍

今の 1 歩の関係に足せるものは次の 4 つです。

| 案 | 内容 | データ | 役に立つ場面 |
| --- | --- | --- | --- |
| 訂正先への伝播 | 検索語に一致した Claim が、記録時点で開いている訂正・撤回の対象なら、訂正・撤回した Claim に関係の順位を渡します | `claim_judgment`（[relations.rs:109](../../crates/memnive-core/src/search/relations.rs#L109) の `changes` がすでに読みます） | B。`include_changed_claims: false` で古い Claim を外しても、代わりの新しい Claim が検索語を含まなくても上に来ます |
| `related_to` を順位に使う | 起点から 1 歩先を絞らずに、順位を渡します | 今の `neighbors`（[relations.rs:28](../../crates/memnive-core/src/search/relations.rs#L28)） | 会話の文脈に近い記録を優先したいとき |
| 原文から Claim への伝播 | 検索語に一致した原文が Claim の根拠なら、その Claim に順位を渡します | `claim_evidence`（[relations.rs:219](../../crates/memnive-core/src/search/relations.rs#L219) の `links_sql`） | Claim の本文に残らなかった語で Claim を見つけたいとき |
| 多段・PageRank | 2 歩以上や中心性 | 今の表で計算はできます | 今は勧めません（[12](#12-採らなかった案)） |

訂正先への伝播は、今の関係の順位（[rank.rs:50](../../crates/memnive-core/src/search/rank.rs#L50) の `relation_ranks`）に処理を足すだけでは実現できません。`relation_ranks` は、条件の判定とグループ分けが終わった後で順位を振り直すだけで、候補を増やさないためです。次のように、入口の段階と専用チャネルで扱います。

- **入口にします。** 検索語に直接一致した Claim を、Topic・Entity と同じ段階で入口にします（[candidates.rs:151](../../crates/memnive-core/src/search/candidates.rs#L151)）。入口は `period`・知識の条件・`include_changed_claims: false` の除外より前に選ぶので、期限切れや訂正済みで外される古い Claim も入口になれます。
- **向きは 1 つ、多段 BFS で最後までたどります。** 判断の `candidate`（訂正・撤回された古い Claim）から `source`（訂正・撤回した Claim）へだけたどります。今の Claim どうしの 1 歩（[relations.rs:190](../../crates/memnive-core/src/search/relations.rs#L190) の `claim_peers_sql`）は両向きなので、そのまま使いません。条件は、同じ Scope、判断が記録時点で開いている、`source` が公開済み、の 3 つです。A を B が訂正し B を C が訂正している連鎖で `include_changed_claims: false` のとき、1 歩では B しか届かず B も外れるため、開いている判断を最後までたどります。`claim_judgment` には `source_claim_row_id <> candidate_claim_row_id` しか制約がなく循環を禁じていないため（[schema.sql:235](../../crates/memnive-core/src/schema.sql#L235)）、必ず `visited` 集合を持つ BFS で終了を保証します。
- **専用チャネルに分離します（推奨）。** Topic（Vector を持たない）と Claim（Vector を持つ）を同じ入口の並びで比べると尺度がそろわず、訂正がないクエリでも既存の Topic・Entity 入口順位に影響しかねません。7 章の可変チャネル化を活かし、訂正先への伝播は Topic・Entity の `Relation` チャネルとは別の **専用チャネル（例: `Correction`）** にします。直接一致した Claim どうしで入口順位を付け、たどった先には最もよい入口の順位を渡したうえで、確かな候補・未確認の候補のグループごとに 1 から振り直します（同順位の扱いは `relation_ranks` と同じ）。これにより、既存 `Relation` 順位を乱さず、重みも独立に調整でき、Topic 経由かつ訂正先である Claim には両方の順位が付きます。
- **既定オンで適用します。** Topic・Entity からの 1 歩伝播（現行も切替えフラグなし）と同じく、`Claim` が検索対象に入るときは既定で訂正・撤回先へ伝播させます。これにより、`include_changed_claims: true` では訂正・撤回した Claim も候補に入り、`include_changed_claims: false` では古い Claim を外しつつ代わりの新しい Claim が残ります（既存の [search/tests.rs:685](../../crates/memnive-core/src/search/tests.rs#L685)・[search/tests.rs:692](../../crates/memnive-core/src/search/tests.rs#L692) などの期待値も新仕様に合わせて更新します）。
- **たどった先にも条件をかけます。** たどった先の Claim は、ほかの候補と重複を除いた後で、期間・知識の条件・訂正済みの除外を通します。`candidates` の数に入るのは、条件を通った新しい候補だけです。

原文から Claim への伝播は費用が大きくなります。今は、Claim の根拠になっている原文を SQL の段階で候補から外し、処理の量を抑えています（[candidates.rs:269](../../crates/memnive-core/src/search/candidates.rs#L269)）。伝播するには、その原文も検索して解析し直す必要があります。

### 4.4 新しさ

新しさは、時刻の軸と基準の時刻を決めないと定まりません。

| 軸 | Memory | Claim | Topic・Entity | 向く問い |
| --- | --- | --- | --- | --- |
| 発生側の時刻（今の `at`） | 発言日時（なければ保存時刻） | 根拠の Memory ごとの発言日時（なければ保存時刻）の一番新しい値（[candidates.rs:228](../../crates/memnive-core/src/search/candidates.rs#L228)） | 公開した時刻 | 最近話したこと |
| 記録した時刻 | 保存時刻 | 公開した時刻（`known_from`） | 公開した時刻 | 最近覚えたこと |
| 有効期間の開始 | なし | `valid_from`（解決済みのみ。`Unbounded`・`Unknown` はなし） | なし | その時点で一番新しい状態（D・E） |
| 失効からの経過 | なし | 開始前と分かる場合は順位なし。終了が基準より後か無期限なら 0、終了済みなら最後の有効ミリ秒からの経過 | なし | もう当てはまらない事実を下げる |

基準の時刻は、B と C では記録時点、D と E では有効時間に指定した時刻 t です。基準より後の時刻の候補には順位を付けません。

**RRF では減衰の形が効きません。** RRF は順位だけを使います。新しい順に並べた順位は、指数減衰でも線形でも同じなので、半減期を変えても結果は変わりません。「古いほど重みを下げる」の度合いを効かせるには、次のどちらかが要ります。

- **RRF の後に非負のブーストを足す（または掛ける）**: 単純に `fused * 2^(-経過/半減期)` のように 1 以下を掛けるペナルティ形にすると、**その軸を持たない記録（例: `valid_from` を持たない Memory・Topic・Entity や基準時刻より後の記録）が `× 1.0` のまま優遇され、時刻を持つ記録より上に来る**逆転が起きます。減衰を効かせるなら、`fused * (1 + α * 2^(-経過/半減期))` または RRF 尺度に合わせた加算 `α / (60 + 1) * 2^(-経過/半減期)` のように、軸のない記録の寄与が `0`（中立）になる形にします。
- **順位を付ける範囲を限る**: 半減期の数倍より新しい候補だけに RRF の順位を付けます。

**副作用があります。** すべての候補に時刻がある軸（`at`・記録した時刻）では、新しさの順位はどの候補にも付きます。重み 1 で足すと字句の順位 1 位と同じ強さになり、少しだけ一致した新しい Memory が、よく一致した古い記録より上に来ます。また、古くても今当てはまる事実（誕生日、手順、`semantic`・`procedural` の Topic）まで下げます。「失効からの経過」を使えば、今も当てはまる Claim は下げずに済みます。

### 4.5 時間近接

指定した時刻 t と、記録の時刻との距離です。

- **Claim**: 適用期間 [`valid_from`, `valid_to`) が t を含めば 0、含まなければ近い方の端までの距離です。発生時刻も同じように計算できます。
- **Memory**: `|at − t|`。
- **Topic・Entity**: 有効時間を持たないので、順位なし。
- **境界が不明なとき**: 距離が決まらなければ順位なしです。片方の境界しか分からなくても、決まる場合があります。たとえば t が既知の開始より前なら、終わりが不明でも距離は「開始 − t」です。t が既知の開始より後で終わりが不明なら、t を含むかどうかが分からないので距離は決まりません。判定は今の `valid` と同じ 3 値の考え方にそろえます。

**適用期間の距離は、今の絞り込みと組み合わせると意味がなくなります。** `validity: At(t)` は、t を含まないと分かる Claim を外します。既知の開始が t より後なら、終わりが不明でも外します。そのため、残る候補の適用期間の距離は次のとおりです。

- 確かな Claim: すべて 0。
- 未確認の Claim: 要る境界が不明なので、距離が決まらない。

`At(t)` の絞り込みの下で時間近接が効くのは、次の 2 つだけです。

- **Memory の発言日時**: Memory は未確認のグループに入ります（2.2）。D・E で「時刻 t のころの発言」を上に並べられます。
- **Claim の発生時刻**: 発生時刻は適用期間とは別の軸なので、適用期間が t を含む確かな Claim どうしでも距離が違います。

適用期間の距離を順位に使う場合、`SearchConditions::validity` の意味をフラグで上書きするのではなく、**`SearchConditions` はハード制約（除外と `unverified` 判定）のまま不変とし、ソフトな時間近接は `SearchRanking` 側の独立した指定（例: `near_time: Option<i64>`）として持たせる**方針を勧めます（7 章・12 章）。これにより、`validity: None` や `Covers` や `include_unknown: false` との曖昧な組み合わせを避けつつ、「2026 年内で絞りつつ（`conditions`）、6 月 15 日に近い順（`ranking`）」も自然に表現できます。

### 4.6 区間重なり

指定した期間 Q = [a, b) と記録の区間 C との重なりです。差分計算は `i64` の引き算で溢れないよう `i128` で行います。

| 値 | 計算 | 意味 | 無期限の境界 |
| --- | --- | --- | --- |
| 被覆率 | \|Q∩C\| ÷ \|Q\| | 期間のどれだけに当てはまるか | 計算できます |
| 密着度 | \|Q∩C\| ÷ \|C\| | どれだけその期間に絞った話か | \|C\| が無限なので 0 |

- **`Overlap` では `(被覆率, 密着度)` の 2 段比較を使います。** 被覆率だけだと、無期限の常時事実 `[Unbounded, Unbounded)` と期間ぴったりの `[a, b)` がどちらも `1.0` で同点になります。第 1 キーを被覆率、第 2 キーを密着度（両方が同じ組だけ同順位）にすれば、無期限の事実を落としすぎず、期間に特化した Claim を上に並べられます。
- **`Covers` では密着度で並べます。** 被覆率が常に 1 なので、より狭い期間で覆う Claim を上に並べます。
- **`occurred_period` の扱い**: `occurred_period` で確かな候補（`Matching`）になるのは期間 Q に完全に収まるイベントだけです（[conditions.rs:172](../../crates/memnive-core/src/search/conditions.rs#L172)）。ここに被覆率 `|Q∩C| ÷ |Q|` を付けると「長いイベントほど上」になる副作用があります。まず `validity: Period` を対象にし、`occurred_period` を扱う場合も未確認（一部重なり）グループだけ密着度 `|Q∩C| ÷ |C|`（イベントのうち期間内に入った割合）で並べる形に分けます。
- 境界が不明なら順位なしです。
- Memory の発言日時は点なので、期間に入るかどうかしか分からず、割合は計算できません。

## 5. 検索方式ごとの組み合わせ

記号: ◎ 効果が大きい、○ 使える、△ 条件付き、— 使わない。

| 方式 | ベクトル | BM25（IDF） | グラフ近傍 | 新しさ | 時間近接 | 区間重なり |
| --- | --- | --- | --- | --- | --- | --- |
| A 通常 | ◎ | ◎ | ◎ | △ 指定したときだけ（4.4 の副作用） | — | — |
| B 現在有効 | ◎ | ◎ | ◎ 訂正先への伝播 | ○ 有効期間の開始 | — 全員が今を含む | — |
| C 記録時間のスナップショット | ◎ | ◎ | ◎ | ○ 基準を t にした新しさ | — | — |
| D 有効時間のスナップショット | ◎ | ◎ | ◎ | ○ 有効期間の開始が t に近い順 | △ Memory の発言日時・Claim の発生時刻・`near_time`（4.5） | — |
| E バイテンポラル | ◎ | ◎ | ◎ | ○ D と同じ | △ D と同じ | — |
| F 有効時間の区間参照 | ◎ | ◎ | ○ | △ | △ 期間の外の近さ（`near_time`） | ◎ |
| G 記録時間の区間参照 | ◎ | ◎ | ○ | ○ 記録した時刻 | — | — |
| H 差分参照 | — | — | — | — | — | — |

- **B・D・E の新しさ**: 適用期間で絞った後に残る Claim のうち、開始が新しいものを上に並べます。「その時点で一番新しい状態」を先に返すためです。
- **H**: 順位の問題ではありません。変化を漏れなく返す一覧の操作として設計します（[8](#8-差分参照と記録時間の区間)）。検索語で探すなら G と同じ組み合わせです。

## 6. 順位ごとの実装可能性

| 順位 | 材料 | 追加の費用 | 変更量 | 効果 | 判定 |
| --- | --- | --- | --- | --- | --- |
| IDF で重みを付けた字句 | FTS5 が返した行の 1 パス解析結果、横断の件数 | 2 語以上で `COUNT(*)`（1 語は省略可）。IPADIC 解析回数は減少（4.2） | 中 | 中〜大 | 勧める（評価データと `perf.rs` で確かめた後） |
| FTS5 の `bm25()` | FTS5 の統計 | 小 | 小 | 順位が記録時点で安定しません | 見送る |
| 訂正先への伝播 | `claim_judgment` | 直接一致 Claim からの BFS 読取りと、たどった先の条件の判定 | 中（入口＋専用チャネル、4.3） | B で大 | 勧める（評価データで効果を確かめた後） |
| `related_to` を順位に使う | 今の 1 歩先 | ほぼなし | 小（API の指定） | 中 | 条件付き |
| 原文から Claim への伝播 | `claim_evidence` | 根拠になっている原文の検索と再解析 | 中 | 中 | 条件付き |
| 新しさ（順位／RRF 後ブースト） | `at`・`known_from`・`valid_from` | `known_from` は既存 `candidate()` に 1 列追加のみ。`valid_from` は `claim_time` 読取り | 小 | 中（副作用あり） | 条件付き（Phase 4・既定は切る） |
| 時間近接（`near_time`） | `claim_time`、`at` | Claim ごとの `claim_time` の読取り | 中 | 中 | 条件付き（Phase 4・既定は切る） |
| 区間重なり | `claim_time` | なし（条件の判定で読んだ境界を `Candidate` に保持して使い回す） | 小 | F で大 | 勧める（評価データで効果を確かめた後） |
| 多段グラフ・PageRank | 今の表 | 大 | 大 | 不明 | 見送る |

費用の補足:

- `claim_time` は今、2 か所で読みます。1 つは条件の判定で、時間の条件を指定したときだけ Claim の候補ごとに読みます（[conditions.rs:95](../../crates/memnive-core/src/search/conditions.rs#L95)）。もう 1 つは結果の組み立てで、返す Claim ごとに読みます（[hits.rs:93](../../crates/memnive-core/src/search/hits.rs#L93)）。`Candidate` に `Option<ClaimTimes>` を持たせて使い回せば、時間の条件がある検索では読取りが増えないだけでなく、結果組み立て時の二重読取りも減らせます。
  - 時間の条件がない検索で時間の順位（`valid_from`・`near_time`）を使う場合だけ、Claim の候補すべての境界を新しく読みます。
- `saved_at` / `known_from` は、[candidates.rs:222](../../crates/memnive-core/src/search/candidates.rs#L222) の `Snapshot::candidate()` が発行する `SELECT` に 1 列足すだけで取得でき、追加のクエリは発生しません。
- 字句の再解析は、日本語では IPADIC の分だけ時間がかかります（Memory 40,000 件で約 2.4 秒、[検索構造](../design/search.md#思い出すsearch)）。1 パス解析にまとめることで解析回数はむしろ減りますが、2 語以上の検索での `memory_input` の `COUNT(*)` 費用は [perf.rs](../../crates/memnive-core/examples/perf.rs)（希少語検索を含む）で実測して確認します。
- 伝播で候補が増えると、`SearchOutput::candidates` の数も変わります。

## 7. 合わせ方の変更

新しい順位を足す前に、合わせ方を次のように変えます。

1. **順位の数を可変にします。** `ranks: [Option<usize>; 3]` を、順位の種類を表す enum（`Lexical`, `Semantic`, `Relation`, `Correction`, `Overlap`, `Recency`, `Proximity` 等）で引く固定長配列にします。
2. **重みを付けた RRF にします。** `Σ 重み_c / (60 + 順位_c)`。今の 3 つの重みは 1 にします。Phase 2（RRF 基盤の一般化）の段階では新チャネルは空なので今の順は変わらず、今のテストもそのまま通ります。その後 Phase 3 で評価データにより優位性を確かめた項目（訂正先への伝播・`validity: Period` 時の区間重なり・IDF 重み付き被覆率）は、公開 API に切替えフラグを増やさず **既定オン** で採用します。Phase 4（新しさ・時間近接）は副作用や基準時刻指定があるため、指定したときだけ有効（既定オフ）のままにします。
3. **足す順を今と同じにします。** 今の `fuse` は浮動小数点の結果をそろえるため、順位の小さい順、つまり寄与の大きい順に足しています（[rank.rs:81](../../crates/memnive-core/src/search/rank.rs#L81)）。重みを付けた後も、順位のない値（および重み 0）を除き、寄与 `重み_c / (60 + 順位_c)` の大きい順に足します。小さい順に足すと、重みがすべて 1 でも値が変わります。たとえば順位の組 `{3, 30, 30}` と `{10, 18, 31}` は、大きい順ならどちらも `0.0380952380952381` で同点になり、`tie_key` で並びます。小さい順だと後者が `0.03809523809523809` になって後ろに回ります。`fuse` は最終の候補と入口の両方で使うので（[candidates.rs:162](../../crates/memnive-core/src/search/candidates.rs#L162)、[candidates.rs:207](../../crates/memnive-core/src/search/candidates.rs#L207)）、両方で同じにします。
4. **今の約束を保ちます。** 新しい順位も、確かな候補と未確認の候補のグループごとに付けます。同点の順（`tie_key`）も変えません。
5. **時間の順位では、同じ値に同じ順位を付けます。** 今の字句と意味の順位は、同じ値でも `tie_key` の順に別々の順位を付けます（[rank.rs:29](../../crates/memnive-core/src/search/rank.rs#L29)）。時間の順位で同じ付け方をすると、たとえば `At(t)` で確かな Claim の適用期間の距離はすべて 0 なのに、`tie_key` の新しい順に 1, 2, 3… と順位が付きます。新しさが RRF の点として紛れ込むので、同じ値には同じ順位を付けます（今の関係の順位と同じ付け方です。[rank.rs:50](../../crates/memnive-core/src/search/rank.rs#L50)）。
6. **テスト用の順位内訳と比較切替えは専用 API に分離します。** 評価と調整のためにチャネル別順位・生スコア・合算値を取り出せるようにしますが、`SearchHit`（[search.rs:277](../../crates/memnive-core/src/search.rs#L277)）に `#[cfg(feature = "testing")]` でフィールドを直接足すと、feature の有無で公開構造体のレイアウトや網羅マッチが変わってしまいます。代わりに `#[cfg(feature = "testing")]` の専用メソッド（例: `Core::search_explain`）を設け、`SearchHit` 自体は変更しません。Phase 3 各項目のベースライン比較（オン／オフ切替え）もこの `testing` 側の内部設定で行い、公開 `SearchInput` には不要な切替えフラグを残しません。重みを呼び出し側が渡せるようにするのも、評価で要ると分かってからにします。

Phase 4 で追加するオプトイン指定の形の案です（名前は仮です。Phase 0〜3 の項目は既定オンのため、`SearchRanking` 自体は Phase 4 まで公開 API に足さずに済みます）。`conditions` はハード制約、`ranking` はソフトな順位付けとして直交させます。

```rust
/// Optional temporal ranking preferences beyond the default lexical, semantic,
/// relation, correction and period-overlap ranks (Phase 4).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchRanking {
    /// Rank by recency on this axis, relative to the record time or the validity instant (4.4).
    pub recency: Option<RecencyAxis>,
    /// Softly prefer records close to this instant in UTC Unix milliseconds without filtering (4.5).
    pub near_time: Option<i64>,
}
```

Phase 3 の項目を既定オンにするため、多語検索の字句スコア・訂正済み Claim の候補数・`validity: Period` 指定時の並びは現行から変わります。リリース前の段階で評価データによる優位性を確かめたうえで既定の挙動を更新し、該当する既存テスト（[search/tests.rs:305](../../crates/memnive-core/src/search/tests.rs#L305)・[search/tests.rs:685](../../crates/memnive-core/src/search/tests.rs#L685) 等）も新仕様へ合わせます。

RRF は値の差を捨てます。時間の順位では、1 日前と 1 年前が隣の順位なら同じ差にしかなりません。差を効かせたい順位（新しさ）を Phase 4 で検討する際は、軸を持たない記録を優遇しない非負ブースト形（4.4）を候補にします。

## 8. 差分参照と記録時間の区間

### 8.1 使えるデータ

- 記録した時刻: Claim・Topic・Entity の `known_from`、Memory の `saved_at`。
- 開閉の履歴: 訂正・撤回の判断（`claim_judgment`）、共通プロフィールの所属と名前の `known_from`・`known_to`（[schema.sql:241](../../crates/memnive-core/src/schema.sql#L241)、[schema.sql:275](../../crates/memnive-core/src/schema.sql#L275)、[schema.sql:290](../../crates/memnive-core/src/schema.sql#L290)）。
- ないもの: 消した記録（忘却と作り直しは墓標を残しません）と、Claim・Topic・Entity の記録時間の終わり（終わりは判断で表します）。

### 8.2 案 1: `search` に記録時間の区間の開始を足す

`known_since: Option<i64>` を `SearchInput` に足し、記録時点 `known_since` では見えず `known_at` では見える記録だけを候補にします。区間は `(known_since, 切り詰めた後の known_at]` です。

- **判定対象**: Memory は `saved_at > known_since`、知識（Claim・Topic・Entity）は `known_from > known_since` です。上の端は、今の可視性の規則（`known_from <= known_at`、[knowledge/visibility.rs](../../crates/memnive-core/src/knowledge/visibility.rs)）のままです。`Snapshot::candidate()`（[candidates.rs:222](../../crates/memnive-core/src/search/candidates.rs#L222)）の既存 `SELECT` に `saved_at` / `known_from` を 1 列足して取得します。
- **用途**: G（記録時間の区間参照）と、検索語で探す差分（H の一部）を同時に満たします。
- **条件をかける場所**: `conditions_sql`（[candidates.rs:261](../../crates/memnive-core/src/search/candidates.rs#L261)）は直接の一致にしか使いません。関係をたどって入る Claim は別の経路で入るので（[candidates.rs:172](../../crates/memnive-core/src/search/candidates.rs#L172)）、`conditions_sql` に足すだけでは、区間の後に公開した Topic から区間の前の Claim に届いてしまいます。下限は、結果の候補が共通して通る段階（[candidates.rs:181](../../crates/memnive-core/src/search/candidates.rs#L181) のフィルタ）で必ずかけます（直接走査の SQL で Memory に下限を併用してもよいですが、入口の Topic・Entity にはかけません）。
- **入口にはかけない（推奨）**: 入口の Topic・Entity に下限をかけると、区間の前からある Topic・Entity に新しく追加された Claim に届かなくなります。今の期間（`period`）も入口にかけないため、それにそろえます。
- **境界の場合の仕様**:
  - `known_since < 0`: `Invalid("known_since", OutOfRange)` で拒みます（`known_at` と同じ）。
  - 明示指定された `known_at` に対して `known_since > requested_known_at`: `Invalid("known_since", OutOfRange)` で拒みます。
  - 切り詰めた後の `known_at` に対して `known_since >= clamped_known_at`（例: 前回結果の `known_at` を `known_since` に渡して増分ポーリングしたときに新規書込みがない場合）: エラーにせず空結果（`hits: []`, `candidates: 0`）を返します。
- **区間内の訂正・撤回された古い Claim**: `known_since` には混ぜず、`known_since` は「記録自体が `(known_since, known_at]` で新たに可視になったもの」に純化します。訂正・撤回した側の新しい Claim 自体は `known_from > known_since` で候補に入り、判断の開閉イベントの一覧は案 2（`changes_between`）で扱います。
- 候補を絞れば順位は振り直されるので、採点の式が同じでも、残った記録どうしの順は変わることがあります。

### 8.3 案 2: 差分の一覧の操作

`changes_between`（仮）を足し、2 つの記録時点の間の変化を漏れなく、新しい順に返します。返すものは、新しく見えるようになった記録、開いた・閉じた判断、共通プロフィールの変化です。cursor は `find` と `related` にそろえます。

- 消えた記録は出せません（墓標がないため）。
- 増分エクスポート（[サーバークライアント型の設計案](client-server-temporal-knowledge-graph.md) の Step 1）と重なるので、そちらと一緒に設計します。

### 8.4 勧める順

まず案 1 を実装します。ランキング変更とも独立しており、小さく今の検索の約束を崩しません。案 2 は同期の設計と合わせて決めます。

## 9. 実装の前に決めること

各項目の決定事項・推奨案を整理しました。**評価データ方式（#1）と既定オン方針（#2・#5）は確定済み**で、残る確認点は **#4（Phase 4 の着手時期）** です。

| # | 項目 | 方針・推奨案 | 状態 / 確認したい点 |
| --- | --- | --- | --- |
| 1 | 検索の評価データ | `crates/memnive-core/search-cases/` に確定コーパス・クエリ集（`TestDb`・日英混在・MRR / NDCG@k・ベースライン比較）と、軽量ローカル Embedding モデル（`granite-embedding-107m-multilingual` 等）による事前計算キャッシュ（`vectors.json`、SHA-256 検証付き）を同梱し、既存の `HttpEmbedder`（`/v1/embeddings`）でいつでも再生成・検証できるようにする | **決定（A: 事前計算キャッシュ同梱＋`HttpEmbedder` 再生成）** |
| 2 | 字句の計算と `SearchHit::lexical` | IDF 重み付き被覆率で現行の単純被覆率を置き換え、`SearchHit::lexical` も同じ値に更新する（4.2） | **決定（既定オン）** |
| 3 | 文書数と全体の数の母集団（4.2） | 検索対象横断の共通 IDF、Entity は `Key` 単位、1 パス `index_tokens` で一致語集合を集める（`fts.terms` は読まない）。1 語は省略 | 推奨案（2 語以上の `memory_input` `COUNT(*)` の費用を `perf.rs` で確認後、必要なら `N` の定義を調整） |
| 4 | 新しさの軸と基準（4.4） | Phase 4 に後ろ倒し。RRF 後に効かせる場合は軸なし記録が中立になる非負ブースト形にする | 要確認: Phase 3 までを今回の主目標にし、Phase 4 は評価結果を見てから詰めるか |
| 5 | 既定 | Phase 3 の 3 項目（訂正先への伝播・`validity: Period` 時の区間重なり・IDF 重み付き被覆率）は、評価データで優位性を確かめたうえで **既定オン（公開トグルなし）** で採用する。Phase 4（`recency`・`near_time`）のみオプトイン（`Option` 指定時） | **決定（既定オン）** |
| 6 | 重み | 初期は `core` 内で固定値にし、公開 API を増やさない | 推奨案 |
| 7 | 有効時間を順位に使う指定の形（4.5） | `prefer_validity` フラグではなく、`conditions` と直交な `SearchRanking::near_time: Option<i64>` とする | 推奨案 |
| 8 | 現在有効な情報の検索（方式 B） | `Worker` の読取り入口で構成する（`now` の決定や未抽出 Memory の扱いは利用側ポリシー。[Workerの責務](../design/worker-responsibilities.md) と整合）。`core` は `known_at`・`validity`・`include_changed_claims` と既定オンの訂正伝播を提供 | 推奨案 |
| 9 | 訂正先への伝播の範囲（4.3） | 循環対策（`visited`）付きの多段 BFS で開いている判断を最後までたどり、既存 `Relation` とは別の専用チャネル（`Correction`）で既定オンとして順位付けする | 推奨案（既定オン） |
| 10 | `known_since` を入口にかけるか（8.2） | 入口にはかけない（`period` と揃える）。候補の最終フィルタで `(known_since, known_at]` を適用し、判断開閉の差分は混ぜない | 推奨案 |

## 10. 進め方

ランキング変更と独立した機能から切り離し、1 項目ずつ評価データと `examples/perf.rs` で効果・費用を確認しながら進めます。

1. **Phase 0: `known_since`（独立切り出し可）**
   - `Snapshot::candidate()` に `saved_at` / `known_from` を 1 列足し、`(known_since, known_at]` フィルタと境界仕様（8.2）を実装します。RRF にも評価データにも依存しません。
2. **Phase 1: 測れるようにする（評価ハーネス＋`search_explain`）**
   - `crates/memnive-core/search-cases/` に確定的な評価データ（`corpus.json`・`queries.json`・`vectors.json`。日英混在で IDF ケース、訂正・撤回チェーン、`Overlap` / `Covers`、副作用チェック用の普遍的事実、バイテンポラル、`known_since` を網羅）と、MRR・NDCG@k・ペア順序・ベースライン差分を出力し `HttpEmbedder` で `vectors.json` を再生成・検証できる評価ランナー（`examples/search_eval.rs`）を作ります（作成済み。使い方は [検索ランキングの評価データと使い方](../evaluation/search-tests.md)）。
   - `#[cfg(feature = "testing")]` に専用メソッド `search_explain`（評価用の内部オン／オフ切替え設定付き）を足し、`SearchHit` や公開 `SearchInput` を汚さずにチャネル別順位・生スコア・合算値とベースライン比較を取り出せるようにします。
3. **Phase 2: 合わせ方を変える（可変チャネル RRF＋`ClaimTimes` キャッシュ）**
   - 可変チャネル化・重み付き RRF（寄与の大きい順の加算）・同値同順位の共通ヘルパを実装します（7）。
   - `Candidate` に `Option<ClaimTimes>` を持たせ、条件判定と結果組み立ての二重読取りを解消します。
   - この段階では既定の並びは一切変わりません。
4. **Phase 3: 小さく効く順位から順に足して評価し、既定オンで組み込む**
   - **訂正先への伝播**: 多段 BFS＋専用チャネル `Correction`。評価データで「訂正・撤回した Claim が上位に来る問い」を確認したうえで既定オンにし、該当する既存テスト（[search/tests.rs:685](../../crates/memnive-core/src/search/tests.rs#L685)・[search/tests.rs:692](../../crates/memnive-core/src/search/tests.rs#L692) 等）を更新します。
   - **区間重なり**: `validity: Period` 指定時に自動で有効にし、`Overlap` は `(被覆率, 密着度)`、`Covers` は密着度で順位付けします。評価データで「期間一致の Claim が上に上がる問い」を確認します。
   - **IDF 重み付き被覆率**: 1 パス解析＋メモリ上 2 パス採点・横断共通 IDF・1 語省略。評価データで「希少語一致が汎用語一致に勝つ問い」を確認し、`examples/perf.rs` で 2 語以上の希少語検索を含む `COUNT(*)` 費用を実測したうえで既定の字句採点を置き換えます（[search/tests.rs:305](../../crates/memnive-core/src/search/tests.rs#L305) 等の期待値を更新）。
5. **Phase 4: 時間の順位（新しさ・`near_time`、オプトイン）**
   - Phase 3 までの評価結果を見たうえで、必要な軸・非負ブースト形またはウィンドウ付き順位・`near_time` を、`SearchRanking` で指定したときだけ使える形で足します。

見送るもの: FTS5 の `bm25()`、多段の一般グラフ・PageRank。

## 11. テスト

- Phase 2（RRF 基盤のみ）および Phase 4 のオプトイン指定を切ったとき、既存の並べ方のテストがそのまま通ること。Phase 3 の既定オン採用時は、IDF・訂正伝播・区間重なりによる期待値の変化を該当テストへ反映し、`testing` のベースライン比較で意図しない回帰がないこと。
- 重みを付けた RRF で、順位の組 `{3, 30, 30}` と `{10, 18, 31}` のように今は同点になる組が、今と同じ順で並ぶこと（7 の 3）。
- 新しい順位（IDF・時間の順位）の値が、記録時点を固定すると変わらないこと。記録時点は、結果が返した切り詰めた後の `known_at` を指定し直します（未来の時刻を渡すと、書込みの後に切り詰めの結果が進むためです）。IDF は、次の 2 つでそれぞれ変わらないことを確かめます。
  - 読取り Scope の外の Scope への書込み
  - その記録時点より後の公開
- IDF が `include_unknown` の切替えで変わらず、確かな候補の順も変わらないこと。1 語クエリでは既存と一致し、複数行から返る Entity も `Key` 単位で 1 文書として数えられること。
- Vector が後から届いたときと、忘却で記録が消えたときは、今の仕様どおり意味の順位や候補が変わること（記録時点で固定できないことを確かめるテストです）。
- 距離や重なりが決まらない Claim と、有効時間を持たない Topic・Entity には、時間の順位が付かないこと。片方の境界だけで距離が決まる場合（4.5）は順位が付くこと。
- 時間の順位で、同じ値の候補に同じ順位が付くこと（7 の 5）。`Overlap` で期間一致 `[a, b)` が無期限 `[Unbounded, Unbounded)` より上に並び、`i64` の極端な境界値でもオーバーフローしないこと。
- RRF 後の新しさブーストを使う場合、その軸を持たない記録が中立（寄与 0）になり、時刻を持つ古い記録を不当に上回らないこと。
- 確かな候補と未確認の候補で、順位を別々に付けること。
- 同じ値の候補が、今と同じ同点の順で並ぶこと。
- 訂正先への伝播で、次のすべてを満たすこと。
  - 訂正・撤回した Claim が条件を通ったときだけ候補に入り、`candidates` の数に入ること。
  - A ← B ← C の多段連鎖で、`include_changed_claims: false` でも C に届くこと。
  - A ↔ B のような循環判断があっても無限ループせず終了すること。
  - 判断が閉じた記録時点では伝播せず、向きが逆（訂正した側から訂正された側）には伝播しないこと。
  - 既存の Topic・Entity 由来の `Relation` 順位に影響しないこと。
- `known_since` の区間が、開始を含まず（`known_since` で見えたものは入らない）、`known_at` で見えるものだけを返すこと。入口の Topic・Entity には下限がかからず、関係をたどって入る Claim には下限がかかること。切り詰め後の `known_since >= clamped_known_at` は空結果を返し、`known_since < 0` と明示の `known_since > requested_known_at` は `Invalid` で拒むこと。
- `examples/perf.rs` で、Memory 8,000 件と 40,000 件の時間（2 語以上の希少語検索での `COUNT(*)` を含む）が大きく延びないこと。

## 12. 採らなかった案

| 案 | 採らなかった理由 |
| --- | --- |
| FTS5 の `bm25()` を字句の順位にする | 語の頻度が常に 1 で、統計が全 Scope と全種類を混ぜて数えるため、記録時点を固定しても順位が変わります（4.2） |
| 新しさをすべての検索の既定にする | 古くても今当てはまる事実を下げます。少しだけ一致した新しい記録が上に来ます（4.4） |
| 減衰の形（半減期）を RRF の順位で表す | 順位にすると減衰の形が消えます。半減期を効かせるなら RRF の後に適用します（4.4） |
| RRF の後に `2^(-経過/半減期)` をペナルティとして掛ける | その軸を持たない記録（Memory・Topic・Entity 等）が `× 1.0` のまま優遇され、時刻を持つ記録より上に来ます。非負のブースト形にします（4.4） |
| `SearchRanking::prefer_validity: bool` で `SearchConditions::validity` の意味を上書きする | ハード制約とソフト優先度が絡み合い、`validity: None`・`Covers`・`include_unknown: false` との組み合わせが複雑になります。`near_time` として直交させます（4.5・7） |
| `SearchHit` に `#[cfg(feature = "testing")]` フィールドを直接追加する | Cargo の feature 有無で公開構造体のレイアウトや網羅マッチが変わります。専用の `search_explain` メソッドに分離します（7） |
| Phase 3 の順位（IDF・訂正伝播・区間重なり）に公開 API のオン／オフ切替えを持たせる | リリース前であり、評価で優位性が確認できた改善は既定オンにする方が公開 API を簡潔に保てます。評価時のベースライン比較は `testing` 側の内部設定で行います（7・9） |
| 訂正先への伝播を既存 `Relation` チャネルに混ぜる | Vector を持たない Topic と Claim の入口比較が歪み、訂正のない検索の既存順位にも影響し得ます。専用チャネルに分離します（4.3） |
| 多段グラフ・PageRank | 今の 1 歩の関係と共通プロフィールで足りないと評価で分かってから考えます。[判断の前提](../design/over-engineering.md#判断の前提共通の線引き)の「実測に基づく最適化」に合わせます |

## 13. 後からの変更

### 2026-11-25: Phase 4（オプトイン `SearchRanking`：`recency`・`near_time`）を実装・検証しました

Phase 4（`SearchInput::ranking: SearchRanking { recency: Option<RecencyAxis>, near_time: Option<i64> }`）を実装し、評価クエリも `time-03-near-jan`・`time-04-valid-from`・`time-05-expiry` を加えて 40 問へ拡充したうえで、`time-02` を含む全 Phase 4 ケースを有効化・検証しました。

実装時の確定仕様は次の 4 点です。

1. **7 チャネル可変・重み付き RRF（`Recency`・`Proximity` の重みは `0.5`）**: 既存の既定 5 チャネル（`Lexical`・`Semantic`・`Relation`・`Correction`・`Overlap`）の重み `1.0` に対し、オプトインの `Recency`・`Proximity` は重み `0.5` としました。これにより一致の関連性を主役に保ちつつ、同じ関連度帯や同点帯で新しさ・時間近接が効果的に順位を分け、基準時刻外・軸のない記録（`Unbounded` の `valid_from`、`Unknown`、逆順、Topic/Entity）は順位なし（寄与 0 で中立）として優遇を防いでいます（加算は従来どおり寄与の大きい順、`SearchRanking::default()` 時は未動作で既存順位は不変です）。
2. **`RecencyAxis` 4 軸と基準時刻**: `At`（`validity: At(t)` 時は `t`、それ以外は `known_at`）、`Recorded`（常に `known_at` 基準の `saved_at` / `known_from`）、`ValidFrom`（解決済み `valid_from`、基準時刻は `At(t)` なら `t`、`Period` なら `to.saturating_sub(1)`、`None` なら `known_at`）、`Expiry`（開始前と分かる場合は順位なし。終了が将来か無期限なら経過 0、終了済みは半開区間 `[start, end)` の最終有効 ms `end - 1` 基準で `(ref_time - end + 1)` ms）を定義しました。
3. **`near_time` の離散ミリ秒距離と `occurred` 副順位・フォールバック**: 半開区間 `[start, end)` は包含が `0`、`target < start` が `start - target`、`target >= end` が `target - end + 1`（片側 `Unknown` でも範囲外確定なら算出、逆順・判定不能は順位なし）とし、Memory は `|at - target|`（距離 0 は `occurred_distance = Some(0)`）、Claim は `min(valid_dist, occurred_dist)` に加え距離 0 時の第 2 キーとして `occurred_dist` を使うことで、`At(t)` 下での Claim 同士の差異化および `Unknown` 適用期間へのフォールバックを両立しました（Topic・Entity は順位なし、`u128`/`i128` 演算で `i64::MIN`/`MAX` も安全です）。
4. **評価結果（`search_eval --compare-baseline`）**: 全 40 問（待機 `Pend = 0`）で、合格数は `23/40 → 38/40`、MRR は `0.717 → 0.908 (+0.191)`、NDCG@5 は `0.658 → 0.902 (+0.244)`、Pairs は `18/34 → 34/34`、`phase4` は `2/5 → 5/5`（NDCG@5 `0.719 → 0.921`, Pairs `4/10 → 10/10`）となりました。未達の 2 件は既知の `firstHit`（`corr-07-hybrid-now`・`hyb-03` でいずれも 2 位）です。

### 2026-11-25: Phase 0〜3 を実装・検証し、確定仕様を反映しました

Phase 0（`known_since`）、Phase 1（`search_explain`・`--compare-baseline`）、Phase 2（5 チャネル可変 RRF・`ClaimTimes` キャッシュ）、Phase 3（訂正・撤回先への伝播・`validity: Period` 区間重なり・IDF 重み付き被覆率）を既定オンで実装し、Phase 4（`recency`・`near_time`）は評価結果を踏まえた別タスクとして切り分けました。

実装時の確認で確定した詳細仕様は次の 4 点です。

1. **IDF の母集団 `N` を一致済み固有 `Key` 数 `N_matched` に確定しました**: 全可視件数 `N_total` の `COUNT(*)` を使うと `ln((N+1)/(df+1))+1` で `idf-02`・`idf-04` の汎用語 2 語の和が希少語 1 語を上回り、40,000 件規模での全件走査遅延リスクも生じるため、検索対象横断で字句一致した固有 `Key` 数 `N_matched` による `ln((N_matched + 1) / (df + 1)) + 1` を採用しました。これにより `COUNT(*)` なしで `idf-01`〜`08` がすべて成立し、`examples/perf.rs`（8,000 件・1024 次元）でも希少語 2 語検索 `0.388 ms`、共通語検索 `67.401 ms` で動作しました。
2. **`direct_ranks` の同点順位を競技順位（`1, 1, 1, 1, 1, 6`）に変更しました**: 現行の別順位付け（`tie_key` 順に `1, 2, 3...`）では `ovl-01` 等で字句が同点の 5 件に別順位が付き、全チャネル重み `1.0` のままでは区間重なりが逆転できません。`direct_ranks` で同点スコアに競技順位を付ける形に統一し、関連テスト（[search/tests.rs](../../crates/memnive-core/src/search/tests.rs)）を更新しました（`SearchEvalOptions::baseline()` は比較のため旧非同点順位を保持）。
3. **`since-03` クエリの語を調整しました**: `since-03` の旧クエリ `"既存保持方針 棚卸し"` は IPADIC で `"保持"` を含み、`c_ret_v1` に直接一致して `t2` の訂正先 `c_ret_v2` へ伝播してしまうため、「新 Topic 経由で旧 Claim が返らない」の意図に沿って `"既存 棚卸し"` に改めました（`useVector: false` のため `vectors.json` の変更不要）。
4. **評価結果（`search_eval --compare-baseline`）**: 実行 36 問の合格数は `22/36 → 34/36`、MRR は `0.699 → 0.912`、NDCG@5 は `0.659 → 0.902`、Pairs は `15/25 → 25/25` でした。`corr-07-hybrid-now` と `hyb-03` は期待する Claim が 2 位で、1 位条件は未達です。`phase4` の `time-02` は待機中です。

### 2026-11-25: 評価データの方式（事前計算キャッシュ同梱＋`HttpEmbedder` 再生成）を反映しました

9 章 #1 を確定し、`crates/memnive-core/search-cases/` に確定コーパス・クエリ集と軽量ローカル Embedding モデルによる事前計算キャッシュ（`vectors.json`、SHA-256 検証付き）を同梱する構成と、既存の `HttpEmbedder`（`/v1/embeddings`）で再生成・検証する `examples/search_eval.rs` の方針を 9 章・10 章に反映しました。

### 2026-11-25: Phase 3 の既定オン方針を反映しました

Phase 3 の 3 項目（訂正先への伝播・`validity: Period` 時の区間重なり・IDF 重み付き被覆率）を、評価で優位性を確かめたうえで既定オンとする方針に合わせ、公開 API とテスト方針を整理しました。

- 4.2・4.3・7・9・10・11・12 を更新し、Phase 3 の 3 項目は公開 API にオン／オフ切替えを持たせず既定オンで採用する形にしました（評価時のベースライン比較は `#[cfg(feature = "testing")]` 側の内部設定で行います）。
- これにより `SearchRanking` は Phase 4 のオプトイン項目（`recency`・`near_time`）だけに絞り、Phase 0〜3 の間は公開 API を増やさずに進めます。
- 既定オン化で期待値が変わる既存テスト（[search/tests.rs:305](../../crates/memnive-core/src/search/tests.rs#L305)・[search/tests.rs:685](../../crates/memnive-core/src/search/tests.rs#L685)・[search/tests.rs:692](../../crates/memnive-core/src/search/tests.rs#L692) 等）を新仕様へ更新する方針を明記しました。

### 2026-11-25: 実装方針の検討を反映しました

現行コードとの突き合わせで見つかった設計上の落とし穴と、9 章の推奨案・フェーズ構成を反映しました。

| 観点 | 反映したこと |
| --- | --- |
| テスト用の順位出力（7） | `SearchHit` への `#[cfg(feature = "testing")]` フィールド追加を避け、専用メソッド（`search_explain`）に分離しました |
| IDF の計算手順と性能（4.2・6・11） | 1 パス `index_tokens` 解析＋メモリ上 2 パス採点、検索対象横断の共通 IDF、1 語クエリの省略、`memory_input` の `COUNT(*)` 性能リスク（`perf.rs` で希少語検索を要実測）、`SearchHit::lexical` の一貫性を整理しました |
| 訂正先への伝播（4.3・11） | `claim_judgment` の循環対策（`visited` 付き多段 BFS）と、既存 `Relation` に混ぜない専用チャネル（`Correction`）分離を明記しました |
| 時間近接と条件の直交化（4.5・7・12） | `prefer_validity: bool` で `SearchConditions::validity` を上書きする案を見送り、直交な `near_time: Option<i64>` に改めました |
| 新しさの減衰式（4.4・12） | ペナルティ乗算では軸を持たない記録が `× 1.0` で優遇される点を明記し、非負ブースト形に改めました |
| 区間重なりの細部（4.6・11） | `Overlap` を `(被覆率, 密着度)` の 2 段比較（`i128` 差分）にし、`occurred_period` の `Matching` 側での長いイベント優遇リスクを分けました |
| `known_since` の詳細（8.2・10・11） | `Snapshot::candidate()` への 1 列追加、入口にはかけない方針、`known_since >= clamped_known_at` は空結果（負値・明示逆転のみ `Invalid`）、判断開閉は混ぜない仕様、および Phase 0 としての独立切り出しを明記しました |
| 9 章・10 章の整理 | 9 章の 10 項目すべてに推奨案と残る確認点を表で整理し、10 章を Phase 0〜4 に再構成しました |

### 2026-11-25: Codex の敵対的レビューを反映しました

指摘 10 件は、どれもコードと照らして正しいと確かめたので、すべて反映しました。反映しなかった指摘はありません。

| 指摘 | 直したこと |
| --- | --- |
| 字句の候補から数える文書数の範囲が違う（重大） | 4.2 に、FTS5 が返す行の範囲と、Memory と知識で条件をかける段階の違いを書きました。Entity の重複と、一致した語の集合が要ることも足しました |
| 訂正先への伝播は `relation_ranks` に足すだけでは候補に入らない（重大） | 4.3 に、入口の段階で扱うこと、判断の向き、たどった先の条件、1 歩で届かない場合を書きました |
| 重みを付けると、足す順で同点が崩れる（重大） | 7 に、寄与の大きい順（今と同じ順）に足すことと、崩れる例を書きました |
| IDF の母集団によっては、未確認の扱いの約束が崩れる | 4.2 と 9 に、FTS5 が返す行で数える案と、種類をまたいだ比較の注意を書きました |
| `known_since` の区間の向きと、関係をたどる経路 | 3 の G を `(t1, t2]` に直し、8.2 に条件をかける段階と境界の場合を書きました |
| `At(t)` の下で距離が付く場合の説明が広すぎる | 4.5 を、確かな Claim は 0、未確認の Claim は決まらない、効くのは Memory と発生時刻、に直しました |
| 時間の順位で同じ値に別々の順位を付けると、新しさが紛れ込む | 7 に、同じ値には同じ順位を付けることを足しました |
| 記録時点を固定すれば値が変わらない、というテスト条件が今の仕様と合わない | 11 を、新しい順位に限り、切り詰めた後の `known_at` で確かめる形に直しました |
| 評価で確かめてから採用するのは IDF だけではない | 6 と 10 に、訂正先への伝播と区間重なりも評価してから採用すると書きました |
| Claim の時刻と `claim_time` の読取りの記述、行番号のずれ | 4.4 と 6 を直し、リンクを定義の行に張り直しました |
