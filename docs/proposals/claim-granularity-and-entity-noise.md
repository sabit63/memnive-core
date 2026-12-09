# Claim 抽出の粒度調整と Entity ノイズ抑止の修正・検証方針

- **作成日**: 2026-12-09
- **最終更新**: 2026-12-10（Step 1〜4 の実測の結果と確定した改訂を §9 に追加）
- **ステータス**: 路線 1 で実装・評価済み、開発者の判断で採用（`plan.txt`・`contents.txt` を改訂、案 A 採用、リリース前）
- **関連文書**:
  - [アーキテクチャとデータモデル](../design/architecture.md)
  - [知識グラフ構築パイプラインとAPI部品](../design/knowledge-pipeline.md)
  - [検索・読取り設計](../design/search.md)
  - [LLM 評価とモデル設定](../evaluation/llm-evaluation.md)
  - [プロンプトのテスト項目一覧](../evaluation/prompt-tests.md)
  - [検索・Embedding 評価ガイド](../evaluation/search-and-embedding.md)
  - [過剰実装と判断した指摘一覧](../decisions/over-engineering.md)

## 目次

- [1. 背景と実データでの現象](#1-背景と実データでの現象)
- [2. 原因分析](#2-原因分析)
- [3. 設計原則と方針決定](#3-設計原則と方針決定)
  - [3.1 この形態の時系列知識グラフでの基本原理](#31-この形態の時系列知識グラフでの基本原理)
  - [3.2 選択肢ごとの費用対効果](#32-選択肢ごとの費用対効果)
  - [3.3 合意した方針と実測ゲート](#33-合意した方針と実測ゲート)
  - [3.4 維持すべき分離と抑止すべき過剰分割](#34-維持すべき分離と抑止すべき過剰分割)
  - [3.5 実データ 3 件での期待粒度の目安](#35-実データ-3-件での期待粒度の目安)
- [4. 修正方針](#4-修正方針)
  - [4.1 `plan.txt` の改訂方針](#41-plantxt-の改訂方針)
  - [4.2 `contents.txt` の改訂方針（実測ゲート付き）](#42-contentstxt-の改訂方針実測ゲート付き)
  - [4.3 評価ケースと機械検査の追加方針](#43-評価ケースと機械検査の追加方針)
  - [4.4 プロンプト変更に伴う移行と影響範囲](#44-プロンプト変更に伴う移行と影響範囲)
- [5. 検証方針](#5-検証方針)
  - [5.1 対象モデルと検証の段階](#51-対象モデルと検証の段階)
  - [5.2 合格基準とゲート条件](#52-合格基準とゲート条件)
  - [5.3 実行手順の例](#53-実行手順の例)
- [6. 進め方](#6-進め方)
- [7. 実測で決める項目](#7-実測で決める項目)
- [8. 採らなかった案](#8-採らなかった案)
- [9. 実測の結果](#9-実測の結果)

---

## 1. 背景と実データでの現象

2026-12-09 時点の実運用データ（`memnive` スコープの明示保存 Memory 全 23 件・計 31 箇条書き・7,015 文字のうち、抽出済みの 2026-12-08 保存分 3 件・計 5 箇条書き・1,073 文字）を確認したところ、生成された知識グラフが過剰に細分化され、本文文字数も大きく膨張していました。

| 元の Memory（2026-12-08 保存） | 箇条書き数 | 原文文字数 | 生成 Claim 数 | Claim 合計文字数 | 文字数倍率 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1. リモート Worker 中継案の比較方針 | 1 | 268 | 6 | 978 | 約 3.6 倍 |
| 2. `memnive-protocol` Phase 0 実施決定 | 1 | 227 | 5 | 782 | 約 3.4 倍 |
| 3. Graphiti 比較メモの採否・教訓（3 項目） | 3 | 578 | 18 | 1,198 | 約 2.1 倍 |
| **合計** | **5** | **1,073** | **29** | **2,958** | **約 2.8 倍** |

あわせて Topic **9 件**、Entity **45 件** が生成されており、次の 4 パターンが観測されています。

1. **「全部入り Claim」と「要素バラ売り Claim」の二重出力**
   - 例（Memory 3 の候補リンク非目標、1 箇条書き・171 文字）：理由 4 点をすべて含む Claim（165 文字）が出ているにもかかわらず、同じ箇条書き内の経緯・根拠数値（「claim 段階として作った」「issue 17 で外した」「855 組の 96% は無関係」「33 組は時系列と位置付けで表せる」「5,000 件に対し 52,000 組」）がさらに 5 件の独立 Claim として重複出力された。
   - 例（Memory 2 の Phase 0 決定、1 箇条書き・227 文字）：「蒸し返さない」「中身の議論から始める」の 2 件が同一の前段（約 170 文字）を重複して持ちつつ、さらにその前段（「開発者が決めた」「Claude が案を出した」「採られなかった」）が 3 件バラ売りされた。
2. **付随する状態・推測・記載有無を述語ごとに独立 Claim 化し、長い前提文を毎回複製**
   - 例（Memory 1、268 文字・2 文）：「案を出した」「比較案として出す」「結合が少ないという推測」「メモに別案がある」「開発者の同意がまだ無い」「メモにも書いていない」の 6 件に分割され、100 字超の前提句が毎回複製された結果、原文の約 3.6 倍（978 文字）になった。
3. **同一判断・同一理由の列挙を 1 項目 1 Claim に展開**
   - 例（Memory 3 の採否一覧、211 文字）：同じ理由（「困った実例がないため」）で見送った 6 項目が 6 Claim、同じ条件（「実際の必要が出るまで着手しない」）の 2 項目が 2 Claim、対象 2 件のまとめが 1 Claim の計 9 Claim に展開された。
4. **細分化された Claim に連鎖した Entity の断片化**
   - 3 件の Memory から 45 Entity が生成され、`候補約52,000組`、`「訂正」とされた33組`、`候補855組`、`食い違っていた6か所`、`候補リンクを非目標にした判断`、`候補リンクの仕組みを外したこと` のように、数値・件数や命題そのものの名詞句まで Entity 化された。

### 全 23 件（31 箇条書き・7,015 文字）の構造分布と現状維持時の影響

未抽出の 2026-12-09 分 20 件（26 箇条書き・5,942 文字）を含む全 31 箇条書きの構造を数えた結果は次のとおりです。

| パターン | 31 箇条書き中の該当数 | 割合 | 備考 |
| --- | ---: | ---: | --- |
| 「決定／教訓＋理由・数値・退けた案」型 | 28〜29 件 | 約 90% | 重複出力・理由バラ売りが直撃する主因 |
| 「状態の留保（未定・未同意・未決・着手保留・推測）」を含む | 6 件 | 約 19% | うち 2 件は後続発言で実際に状態遷移（未同意→採用、未決→決定） |
| 「同一理由・同一 `position` の列挙」を含む | 4 件 | 約 13% | 項目数ベースで 10〜14 Claim 分の差 |

- **現状維持での外挿**: 抽出済み 3 件のペース（平均 5.8 Claim・9 Entity / 箇条書き）のまま全 23 件を処理すると、**約 150〜180 Claim（約 1.8〜2.0 万字）・約 200〜250 Entity** に膨張する見込みです。
- **検索結果の枠圧迫**: `search` は既定で知識代表済みの原文を除外して Claim を返す（[検索・読取り設計](../design/search.md#候補の集め方)）。1 つの決定が 5〜9 件・約 800〜1,000 字に割れると、`core` の `search` の件数枠（`limit` 1〜100）および呼び出し側（Worker・MCP）の応答文字予算（既定 6,000 字）が 3〜5 話題だけで埋まります。
- **下流コストの増加**: 細分化された Claim とノイズ Entity のすべてに Vector 計算・格納（Entity は名前・説明で最大 2 本）、および `entity` 段階の候補組・同一性判断が回ります。

---

## 2. 原因分析

現行の [plan.txt](../../crates/memnive-core/src/llm/prompts/plan.txt)・[contents.txt](../../crates/memnive-core/src/llm/prompts/contents.txt) および評価設計を確認した結果、原因は次の 4 点の構造的な組み合わせにあります。

1. **「取りこぼし防止」へ片寄り、重複出力・過剰分割を抑える指示と評価がない**
   - [plan.txt:7-13](../../crates/memnive-core/src/llm/prompts/plan.txt#L7-L13) と [L35](../../crates/memnive-core/src/llm/prompts/plan.txt#L35) は、独立した主張の網羅と分離を強く要求する一方、同一発言内で別 Claim に含まれる要素を重複出力しない規則がない。
   - [LLM 評価とモデル設定](../evaluation/llm-evaluation.md#判定の決まり) の機械検査でも、`plan` の期待 Claim は二部マッチングで別々の応答 Claim に割り当て、「余分な応答の Claim 自体は不合格にしない」仕様（[prompt_eval.rs:153-216](../../crates/memnive-core/src/llm/tests/prompt_eval.rs#L153-L216)）になっている。
2. **「1 Claim に条件・制約をまとめよ」と、状態報告の独立化・`position` 規則が組み合わさって二重出力を誘発している**
   - [plan.txt:9](../../crates/memnive-core/src/llm/prompts/plan.txt#L9)・[L29](../../crates/memnive-core/src/llm/prompts/plan.txt#L29)・[L35](../../crates/memnive-core/src/llm/prompts/plan.txt#L35) は、1 つの行為の条件・制約・例外を 1 Claim にまとめるよう求める。
   - 一方で [plan.txt:43](../../crates/memnive-core/src/llm/prompts/plan.txt#L43) は独立した認可と実施状態の分離を、[L45-L47](../../crates/memnive-core/src/llm/prompts/plan.txt#L45-L47) は未承認・否定・却下の `asserted` や不確かな命題の `unconfirmed`、`proposed`/`planned`/`performed` の厳密な判定規則を定めている。
   - 明示保存（`memory_write remember`）のように「決定＋理由（過去の実施や数値）＋退けた案（提案）＋状態・推測」が 1 箇条書きに凝縮された入力では、モデルが安全策として **全部入りの主 Claim と、各要素を切り出した小 Claim の両方を重複出力する** 挙動に陥っている。
3. **対象識別のフル複製規則（[plan.txt:19-25](../../crates/memnive-core/src/llm/prompts/plan.txt#L19-L25)）が分割数と掛け算になっている**
   - とくに [plan.txt:25](../../crates/memnive-core/src/llm/prompts/plan.txt#L25) の `Give that fully identified action as the subject of the status report` は、単体で読める Claim を保証する要であり、`plan-01`・`plan-03` のレビュー観点で必須とされている。
   - したがって、**正当に分離した Claim での前提複製自体は設計上残る**。一方で、不要な分割が増えるほど長い前提句が何重にも複製され、文字数が 3 倍超に膨らむ。
4. **`plan` の細分化が `contents` の Entity 断片化を連鎖的に引き起こしている**
   - [contents.txt:5](../../crates/memnive-core/src/llm/prompts/contents.txt#L5) は原文を受け取らず、確定済みの Claim のみを入力にする。
   - `plan` が数値や経緯（「候補 855 組の 96% は無関係だった」等）を独立 Claim にすると、`contents` は [contents.txt:23-27](../../crates/memnive-core/src/llm/prompts/contents.txt#L23-L27) に従ってその主語をそのまま Entity に拾う。また、`contents.txt:27` には `Do not turn every verb into an individual event` の歯止めがあるものの、単なる数量・集計値や Claim 命題そのものの名詞化を抑える記述が弱い。

---

## 3. 設計原則と方針決定

### 3.1 この形態の時系列知識グラフでの基本原理

`memnive-core` は一般のトリプル型 KG と異なり、**自然文の Claim**・**Claim 間エッジなし（`Topic → Claim` / `Entity → Claim` / `Claim → Memory` のみ）**・**1 Claim = 1 組の時間軸と `position`**・**1 Claim 複数 Entity（`targetClaimIds`）**・**不変追記型**という形態をとります（[アーキテクチャとデータモデル](../design/architecture.md#entityclaimtopicの関係)）。

この構造から導かれる適切な粒度の基本原理は次のとおりです。

- **Claim の単位**: 「独立した時間軸・位置付け・ライフサイクルを持ち、単体で読めて判断材料になる 1 つの事実・決定・規則」。
  - `validTime` / `occurredTime`・独立に状態遷移する `position`・独立した施策や案件・別の発言（別 Memory）は**分ける**（これ以上まとめると時系列フィルタ・状態遷移・忘却範囲が壊れる）。
  - 同一発言内で主命題に従属する理由・根拠数値・背景経緯・却下案や表裏一体の指示は**まとめる**（Claim 間エッジがないため割ると因果が切れ、前提コピーで文字数が膨張する）。
  - 生の会話ログで別発言として順に起きた「提案 → 却下 → 決定」は別 Memory の規則で自然に時系列分離され、明示保存メモの 1 発言に凝縮された決定（理由＋却下案込み）は 1 Claim に保たれるため、同じ 1 本の原理で両方を扱える。
- **Entity の単位**: 「将来の別の会話でも共通プロフィールで再結合され得る、持続的なハブ（人・組織・システム・機能・文書・固有イベント・概念）」。一回限りの数量や命題そのものの名詞化はハブにならない。

### 3.2 選択肢ごとの費用対効果

評価 API の実費自体は小さく（[LLM 評価とモデル設定](../evaluation/llm-evaluation.md#段階ごとのモデル設定の決定経緯) の実績：Haiku `plan` `xhigh` 全 33 件×1 回 ≈ $0.104、`contents` `medium` 全 23 件×5 回 ≈ $0.102、Step 1〜3 全体でも両モデル合計 $1〜$3 程度）、**主なコストは既存テスト改訂・プロンプト調整・全文レビュー工数・長文まとめすぎ等の回帰リスク、および `plan.txt` の空き容量制約（4.1 節）**です。

| 選択肢 | 効く範囲（31 箇条書き中） | 効果（Claim・下流コスト・検索品質） | 初期費用・実装量・リスク | 費用対効果・判断 |
| --- | --- | --- | --- | --- |
| **0. 現状維持** | — | 全 23 件で約 150〜180 Claim・200〜250 Entity へ膨張。検索枠圧迫と下流コスト増が継続 | 初期費用 0 | 低い → **不採用** |
| **1. 重複出力＋理由・数値・却下案のバラ売り抑止**（路線 1 の核） | **約 90%（28〜29 件）** | 抽出済み 3 件：29 → **13〜15 件**（約 50% 減）。全 23 件外挿：**約 55〜75 件**（約 1/2.5〜1/3）。断片 Claim 由来の数値 Entity ノイズも過半数が自然消滅。`未決→決定` 等の状態遷移は 100% 維持 | `plan.txt` 数文差し替え（純増 ≤200 B）＋ `maxContaining`（Rust 約 50〜80 行）＋新ケース。**既存 `plan-01`〜`31` の期待値改訂 0 件** | **最高 → 採用** |
| **2. 状態の留保（未同意・未定・推測）まで 1 Claim 化**（路線 2：選択肢 1 への上乗せ） | **約 19%（6 件）** | 選択肢 1 からの追加削減は 3 件で 1〜4 Claim、全 23 件でも約 6〜10 Claim のみ | **既存テスト 4 項目（`plan-01`/`03`/`06`/`12`）と `plan.txt:43,45` の改訂が必要**。実データで起きている `未同意→採用`・`未決→決定` の `position` 遷移表現を失う | **低い → 見送り**（8 節） |
| **3. 同一理由・同一 `position` の列挙を 1 Claim 化**（案 A：選択肢 1 への上乗せ） | **約 13%（4 件）** | 抽出済み 3 件でさらに 6 Claim 減（13〜15 → **7〜10 件**、計 65〜75% 減）、全 23 件で 10〜14 Claim 減。比較メモの一括見送りが 1 ヒットに収まる | 追加実装は小（`plan.txt` 1 文＋`plan-34/grouped,split`）。ただし `gpt-6-luna` が既に弱い `plan-28` のまとめすぎを悪化させるリスクと、Claim Embedding の軽い希釈リスク | **中〜高 → Step 2 の実測ゲートで採否決定** |
| **4. `contents.txt` の数値・名詞化 Entity 抑止** | 現状 45 Entity 中のノイズ約 8〜12 件（20〜25%） | 選択肢 1 の後に残る数値・判断名詞句 Entity を削り、Entity Vector（2 本/件）と `entity` 判定ノイズをさらに低減 | `contents.txt` 追記（サイズ余裕あり）＋ `contents-18`＋全件回帰。識別子番号（`北星K2`、`issue 17`、`Phase 0` 等）を落とすリスクを `contents-04/05/06/16` で要検証 | **実測待ち → Step 1 のベースラインゲートで要否決定** |

### 3.3 合意した方針と実測ゲート

費用対効果の比較に基づき、次の方針で進めます。

1. **路線 1（選択肢 1）を採用し、路線 2（選択肢 2）は採らない**
   - `plan-01`・`plan-03`・`plan-06`・`plan-12` および [plan.txt:43-45](../../crates/memnive-core/src/llm/prompts/plan.txt#L43-L45) が定める「独立して状態遷移し得る状態の留保（未定・未同意・未実施・不確かな推測）の分離」は維持する。
   - 決定事実（`asserted`）とそこから導く今後の行動方針（`planned`）が 1 文に同居するときは、[plan.txt:47](../../crates/memnive-core/src/llm/prompts/plan.txt#L47) との緊張を避けて 1 件／2 件の揺れ自体は許容し、同じ前提を複製したバラ売り（例：「蒸し返さない」と「中身の議論から始める」の 2 分割や前提 3 点の再掲）だけを禁止する。
   - 理由として引用された過去の出来事（例：`issue 17` で外した）は、独立した発生日時を伴う独立イベント報告でない限り主決定の Claim に吸収する（字句・Entity 検索で主 Claim に到達できるため）。
2. **案 A（選択肢 3：同理由列挙まとめ）は Step 2 の実験ゲートで採否を決める**
   - 実装負荷が小さいため試すが、`plan-28/s` や `plan-34/split` でまとめすぎが Step 1 のベースラインより悪化する場合は採用せず、案 B（列挙展開を許容）へ落とす。
3. **`contents.txt`（選択肢 4）は Step 1 のベースライン実測ゲートで要否を決める**
   - まず `contents-18/consolidated`（統合後の完成 Claim 入力）を現行 `contents.txt` で実行し、数値・判断名詞句のノイズ Entity が実質的に残らなければ `contents.txt` は無改訂（コスト 0）とする。残る場合のみ改訂し、`plan.txt` と 1 回にまとめてリリースする。

### 3.4 維持すべき分離と抑止すべき過剰分割

#### 維持すべき分離（既存テストをすべて維持）

| 分離の種類 | 該当テスト | 維持する理由 |
| --- | --- | --- |
| 別の行為・別の対象・別の規則 | `plan-02`, `plan-03`, `plan-26`〜`plan-30` | 独立した運用ルール・手順・案件が 1 件に潰れると検索・条件判定が破綻する |
| 同じ行為についての独立した状態報告（未定・未同意・未実施など） | `plan-01`, `plan-03`, `plan-06`, `plan-12` | 状態ごとの `position` 絞り込みと、`未決→決定`・`未同意→採用` の時系列遷移を保つため |
| 異なる発言（合意・再確認・訂正・撤回） | `plan-05`, `plan-11`, `plan-15` | 発言者・時刻・根拠の独立性と忘却範囲を保つ必要がある |
| 別項目についての不確かさ・未決定・却下 | `plan-07`, `plan-08` | 独立した項目ごとの `position` と値を失わないため |
| 独立した固有イベント・記録そのものの Entity | `contents-03`, `contents-17` | 固有イベントの予定や、記録自体の削除対象は対象本体と区別する必要がある |

#### 今回抑止する過剰分割・ノイズの線引き

1. **重複出力（全部入り＋バラ売り）の禁止**: 同一発言内の別の Claim にすでに含まれている **理由・根拠数値・背景となる過去の経緯・比較／却下した代替案** を、単独の Claim として重ねて出力しない。
2. **表裏一体の指示を割らない**: 1 つの決定から導かれる一体の方針（「A は蒸し返さず B から始める」など）を、否定側と肯定側の 2 Claim に分割して同じ前提を複製しない。
3. **従属節の `position` のために重複 Claim を作らない**: 決定の理由や背景として言及された過去の実施（`performed` 相当）や却下案（`proposed` 相当）を、別の `position` を付ける目的だけで別 Claim へ切り出さない。
4. **同一判断・同一理由・同一 `position`・同一適用期間の列挙（案 A、Step 2 ゲート対象）**: 同じ理由・同じ位置付けで並んだ複数項目は 1 Claim にまとめ、各項目への紐付けは `contents` の複数 Entity（`targetClaimIds`、`contents-07`）と字句検索に委ねる（項目ごとに理由・条件・`position`・適用期間・固有管理番号が異なる場合は従来どおり分ける）。

### 3.5 実データ 3 件での期待粒度の目安

| 元の Memory | 現状 | 路線 1＋案 A の目安 | 路線 1＋案 B の目安 |
| --- | --- | --- | --- |
| 1. リモート Worker 中継案（268 字） | 6 Claim（978 字） | **2〜3 Claim**（比較案として出す方針 `planned`、結合が少ない推測 `unconfirmed`、未同意・メモ未記載 `asserted`。案を出した単独 Claim やメモ既存案の重複は出さない） | 同じ（**2〜3 Claim**） |
| 2. Phase 0 実施決定（227 字） | 5 Claim（782 字） | **1〜2 Claim**（決定＋却下案＋「蒸し返さず中身から始める」を 1 件、または決定 `asserted` と方針 `planned` の 2 件。前提 3 点のバラ売りと「蒸し返さない／始める」の 2 分割は消す） | 同じ（**1〜2 Claim**） |
| 3. Graphiti 比較メモ（578 字） | 18 Claim（1,198 字） | **4〜5 Claim**（① 保留 2 候補 `planned`、② 見送り 6 候補 `asserted`、③ 候補リンク非目標＋根拠 4 点 `asserted`、④ 比較メモ照合の教訓＋今回の食い違い `asserted`、または不確かな前提を分ける場合 5 件） | **10〜11 Claim**（①② を項目別に展開し、③④ の重複バラ売りを解消） |
| **合計** | **29 Claim（2,958 字）** | **7〜10 Claim**（約 65〜75% 減） | **13〜15 Claim**（約 50% 減） |

---

## 4. 修正方針

### 4.1 `plan.txt` の改訂方針

対象ファイル: [crates/memnive-core/src/llm/prompts/plan.txt](../../crates/memnive-core/src/llm/prompts/plan.txt)（Schema [plan.schema.json](../../crates/memnive-core/src/llm/prompts/plan.schema.json) は変更しない）。

#### 重要なサイズ制約（実測値）
- 現行の実測サイズ：`plan.txt` **16,308 B** ＋ `plan.schema.json` **7,393 B** ＋ `plan-28/m` 本文 **106,984 B** ＋ Markdown ヘッダ（約 150 B）＝ **約 130,835 B**。
- `gpt-6-luna` の `plan` 上限 `128KiB = 131,072 B`（[prompt_cases.rs:681-687](../../crates/memnive-core/src/llm/tests/prompt_cases.rs#L681-L687) の `prompt_case_files_are_valid` が指示文込みで検証）までの **空き容量は約 200〜250 バイト**しかありません。
- したがって、`plan.txt` への追記は **既存の重複・冗長な表現の簡潔化と相殺して純増を 200 バイト以内（理想は純増 0 バイト以下）に収める** ことを必須とし、編集直後に `prompt_case_files_are_valid` で確認します。

#### 改訂ポイント（網羅性の指示と矛盾させない形）

[plan.txt:7](../../crates/memnive-core/src/llm/prompts/plan.txt#L7)（`Emit every assertion that the supplied text supports on its own`）および [L11](../../crates/memnive-core/src/llm/prompts/plan.txt#L11) の棚卸し指示と衝突させないため、**「棚卸しから落とす」のではなく「Claim を構成・出力する段階で、すでに他の Claim に含まれた要素を重複出力しない」** 形に統一します。

1. **Section 3（[L35](../../crates/memnive-core/src/llm/prompts/plan.txt#L35), [L43-L47](../../crates/memnive-core/src/llm/prompts/plan.txt#L43-L47)）— 重複出力の抑止と従属要素の統合**
   - 同一発言から生成した主 Claim（決定・方針・指針・規則・提案）にすでに含まれている **理由、根拠の数値、背景となる過去経緯、比較・却下した代替案** を、単独の Claim として重複出力しない旨を明記する。
   - 1 つの決定から導かれる表裏一体の方針（例：禁止と代替行動の組）を 2 Claim に割らない旨を明記する。
   - （案 A 検証時）同じ発言内で、同一の判断・理由・`position`・適用期間を共有する複数項目の列挙は 1 Claim にまとめ、項目ごとに理由・条件・`position`・期間・固有番号が異なる場合のみ分ける旨を明記する（Step 2 で副作用が出た場合はこの 1 文を取り下げる）。
   - 独立した認可と実施状態（[L43](../../crates/memnive-core/src/llm/prompts/plan.txt#L43)）および独立して述べられた未定・未承認・不確かな命題（[L45](../../crates/memnive-core/src/llm/prompts/plan.txt#L45)）の分離規則はそのまま維持する。
2. **Section 4（[L78](../../crates/memnive-core/src/llm/prompts/plan.txt#L78)）— 網羅確認と重複確認の両立**
   - 現行の `For each complete assertion in the initial inventory, locate its Claim.` は、棚卸し項目ごとに独立 Claim を 1 対 1 で作らせる圧力を生む。
   - 「棚卸しした各項目が、いずれかの Claim の中に漏れなく含まれていること」かつ「同じ発言の別 Claim にすでに含まれる理由・数値・経緯・却下案を繰り返すだけの重複 Claim がないこと」を点検する文言に改める。

### 4.2 `contents.txt` の改訂方針（実測ゲート付き）

対象ファイル: [crates/memnive-core/src/llm/prompts/contents.txt](../../crates/memnive-core/src/llm/prompts/contents.txt)（現行 9,976 B で上限まで十分な余裕あり。Schema [contents.schema.json](../../crates/memnive-core/src/llm/prompts/contents.schema.json) は変更しない）。

**実施条件**: Step 1 で `contents-18/consolidated`（統合後の完成 Claim 入力）を現行 `contents.txt` で流し、数値・判断名詞句のノイズ Entity が残る場合にのみ以下を適用します。

既存の [contents.txt:27](../../crates/memnive-core/src/llm/prompts/contents.txt#L27)（`Do not turn every verb into an individual event, or invent individuals from a generic procedure.`）を補強する形で、次の 2 点を明確化します。

- **単なる数量・割合・件数・集計値・差分**（例：`約52,000組`、`855組`、`33組`、`6か所`）は Entity にしない。**ただし、`北星K2`・`青葉2025`・`P2`・`B7`・`issue 17`・`Phase 0` のように固有名・識別子の一部となっている番号は除外しない**ことを明記する。
- **Claim の命題・判断・動作そのものを言い換えただけの名詞句**（例：`候補リンクを非目標にした判断`、`候補リンクの仕組みを外したこと`）を、本来の対象 Entity に加えて水増ししない。ただし、固有のイベント（`contents-03`）、別の Claim で固有の状態・予定・属性が語られる活動や判断（`contents-02`・[L11](../../crates/memnive-core/src/llm/prompts/contents.txt#L11)）、独立した述語の対象となる記録・文書（`contents-17`）の保持規則は維持する。

### 4.3 評価ケースと機械検査の追加方針

現在の評価基盤（[prompt_eval.rs](../../crates/memnive-core/src/llm/tests/prompt_eval.rs)）は「余分な Claim を一切咎めない」ため、今回の二重出力・過剰分割を機械的に検出できません。また、[LLM 評価とモデル設定](../evaluation/llm-evaluation.md#判定の決まり)（余分な Claim は不合格にしない・根拠のある分け方の違いは許容）および [プロンプトのテスト項目一覧](../evaluation/prompt-tests.md#入れなかった候補)（固定の数は入れなかった候補）の記述も、上限・重複検査の導入に合わせて改訂します。

#### 新規評価ケース（架空名で作成、`docs/evaluation/prompt-tests.md` と 1 対 1 同期）

| ID | バリアント | 段階 | 確かめる指示 | 入力の要点（架空名） | 機械検査とレビューの要点 |
| --- | --- | --- | --- | --- | --- |
| `plan-32` | `decision-ja`, `decision-en`, `non-goal-ja` | `plan` | 決定に付随する理由・根拠数値・過去経緯・却下案・表裏一体の方針を重複バラ売りしない | `decision-ja`/`en`: 方針決定＋却下案＋「蒸し返さず中身から始める」の一体方針。<br/>`non-goal-ja`: 非目標決定＋過去の導入・撤去経緯＋検証数値 3 点（855 組・33 組・52,000 組相当） | `maxContaining` で根拠数値・却下案の重複出力（2 件以上に出ること）を禁止し、`maxClaims` で総数上限を検査（決定＋次方針の 1〜2 件の揺れは許容し、`position` は機械固定せず全文レビューで確認）。理由・数値・却下案が主 Claim に欠落なく含まれることをレビュー |
| `plan-33` | `null` | `plan` | 比較案・提案に付随する状態留保（推測・未同意・未記載）を路線 1 に沿って分離しつつ、提案内容・既存案の不要複製を抑止する | 議論時に比較案として出す方針に、結合が少ないという推測・未同意・文書未記載・既存案との対比が続く 2 文 | 路線 1 に沿い、比較案の方針・推測（`unconfirmed`）・未同意（`asserted`）を保ちつつ、`maxContaining` と `maxClaims`（目安 3〜4 件上限）で「案を出した」単独重複や 6 分割を抑止できているか確認 |
| `plan-34` | `grouped`, `split` | `plan` | 案 A 検証用：同一判断・同一理由の列挙を不要に展開せず、かつ個別番号・個別条件がある列挙はまとめすぎない（**両方とも 48KiB 以下で Haiku でも実行可能**） | `grouped`: 同じ理由で見送った 6 項目と、同じ条件で保留にした 2 項目を含む採否メモ。<br/>`split`（逆方向・まとめすぎ検知）: 同じ理由であっても項目ごとに固有の管理番号・異なる適用期間を持つ 5 項目の列挙 | `grouped` は `maxClaims`・`maxContaining` で展開抑止を確認（案 B へ落とす場合は本バリアントの期待値を調整または削除）、`split` は既存の二部マッチングで 5 件すべてが別 Claim として分離されることを確認 |
| `contents-18` | `consolidated`, `fragmented` | `contents` | 数値・件数表現や命題名詞化を Entity にしない一方、対象本体と番号付き識別子は漏れなく保持する | `consolidated`: 統合後の完成 Claim（根拠数値・`issue 17` 相当の識別子・複数見送り項目を含む）。Step 1 の `contents.txt` 改訂要否ゲートに使用。<br/>`fragmented`: 断片化した Claim（未再構築会話や長文で残る形を想定） | 本来の対象・番号付き識別子・各見送り項目は Entity かつ `targetClaimIds` に含まれ、単位付きの数量（例：`["855組"]`）や判断名詞句が `absentEntities` に掛からないこと |

#### 機械検査の最小拡張

対象ファイル: [prompt_cases.rs](../../crates/memnive-core/src/llm/tests/prompt_cases.rs)、[prompt_eval.rs](../../crates/memnive-core/src/llm/tests/prompt_eval.rs)。

- **`PlanExpect` に `maxContaining` と `maxClaims`（いずれも任意）を追加**
  - `PlanExpect` には `rename_all` がないため（[prompt_cases.rs:146-152](../../crates/memnive-core/src/llm/tests/prompt_cases.rs#L146-L152)）、`#[serde(rename = "maxContaining")]`・`#[serde(rename = "maxClaims")]` を明示する。
  - **`maxContaining: Option<Vec<Object<MaxContaining>>>`**（`about: Vec<String>`, `max: usize`）：指定語句をすべて含む Claim の件数が `<= max` であることを検査する。「全部入り Claim とバラ売り Claim の両方に同じ根拠数値や却下案が出る」現象を、妥当な分け方の違いを壊さずに直接検出できる。
  - **`maxClaims: Option<usize>`**：`claims.len() <= maxClaims` を検査する。境界検証として `maxClaims >= 1` かつ（`claims` 指定時は）`maxClaims >= claims.len()` を `prompt_cases.rs` で検証する。
  - 既存 31 項目は省略のまま挙動を変えない。
- **`ContentsExpect` に `absentEntities`（任意、`#[serde(rename = "absentEntities")]`）を追加**
  - `Option<Vec<Vec<String>>>` とし、`PlanExpect.absent` と同じ形式で、指定語句をすべて含む Entity 名が出力されていないことを検査する。`["855"]` のような裸の数字は識別子に誤爆するため、ケースでは `["855組"]` のように単位まで含める。既存 16 項目は省略のまま挙動を変えない。
- **単体テストの追加**
  - `prompt_cases.rs` の `plan_case_shape_and_references`・`contents_case_shape_and_references` に新フィールドの不正値・境界テストを追加する。
  - `prompt_eval.rs`（`L1429` 以降の `plan_expectations_*` 群および `contents_expectations_*` 群）に新検査の合格／不合格テストを追加する。

### 4.4 プロンプト変更に伴う移行と影響範囲

[知識グラフ構築パイプライン（プロンプト・生成を変えたとき）](../design/knowledge-pipeline.md#プロンプト生成を変えたとき) の仕様どおりに扱います。

- **プロンプト指紋の変化と波及範囲**: `plan.txt`（および改訂した場合は `contents.txt`）を変更するとプロンプト指紋が変わり、**すべての Scope の既存会話**が `list_outdated_conversations` で古い扱いになる。公開済み知識は自動再構築されないため、呼び出し側（Worker）が明示的に作り直す。
- **作り直しに伴う再処理コスト**:
  - `rebuild_outdated_conversation` / `rebuild_conversations` で作り直した会話では、新しい Claim・Entity に対して **Vector 再計算（`run_vector_step`）** が走り、**新しい Entity は `entity` 段階（同一性判断）を通り直す**（`entity.txt` 自体は変えないため、作り直さない会話の再比較は発生しない）。
  - 作り直し後に失敗印が付くと旧知識は戻らないため（[知識グラフ構築パイプライン](../design/knowledge-pipeline.md#プロンプト生成を変えたとき)）、全 Scope へ広げる前に**少数会話で先行検証**する。
  - 評価段階で `plan.txt` と `contents.txt` を切り分けて検証しても、**リリース（プロンプト指紋の更新）は 1 回にまとめる**ことで、既存 DB の全件作り直しを 1 回で済ませる。
- **変更しないもの**:
  - `plan.schema.json`・`contents.schema.json`・`entity.schema.json`・`entity.txt`
  - DB スキーマ・公開 Rust API・`Generator` 固定設定（effort・入力上限は据え置きで検証を開始する）
- **`memnive` リポジトリへの反映**: `memnive-core` の改訂と評価完了後、`memnive` 側の `Cargo.toml` の `memnive-core` 参照リビジョンを更新し、少数会話で試したうえで古い会話を再構築する。

---

## 5. 検証方針

### 5.1 対象モデルと検証の段階

[LLM 評価とモデル設定](../evaluation/llm-evaluation.md#現行の固定設定) の固定 2 モデル（`gpt-6-luna`：`plan`/`contents` とも `medium`、`claude-haiku-5-5`：`plan` は `xhigh`・`contents` は `medium`）の両方で検証します。また、`prompt_eval` は記録済みフォルダと `promptFingerprint` が異なるとエラーで停止するため（[llm-evaluation.md:207](../evaluation/llm-evaluation.md#呼出し数記録再開分析)）、**プロンプトの版ごとに別フォルダ**（`-baseline` / `-v1` 等）に記録します。

#### Step 1: ベースラインの再現記録 ＋ `contents.txt` 改訂要否ゲート（プロンプト改訂前）
- 新規ケース（`plan-32`〜`34`、`contents-18`）と機械検査拡張だけ先に入れ、現行プロンプトのまま **新ケース＋下記の干渉ケースを両モデル × 3 回** で `prompt_eval` を実行する。
- 目的は 3 つ：
  1. 現行 `plan.txt` で過剰分割・重複出力が再現し、`maxContaining` / `maxClaims` で捕捉できることの確認。
  2. Step 2 で比較する「現行水準のベースライン」の取得。
  3. **`contents.txt` 改訂要否の判定（ゲート 1）**：`contents-18/consolidated` を現行 `contents.txt` で流し、数値・判断名詞句のノイズ Entity が残るかどうかを実測で確定する。

#### Step 2: 局所反復・干渉ケース確認 ＋ 案 A 採否ゲート（プロンプト改訂中）
- プロンプト改訂のたびに、まず `cargo test --offline -p memnive-core --lib llm::tests::prompt_cases` で `prompt_case_files_are_valid`（`plan-28/m` の 128KiB 上限含む）を通す。
- Step 1 と**同じケース集合・両モデル × 3 回**を別フォルダへ記録し、ベースラインと突き合わせる。
- **案 A 採否の判定（ゲート 2）**：`plan-34/grouped` の効果と、`plan-28/s`・`plan-34/split`・`plan-26/s` でのまとめすぎ副作用を比べ、まとめすぎがベースラインより悪化する場合は案 A を外して案 B へ切り替える。
- 干渉確認の対象にする既存ケース：
  - `plan`: `plan-01`（後置条件＋未定報告）、`plan-02`（許可限定＋別命題）、`plan-03`（別活動＋未定報告）、`plan-04`（問い返し復元）、`plan-05`（別発言の保持）、`plan-06`（認可 vs 実施の分離）、`plan-07`（不確かさ vs 否定・却下）、`plan-08`（別位置付け）、`plan-10`（例外の保持）、`plan-11`（訂正・撤回）、`plan-12`（予定＋日時未定）、`plan-22`（Haiku でも実行可能な長文網羅）、`plan-26/s`（手順書 18 規則、Haiku 実行可能）、`plan-28/s`（長文段落のまとめすぎ確認）、`plan-31`（共有場面の分離）。
  - `contents`（ゲート 1 で改訂対象となった場合）: `contents-02`（対象本体＋活動）、`contents-03`（固有イベント）、`contents-04`（部品・資産と番号付き識別子 `P2`/`R9`）、`contents-05`（`北星K2` の統合）、`contents-06`（`青葉2025`/`2026` の区別）、`contents-07`（1 Claim 複数対象）、`contents-16`（長文 batch での `北星K2` 網羅）、`contents-17`（対象と記録 `B7` の区別）。

#### Step 3: 段階全体の回帰評価（プロンプト確定前）
- 単体テスト・契約テスト（`cargo test --offline -p memnive-core`）が全件通ることを確認する。
- `prompt_eval` で改訂した段階（`plan`、および `contents` を改訂した場合は `contents` も。それぞれの `common` を含む）の全ケースを両モデルで実行し、機械検査に加えて `review` に基づく全文レビューを行う（`claude-haiku-5-5` の 48KiB 超過分は既定どおり自動スキップ）。
- 結果は [LLM 評価とモデル設定](../evaluation/llm-evaluation.md#呼出し数記録再開分析) の運用に従い `reports/` に記録と分析文書を残す（コミット外）。

#### Step 4: 実データ相当での確認（手元検証）
- 今回の事象の元になった 2026-12-08 の 3 件と、未抽出だった 2026-12-09 の保存分から数件（状態遷移を含む No.16・No.19・No.20 や数値付き決定の No.3・No.6 など）を隔離した一時 DB（または `memnive` の検証 Scope）に通し、改訂前後の次を比較する：
  - Claim 数・Claim 合計文字数・原文に対する文字数倍率
  - Topic 数・Entity 数・ノイズ Entity の有無
  - 代表的な問い合わせで `search` した際の上位結果の多様性（同じ決定の断片で枠が埋まらないか）
  - 案 A を採用した場合、必要に応じ長い Claim の統合による意味検索への影響を `search_eval`（[検索・Embedding 評価ガイド](../evaluation/search-and-embedding.md)）でも確認する。

### 5.2 合格基準とゲート条件

| 観点 | 合格基準・ゲート条件 |
| --- | --- |
| 保存可能性・サイズ・単体テスト | `cargo test --offline -p memnive-core` 全通過（`prompt_case_files_are_valid` での `plan-28/m` 128KiB 上限チェック含む）。`prompt_eval` 全件で `saveable` 100% 合格 |
| ゲート 1（`contents.txt` 改訂要否） | Step 1 の `contents-18/consolidated`（両モデル × 3 回）で数値・判断名詞句のノイズ Entity が残らなければ `contents.txt` は無改訂。残る場合のみ改訂し、`contents` 側の干渉・全件回帰を実施 |
| ゲート 2（案 A 採否） | Step 2（両モデル × 3 回）で、`plan-28/s`・`plan-34/split`・`plan-26/s` のまとめすぎ・欠落が Step 1 ベースラインより増えなければ案 A を採用。1 件でも悪化すれば案 A を取り下げ、案 B へ戻して再確認 |
| 既存ケースの回帰（事前基準） | Step 2（両モデル × 3 回）で、既存干渉ケースの Critical な崩れ（機械不合格または全文レビュー Critical）が **Step 1 のベースラインより増えたら不採用**（`contents` effort 評価と同型の事前基準）。Step 3 の全件（`plan-01`〜`31`、`common-01`〜`06`、改訂時は `contents-01`〜`13`・`15`〜`17` も）で Critical な新規回帰が 0 件であること |
| 新ケースの粒度と情報保持 | `plan-32`〜`34` が両モデルとも `maxContaining`・`maxClaims` を満たし、かつ理由・根拠数値・却下案・留保・列挙項目の情報欠落がないこと。`contents-18`（改訂時は両バリアント）で必須 Entity・`targetClaimIds` を満たしつつ `absentEntities` に掛からないこと |
| 出力・時間・上限余裕 | 重複 Claim の削減により出力 Token 数が悪化しないこと。特に `claude-haiku-5-5`（`plan` `xhigh`・上限 48KiB）で `max_tokens`（128,000）への余裕が悪化しないこと |
| 実データ比較 | 2026-12-08 の 3 件で、情報欠落なく Claim 数が 29 件から路線 1 の目安（案 A 時 7〜10 件、案 B 時 13〜15 件）へ収まり、`未同意→採用`・`未決→決定` の状態遷移を保ったまま数値・判断名詞句のノイズ Entity が解消されること |

### 5.3 実行手順の例

事前に `list` モード（`MEMNIVE_PROMPT_EVAL_MODE` 省略）で呼出し予定数を確認してから `MEMNIVE_PROMPT_EVAL_MODE=record` を付けて実行します（[prompt_eval の走らせ方](../evaluation/llm-evaluation.md#prompt_eval-の走らせ方)）。

```sh
# 0. plan.txt / contents.txt とケース定義の静的検証・サイズ上限チェック（plan-28/m 128KiB 制約）
cargo test --offline -p memnive-core --lib llm::tests::prompt_cases

# 1. Step 1（改訂前ベースライン）: plan の新ケース＋干渉ケース（list で件数確認後 record）
PLAN_CHECK_CASES="plan-01,plan-02,plan-03,plan-04,plan-05,plan-06,plan-07,plan-08,plan-10,plan-11,plan-12,plan-22,plan-26/s,plan-28/s,plan-31,plan-32,plan-33,plan-34"
MEMNIVE_PROMPT_EVAL_OUTPUT="$PWD/reports/plan-granularity-baseline" \
MEMNIVE_PROMPT_EVAL_CASES="$PLAN_CHECK_CASES" \
MEMNIVE_PROMPT_EVAL_REPEATS=3 \
cargo test --offline -p memnive-core --lib llm::tests::prompt_eval::record -- --ignored --exact --nocapture

# 2. Step 1（改訂前ベースライン・ゲート 1）: contents の新ケース＋干渉ケース
CONTENTS_CHECK_CASES="contents-02,contents-03,contents-04,contents-05,contents-06,contents-07,contents-16,contents-17,contents-18"
MEMNIVE_PROMPT_EVAL_OUTPUT="$PWD/reports/contents-granularity-baseline" \
MEMNIVE_PROMPT_EVAL_CASES="$CONTENTS_CHECK_CASES" \
MEMNIVE_PROMPT_EVAL_REPEATS=3 \
cargo test --offline -p memnive-core --lib llm::tests::prompt_eval::record -- --ignored --exact --nocapture

# 3. Step 2（改訂後 v1・ゲート 2）: 必ず別フォルダに出力（MEMNIVE_PROMPT_EVAL_MODE=record を追加）
MEMNIVE_PROMPT_EVAL_OUTPUT="$PWD/reports/plan-granularity-v1" \
MEMNIVE_PROMPT_EVAL_MODE=record \
MEMNIVE_PROMPT_EVAL_CASES="$PLAN_CHECK_CASES" \
MEMNIVE_PROMPT_EVAL_REPEATS=3 \
cargo test --offline -p memnive-core --lib llm::tests::prompt_eval::record -- --ignored --exact --nocapture

# contents.txt も改訂した場合のみ実行
MEMNIVE_PROMPT_EVAL_OUTPUT="$PWD/reports/contents-granularity-v1" \
MEMNIVE_PROMPT_EVAL_MODE=record \
MEMNIVE_PROMPT_EVAL_CASES="$CONTENTS_CHECK_CASES" \
MEMNIVE_PROMPT_EVAL_REPEATS=3 \
cargo test --offline -p memnive-core --lib llm::tests::prompt_eval::record -- --ignored --exact --nocapture

# 4. Step 3（確定前の全件回帰: plan のみ改訂時は "plan"、contents も改訂時は "plan,contents"）
MEMNIVE_PROMPT_EVAL_OUTPUT="$PWD/reports/plan-contents-full-v1" \
MEMNIVE_PROMPT_EVAL_MODE=record \
MEMNIVE_PROMPT_EVAL_CASES="plan,contents" \
MEMNIVE_PROMPT_EVAL_REPEATS=1 \
MEMNIVE_PROMPT_EVAL_MAX_CALLS=200 \
cargo test --offline -p memnive-core --lib llm::tests::prompt_eval::record -- --ignored --exact --nocapture
```

※ Step 2 の `PLAN_CHECK_CASES` は `plan-26/s`・`plan-28/s` とバリアントを明示しているため、重い `m`（約 81〜127KiB）を 3 回回さずに済みます（`m` は Step 3 の全件回帰で検証します）。

---

## 6. 進め方

1. **評価基盤とベースライン整備（ゲート 1）**: `prompt_cases.rs` / `prompt_eval.rs` の拡張（`maxContaining`・`maxClaims`・`absentEntities`）と新ケース追加を行い、現行プロンプトで Step 1 のベースラインを記録して `contents.txt` の改訂要否を確定する。
2. **プロンプト改訂と局所検証（ゲート 2）**: `plan.txt` を純増 200 バイト以内で改訂し（ゲート 1 で必要と判定された場合は `contents.txt` も改訂）、Step 2 でベースラインと比較しながら案 A の採否と文面を確定する。
3. **全件回帰・実データ確認・文書反映**: Step 3・Step 4 の合格を確認し、次の関連文書を同期更新する：
   - [プロンプトのテスト項目一覧](../evaluation/prompt-tests.md)（項目数・目次のアンカー・新ケース表・指示文行番号対応表・入れなかった候補）
   - [LLM 評価とモデル設定](../evaluation/llm-evaluation.md)（項目数・入力数・呼出し数・判定の決まり）
   - [README.md](../../README.md)、[docs/README.md](../README.md)、[知識グラフ構築パイプラインとAPI部品](../design/knowledge-pipeline.md)（テスト項目数の記載箇所）
4. **`memnive` 側での取り込み**: 確定版プロンプトを 1 回にまとめてリリースし、`memnive` の `Cargo.toml` の `memnive-core` リビジョンを更新して少数会話から段階的に作り直す。

---

## 7. 実測で決める項目

基本路線（路線 1 採用・路線 2 見送り）は合意済みで、残る判断は実測ゲートで決める次の 2 点のみです。

1. **案 A vs 案 B（同一理由・同一 `position` の列挙を 1 Claim にまとめるか）**
   - Step 2 で `plan-34/grouped` の改善効果と、`plan-28/s`・`plan-34/split`・`plan-26/s` のまとめすぎ副作用を比較して決める。
2. **`contents.txt` 改訂の要否**
   - Step 1 の `contents-18/consolidated` を現行 `contents.txt` で実行し、統合後 Claim からの数値・判断名詞句のノイズ Entity が残るかどうかで決める。

---

## 8. 採らなかった案

| 案 | 採らなかった理由 |
| --- | --- |
| **路線 2**：状態の留保（未定・未同意・未実施・不確かな推測）まで主 Claim 1 件に束ねる | 全 31 箇条書き中の該当は 6 件（約 19%）で、路線 1 からの追加削減は全 23 件でも約 6〜10 Claim と小さい一方、既存テスト 4 項目（`plan-01`・`plan-03`・`plan-06`・`plan-12`）と [plan.txt:43-45](../../crates/memnive-core/src/llm/prompts/plan.txt#L43-L45) の改訂が必要になり、実データで実際に起きている `未同意→採用`・`未決→決定` の時系列遷移表現を失うため費用対効果が低い |
| 明示保存（`source_tag = "explicit"`）だけ別の抽出プロンプトに分ける、または `plan` を飛ばして原文をそのまま Claim にする | `core` は `source_tag` の意味を持たない設計（[アーキテクチャとデータモデル](../design/architecture.md#coreと呼び出し側workerの責務分担)）。プロンプトを 2 系統にすると保守・評価・指紋管理が倍増するうえ、通常の会話ログでも理由付き決定や同理由列挙は起きるため、`plan.txt` 自体の粒度規則を整える方が一貫する |
| `plan` 抽出後に別 LLM 段階で重複 Claim を統合・間引きする | LLM 段階・リース・バッチ状態が増え、呼出し費用と処理遅延が増える。過去の `Stage::Claim` も候補組の費用に対して得られるものが少なく廃止しており（[過剰実装と判断した指摘一覧](../decisions/over-engineering.md)）、新段階を足すより既存の `plan.txt` で冗長な出力を出さない方が単純 |
| Rust 側の保存時検証（`validate_claims`）で Claim 件数や原文比の文字数上限を一律に拒否する | 1 Memory に独立した多数の規則・案件が並ぶ入力（`plan-26`〜`plan-30`）では多数の Claim が正当に出る。機械的な件数・比率上限は正常な長文を `INVALID_RESPONSE` で止めてしまうため、粒度の制御はプロンプトと評価ケースで行う |

---

## 9. 実測の結果

2026-12-09〜10 に Step 1〜4 を実施しました。記録は `reports/`（Git 管理外）に置いています。モデルは `gpt-6-luna`（`plan` medium）と `claude-haiku-5-5`（`plan` xhigh）です。

**採否**：2026-12-10 に開発者が、ある程度まとまり、内容がおおむね出ていれば足りる（Claim が多少多くてもよい）と判断し、この版を採用しました。§5.2 の新ケースの粒度と実データの目安件数に届かない点（§9.6）は、この判断で受け入れています。

### 9.1 確定した改訂

**`plan.txt`**：16,308 B から 16,505 B（純増 197 B）。

| 行 | 変更 |
| --- | --- |
| [L9](../../crates/memnive-core/src/llm/prompts/plan.txt#L9) | 決定・規則・計画・提案に、述べられた理由・数値・経緯・却下や比較の案とその提案者を結び付け、別の主張にしない文を追加。続けて、不確かな点は理由であっても独立した `unconfirmed` の Claim、未定・未承認・未実施の報告は独立した `asserted` の Claim とする例外を追加 |
| [L35](../../crates/memnive-core/src/llm/prompts/plan.txt#L35) | 「A ではなく B」のような1つの指示を割らない文と、判断・理由・状態・期間を共有する列挙を1件にまとめる文（案 A）を追加 |
| [L47](../../crates/memnive-core/src/llm/prompts/plan.txt#L47) | 義務を課す規則は、適用日があっても `asserted` とする文を追加 |
| [L78](../../crates/memnive-core/src/llm/prompts/plan.txt#L78) | 先頭の点検を「棚卸しした各主張がどれかの Claim に含まれていること」と「同じ発言の別の Claim がすでに述べている主張を落とすこと」に置き換え |
| L11・L21・L27・L33・L35・L39・L41・L74 | 増分を相殺するため、同じ内容が別の行にある文を削除（例：L11 の `Keep distinct utterances distinct even when they agree.` は L35 と重複） |

L78 の `Never transfer another assertion's status or period.` は、L47 と重なりますが残しました。消した版では `plan-11` の Haiku の誤りが 13 回中 7 回まで増え、戻すと 10 回中 0 回に戻ったためです。

**`contents.txt`**：9,976 B から 10,336 B。ゲート 1 で `contents-18` に数値・判断名詞句の Entity が残ったため、§4.2 の 2 点を [L27](../../crates/memnive-core/src/llm/prompts/contents.txt#L27) に追加しました。

**ゲートの判定**：ゲート 1 は改訂、ゲート 2 は案 A を採用しました。案 A の副作用を見る `plan-26/s`・`plan-28/s`・`plan-34/split` は、両モデル × 3 回ですべて合格しました。

### 9.2 評価ケースの期待の訂正

改訂の途中で、2 か所の期待が指示文の規則と食い違っていることが分かり、入力と期待を直しました。どちらも結果に合わせた緩和ではなく、原文の読み方を一つに定めるための訂正です。

| ケース | 訂正 | 理由 |
| --- | --- | --- |
| `plan-32/decision-*` | 却下案の `maxContaining` を 1 件から 2 件に変更 | 原文では、却下案が決定の比較案であると同時に「蒸し返さない」方針の理由でもある。L9 の規則ではどちらの Claim にも入るため、1 件を求めると規則と矛盾する |
| `plan-33` | 入力の「開発者の同意はまだ無く」を「この案には開発者の同意はまだ無く」に変更。推測の根拠の `maxContaining` を 2 件に設定 | 元の文は、同意が無いのが案か推測かを決められなかった。推測の根拠は、推測の Claim と、理由として触れる方針の Claim の 2 か所に出るのが正しい |

### 9.3 合格基準ごとの結果

| 基準（§5.2） | 結果 |
| --- | --- |
| 単体テストとサイズ | `cargo test --offline -p memnive-core` は 660 件すべて合格。`plan-28/m` の要求は上限内。記録したすべての応答のうち保存できなかったのは、基準の版が 659 回中 1 回、改訂後が 520 回中 1 回（どちらも `contents-16`） |
| 既存ケースの回帰（事前基準） | 確認用の既存ケース（両モデル × 3 回）の失敗は、基準の版が 105 回中 1 回、改訂後が 105 回中 0 回 |
| 全件の回帰（Step 3） | 新しい種類の Critical な崩れは無し。両版とも、luna が大きな入力（`plan-27`〜`30`）の後半の章を落とす失敗がある。`plan-28/m` の落とした識別子は、基準の版が 4 回で 2〜14 個、改訂後が 1 回で 12 個 |
| 新ケースの粒度と情報保持 | 改善したが、両モデルとも常に満たす水準には届かない（下の表） |
| 出力の大きさ | 全件の記録で、luna の `plan` の出力 Token は 207k で同じ。Haiku の `plan` は 260k から 267k、1 回の最大は 60.0k から 66.4k（`common-05`、思考を含む）。上限 128k への余裕は約半分が残る |
| 実データ（Step 4） | 情報の欠落と状態の遷移の喪失は無し。Claim 数は半分程度になったが、目安の 7〜10 件には届かない（§9.5） |

新ケースの合格の数（`maxClaims`・`maxContaining`・`claims` をすべて満たした回）：

| 入力 | luna 基準 | luna 改訂後 | Haiku 基準 | Haiku 改訂後 |
| --- | --- | --- | --- | --- |
| `plan-32/decision-ja` | 0/3 | 0/3 | 0/3 | 2/3 |
| `plan-32/decision-en` | 0/3 | 3/3 | 0/3 | 2/3 |
| `plan-32/non-goal-ja` | 0/3 | 2/3 | 0/3 | 3/3 |
| `plan-33` | 0/13 | 12/13 | 1/33 | 3/13 |
| `plan-34/grouped` | 0/3 | 3/3 | 1/3 | 3/3 |
| `plan-34/split` | 3/3 | 3/3 | 3/3 | 3/3 |

`contents-18` は、改訂後に `absentEntities` に掛かる出力がありませんでした（基準の版は luna で 6 回中 4 回）。Haiku は改訂後も、`課題票 T-31` などの必須 Entity をときどき落とします（6 回中 2 回。基準の版は 6 回中 6 回）。

### 9.4 繰り返しで見た干渉

位置付けの誤りは数回に1回しか出ないため、改訂で崩れやすい入力を 10〜30 回ずつ繰り返しました。

| 失敗の形 | 基準の版 | 改訂後 |
| --- | --- | --- |
| `plan-03` luna：「送信先は未定です」を `unconfirmed` にする | 1/33 | 0/13 |
| `plan-12` luna：「納品日時はまだ決まっていません」を `unconfirmed` にする | 0/13 | 2/13 |
| `plan-11` Haiku：日付付きの義務を `planned` にする | 1/33 | 1/13 |
| `plan-06` luna：承認を `asserted` にする | 0/13 | 0/13 |
| `plan-33` luna：推測を独立した `unconfirmed` の Claim にしない | 0/13 | 0/13 |
| `plan-33` Haiku：推測の Claim に設定の名前「楓葉」を書かない | 2/33 | 4/13 |

`plan-12` の差は偶然の揺れと区別できません（両側の正確検定で p ≈ 0.48）。`plan-33` の Haiku は p ≈ 0.045 で、改訂で増えた可能性があります。推測の Claim は案の引用と日付で対象を特定できますが、L23 が求める設定の名前を欠きます。`plan-33` は新ケースなので、§5.2 の事前基準（既存ケースの回帰）の対象外ですが、残る弱点として扱います。

### 9.5 実データ（Step 4）

実際の明示保存 8 件（2026-12-08 の 3 件と 2026-12-09 の 5 件）を、両モデル × 2 回で抽出しました。実データは作業用の作業ツリーだけに置き、リポジトリには入れていません。

| 対象 | luna 基準 | luna 改訂後 | Haiku 基準 | Haiku 改訂後 |
| --- | --- | --- | --- | --- |
| 12-08 の 3 件の Claim 数（1 回の平均） | 28.0 | 14.0 | 24.0 | 13.0 |
| 12-08 の 3 件の文字数 | 2,895 | 2,080 | 2,688 | 2,214 |
| 8 件の Claim 数 | 45.0 | 22.5 | 45.5 | 20.0 |
| `contents` の Entity 数（32 回の合計） | 448 | 409 | 219 | 173 |
| 判断の言い換え・数量の Entity | 14 | 5 | 5 | 0 |

- 決定・却下案・理由だけを述べる 2026-12-09 の 4 件は、Haiku では 4 件とも 1 件にまとまりました。luna では 2 件が 1 件にまとまり、残りは却下した提案や理由の事実を別の Claim にも出して 2 件になりました。
- 推測・未同意・未記載の留保と、`未決` の報告は独立した Claim に残りました。`未同意→採用`・`未決→決定` の遷移は保たれています。
- 判断の言い換え・数量の Entity の数は、名前の文字列で数えた候補です。luna の数には、両版とも実データに出てくる部品の名前「同一性判断」が 3 件含まれ、これは雑音ではありません。

### 9.6 残る弱点

- 「案を出した」「採られなかった」を、決定の Claim と別にも出すことがある（`plan-32/decision-ja` の luna、`plan-33` の Haiku、実データの 12-08 の 1 件）。12-08 の 3 件が目安の 7〜10 件に届かない主な理由です。
- luna が未定の報告を `unconfirmed` にすることが、改訂前と同じく 10 回に 1 回前後起きます。Haiku が推測の Claim から設定の名前を落とすことは、改訂後に 13 回中 4 回へ増えた可能性があります（§9.4）。
- 大きな入力で luna が後半を落とすのは、改訂前からの弱点です。

### 9.7 試して採らなかった文面

| 文面 | 採らなかった理由 |
| --- | --- |
| 例外を「uncertain, undecided, unapproved or unperformed point」と1つに並べる | luna が未定の報告を `unconfirmed` にした（`plan-03` で 13 回中 3 回） |
| 例外で不確かな点を `unconfirmed` と書かない | luna が推測を方針の Claim の理由に入れ、独立した Claim にしなかった（`plan-33` で 13 回中 5〜7 回） |
| 推測の Claim に「主語と設定を書く」と足す | luna の `plan-03` の誤りが 13 回中 8 回に増えた |
| 例外を棚卸しの前に置く（Codex の案 c1） | 位置付けの誤りは減ったが、重複を落とす働きが消え、`plan-32/decision-*` が両モデルとも 0/3 になった |
| 例外を位置付けの規則（L45）に移す（Codex の案 c2） | `plan-33` の luna が 13 回中 3 回しか合格せず、割りすぎに戻った |
