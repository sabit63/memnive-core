# 生成モデルの設定の決め方

`core` が LLM を呼ぶ 2 つの組（`gpt-6-luna` と `claude-haiku-5-5`）の、effort・入力の上限・出力の上限が指示文（段階）ごとにどう決まったかをまとめます。

- **関連文書**: 値そのものと送り方の規則は [EmbeddingとLLMのAPIの部品](../design/api-clients.md#生成の要求)、評価の仕組みは [プロンプトのテスト項目](prompt-tests.md)、費用削減の設計案は [`plan` と `contents` をバッチで送る](../proposals/batch-requests.md) を参照してください。

この文書の数字は、`llm::tests::prompt_eval::record` で実際に呼んだ記録から取りました。記録と分析は `reports/` にありますが、`reports/` は `.gitignore` で除外していてリポジトリには入っていません。ここでは記録のフォルダー名を、手元で探すための名前として書きます。「期待外れ」は、機械の期待に合わなかったか保存できなかった応答の数です。

## 目次

- [今の設定](#今の設定)
- [共通の決め事](#共通の決め事)
- [`plan`（Claim抽出）](#planclaim抽出)
- [`contents`（Topic・Entityの作成）](#contentstopicentityの作成)
- [`entity`（同一性判断）](#entity同一性判断)
- [`claim`（訂正と撤回の調査）](#claim訂正と撤回の調査)
- [まだ決めていないこと](#まだ決めていないこと)

---

## 今の設定

[generation.rs](../../crates/memnive-core/src/api/generation.rs) の `GPT_6_LUNA`・`CLAUDE_HAIKU_55` の値です。

| 段階 | luna の effort | Haiku の effort | luna の入力の上限 | Haiku の入力の上限 | 決め方 |
| --- | --- | --- | ---: | ---: | --- |
| `plan` | `medium` | `xhigh` | 128KiB | 48KiB | 両方の組とも、effort を比べる評価で決めた |
| `contents` | `medium` | `medium` | 256KiB | 48KiB | Haiku は `medium` と `xhigh` を比べて決めた。luna は比べていない |
| `entity` | `medium` | `medium` | 256KiB | 48KiB | 両方の組とも `medium` で評価して決めた。luna は `high` とも一部で比べた |
| `claim` | `medium` | `medium` | 256KiB | 48KiB | 両方の組とも、effort を比べ、指示文を直した後の評価で決めた |

Haiku は `plan` だけを `xhigh` にし、ほかを `medium` にしています。全段階で共通の値は次のとおりです。

| 項目 | `gpt-6-luna` | `claude-haiku-5-5` |
| --- | --- | --- |
| 出力の上限 | API に任せる（`max_completion_tokens` を送らない） | `max_tokens` 128,000 |
| 応答の大きさの上限 | 16MiB | 16MiB |
| 時間切れ | 600 秒 | 600 秒 |
| thinking | — | `thinking: {type: "adaptive"}` を明示 |
| キャッシュ | 自動 | 指示文に `cache_control: {type: "ephemeral"}` |
| サンプリング | 送らない | 送らない（API 版 `2026-10-21` は受け付けない） |

接続の確かめ（`probe`）は、`plan` の要求として `plan` の effort で送ります。

## 共通の決め事

- **組は 2 つに限ります。** 指示文の出来は指示文とモデルの組でしか評価できないので、`core` の表（`GenerationModel`）に入れた組だけを呼びます（`ac10e8a`、[api-clients.md](../design/api-clients.md#生成の接続先は表の組だけ)）。この 2 つのモデルを選んだ理由は、調べた範囲のコミットと `reports/` の記録には見つかりませんでした。
- **effort は組ごとに固定します。** 呼び出し側からは変えられません。評価のときだけ `MEMNIVE_PROMPT_EVAL_EFFORT` で上書きできます（`7517eb5`）。
- **段階ごとに値を変えるのは、必要が出たところだけです。** effort は表の組が 4 つの段階の値をそれぞれ持ちます。入力の上限は、組の値と段階ごとの上書き（luna の `plan`）だけを持ちます。
- **入力の上限の物差し。** 指示文・入力の本文・応答の Schema の UTF-8 のバイト数の合計です。組の上限を超える評価の入力は、その組では呼ばずに飛ばします（`e645803`）。

## `plan`（Claim抽出）

### `gpt-6-luna`：`medium`・入力の上限 128KiB

1. **`medium` に決めた（2026-11-22）。** `plan` の 32 件を `medium` と `high` で 1 回ずつ比べました。1 回目の期待外れは `medium` 2 件・`high` 4 件で、出力も `medium` のほうが少なかったので `medium` にしました（`plan-gpt-6-luna-medium-x3-20261122/`・`plan-gpt-6-luna-high-x1-20261122/`）。`medium` の 3 回では 7/96 で、残った誤り（`plan-07`・`plan-21`・`plan-24`）は `high` でも同じように出たので、effort ではなく指示文の側で直しました。
2. **全件を `high` でも確かめた（2026-11-23）。** Schema のキーの順を直した後の全件で `medium` 1 件（`plan-26/l`）、`high` 0 件でした。35 件の出力の合計は `high` が `medium` の約 2 倍でした。`high` は `plan-26/l` で 216 件全部を拾い 270 秒かかりましたが、`medium` の `plan-26/l` は 216 件中 12 件で途中で止まり 52 秒で終わっています（`plan-gpt-6-luna-high-x1-kind-first-20261123/`）。
3. **入力の上限を `plan` だけ 128KiB にした（`b0ba21f`）。** 約 200KiB の入力で前の方だけを抽出して止まる崩れが出ました。終了は `stop` で保存もできる応答なので検証では見つかりません。`plan-26/l`（約 197KiB）では `medium` で 17 回中 13 回崩れました。形の違う `plan-27`〜`plan-30` を約 60・120・200KiB で評価すると、崩れたのは約 200KiB のときだけで、約 127KiB 以下ではどの形でも出ませんでした。`plan-26/l` はこのときにケースから外しました。
   - `high` にすると崩れは減りました（`plan-27`〜`plan-29` の `l` で 9 回中 3 回 → 9 回中 1 回）が、なくなりませんでした。そこで effort は `medium` のままにして上限を下げました（`plan-long-inputs-gpt-6-luna-20261123.md`）。
   - ほかの段階は 256KiB のままです。作り直しの組のように全部を 1 回で送る入力が収まらなくなるためです。
4. 上限を下げた後の全件（42 回）で途中で止まる崩れは出ていません。長い文書の段落をまとめる、または落とす崩れ（`plan-28`）は上限の内側でも残っています。

### `claude-haiku-5-5`：`xhigh`・入力の上限 48KiB・`max_tokens` 128,000

1. **はじめは `high` にした（2026-11-22）。** effort を送らない既定（3 回）・`medium`・`high`（1 回ずつ）の期待外れは 10/96・5/32・2/32 でした。`high` を 3 回にすると 8/96 で既定との差は偶然と区別できませんでしたが、出力の差は 96 回で約 0.04 ドルと小さく、`plan` は裏で走るので時間の差も問題になりにくいため `high` のままにしました（`plan-claude-haiku-5-5-20261122.md`）。
2. **`xhigh` に上げた（`7517eb5`）。** Haiku に多い誤りは段落の後半の短い文の Claim で運用の名前を落とすことでした。名前を落とす入力を 10 回ずつ呼び比べると次のとおりで、`max` は `xhigh` と品質がほとんど変わらず出力が 4〜6 倍だったため `xhigh` にしました。`xhigh` の全件 3 回は 0/96 でした（`plan-03-13-21-claude-haiku-5-5-{xhigh,max}-x10-prompt-v4-20261122/` ほか）。

   | 入力 | `high` | `xhigh` | `max` |
   | --- | ---: | ---: | ---: |
   | `plan-03` | 4/10 | 0/10 | 0/10 |
   | `plan-13` | 6/10 | 0/10 | 0/10 |
   | `plan-21` | 2/10 | 2/10 | 1/10 |
   | 時間の中央値 | 9.0 秒 | 17.4 秒 | 80.3 秒 |

3. **出力の上限を上げ、入力の上限を下げた（`eaa560a`・`e645803`）。** 規則の多い長い入力では、`xhigh` の thinking が出力の枠を使い切ります。
   - 出力の上限は、まず 16,000 から 64,000 にしました（密な入力では 16,000 では足りなかったため）。
   - それでも `plan-26` の `m`（要求の大きさ約 83KB）は 3 回中 2 回、`l`（約 202KB）は 3 回とも `max_tokens` 64,000 に届き保存できませんでした。
   - `max_tokens` を 128,000 にすると `l` も通りましたが枠の 98% を使い時間は 405 秒でした。`high`（`max_tokens` 64,000）にすると `l` の規則 216 件中 77 件を `end_turn` のまま黙って落としました。
   - そこで入力の上限を 256KiB から 48KiB に下げ、`max_tokens` を 128,000 にしました。決めたときに 48KiB 以下の入力で一番多かった出力は約 46,000 Token で枠の約 36% でした（`plan-26-haiku-budget-measure-20261122/`）。その後の全件の記録では 48KiB 以下の最大は 60,726 Token（枠の 47%）、別の版の記録では 70,409 Token です。
4. **相対の期間の誤りは、effort ではなく Schema の直しで消えた。** `xhigh` でも相対の期間を 3 割ほど `relative` にしない誤りがありましたが、原因は Schema のキーの順でした。直した後は `xhigh` で対象の入力を呼んで 30 回中 30 回通り、`high` の全 33 件でも相対の期間の誤りは出ていません（`plan-10-claude-haiku-5-5-boundary-key-order-20261122.md`）。
5. **`xhigh` を下げるかは決めていない（2026-11-23）。** 全 33 件を 1 回ずつ比べた結果は次のとおりです（`all-claude-haiku-5-5-{high,medium}-x1-effort-20261123/`）。費用は `medium` で約 66% 減りますが、1 回ずつなので品質が劣るかどうかはまだ言えません（なお、後続の確認で `medium` は採らない前提でバッチ化を検討しています。[batch-requests.md](../proposals/batch-requests.md#1-背景)）。

   | effort | 期待外れ | 費用の見積もり | 最長 |
   | --- | ---: | ---: | ---: |
   | `xhigh` | 1 | 約 $0.104 | 160 秒 |
   | `high` | 2 | 約 $0.054 | 64 秒 |
   | `medium` | 2 | 約 $0.035 | 51 秒 |

## `contents`（Topic・Entityの作成）

### `gpt-6-luna`：`medium`

表の値は `medium` で、ほかの effort とは比べていません。崩れ方（活動の行が対象そのものの直接対象を奪う）には指示文の直しで対処しました（`contents-gpt-6-luna-claude-haiku-5-5-20261123.md`）。

### `claude-haiku-5-5`：`medium`（`73033db`）

1. **費用のほとんどが `xhigh` の思考だった。** `contents` で Haiku の 1 回あたりの出力は luna の 4.1 倍で、費用の見積もりの 88% が思考でした。指示文はもうキャッシュから読んでいるのでキャッシュではほとんど減らせません（`haiku-cost-20261123.md`）。
2. **先に基準を決めて比べた。** `contents` の全 23 件を `medium` と `xhigh` で 5 回ずつ（各 115 回）呼びました。「`medium` の critical な崩れが `xhigh` より 2 件以上多ければ `medium` にしない」と先に決めてから比べました。崩れには機械の不合格・意味の判定の critical・保存できない応答・中身のない応答を数えます。

   | effort | critical な崩れ | 費用の見積もり | 最長 |
   | --- | ---: | ---: | ---: |
   | `medium` | 2 | 約 $0.102 | 36 秒 |
   | `xhigh` | 2 | 約 $0.417 | 177 秒 |

3. 崩れの数が同じで費用が約 76% 少ないため、`contents` だけ `medium` にしました。このときは表に `contents` 専用の effort の欄を足し（`73033db`）、今は表の組が 4 つの段階の effort をそれぞれ持つ形です（`0b791fb`）。
4. 崩れの質は違います。`xhigh` の 2 件はどちらも中身のない応答で保存の検証で止まり（やり直すかどうかは呼び出し側が決めます）、`medium` の 2 件（報告者に直接対象を付けた、点検の行を作らなかった）はそのまま保存されます。

## `entity`（同一性判断）

### `gpt-6-luna`：`medium`

表の値は `medium` です。2026-11-23 に次のように確かめました（`entity-gpt-6-luna-claude-haiku-5-5-20261123.md`）。指示文はこの日に 2 か所直しています（`4958784`：所属や役職の食い違いの文、名前のない文にある区別の事実の文）。

- 1 つ目の直しの後の版（指紋 `6973a6b0`）で難しい入力（`entity-06`・`14`・`15`・`16`・`19`）を `high` で 10 回ずつ呼ぶと期待外れは 50 回中 3 回（`entity-06` のまとめすぎ 1 回、`entity-14` の分けすぎ 2 回）、同じ版の `medium` は 50 回中 5 回（`entity-06` のまとめすぎ 2 回、`entity-16` の番号の大きい候補 1 回、`entity-19` の分けすぎ 2 回）で、誤りの種類も違い回数が少ないため `high` を採るほどの差とは見ていません（`entity-luna-high-x10-hard-20261123/`・`entity-both-medium-x10-20261123/`）。`entity-06` のまとめすぎは effort ではなく 2 つ目の直しで 40 回中 7 回から 0 回になりました。
- 今の版（指紋 `a67fed03`）で全 24 入力を 10 回ずつ（240 回）呼んで期待外れは 1 回でした（`entity-14` の分けすぎ）。別の対象をまとめる誤りは 0 回です（`entity-both-medium-x10-passage-20261123/`）。

### `claude-haiku-5-5`：`medium`

- それまでの `xhigh` は `plan` の評価で決めた組の既定で、`entity` で比べて決めた値ではありませんでした。
- 2026-11-23 に `entity` は Haiku を `medium` で評価すると決めました。今の版（指紋 `a67fed03`）で全 24 入力を 10 回ずつ（240 回）呼んだ結果は期待外れ 3 回（`entity-19` の分けすぎ 2 回、`entity-11` で新しい名前から装置番号が落ちた 1 回）、別の対象をまとめる誤りは 0 回でした（`entity-both-medium-x10-passage-20261123/`）。
- 1 つ目の直しの後の版（指紋 `6973a6b0`）では同じ 24 入力で両方を比べられ、`xhigh` は 72 回中 0 回、`medium` は 240 回中 3 回でした（`entity-both-default-x3-final-20261123/`・`entity-both-medium-x10-20261123/`）。今の版の `xhigh` の記録はなく回数が違うため `medium` が劣るかどうかはまだ言えません。
- 同じ版（`6973a6b0`）での 1 回あたりの中央値は出力が `xhigh` 227 Token・`medium` 158 Token、時間が `xhigh` 1.95 秒・`medium` 1.61 秒で、入力が小さいためどちらでも費用は小さいです。
- 別の対象をまとめる誤りが出なかったため `entity` を `medium` にし、同じときに表を段階ごとの effort を持つ形にして Haiku は `plan` だけを `xhigh` にしました（`0b791fb`）。

### 前の `profile` 段階

`2f06248` より前には Entity のプロフィールを作る `profile` 段階がありました。Haiku の `high`・`medium` で 1 回ずつ呼んだ記録だけがあり（`all-claude-haiku-5-5-*-x1-effort-20261123/`）、その段階はもうありません。

## `claim`（訂正と撤回の調査）

両方の組とも `medium` です。2026-11-23 に、下の 1 文を足す前の指示文（指紋 `fb663905`）で 11 入力を各条件 10 回ずつ呼びました（`claim-gpt-6-luna-claude-haiku-5-5-20261123.md`）。

| 組・effort | 期待外れ | 出力の中央値 | 時間の中央値 |
| --- | ---: | ---: | ---: |
| luna `medium` | 4/110（`claim-05`） | 107 Token | 2.0 秒 |
| luna `high` | 7/110（`claim-05`） | 116 Token | 1.8 秒 |
| Haiku `medium` | 10/110（`claim-04`） | 178 Token | 1.7 秒 |
| Haiku `high` | 0/110 | 297 Token | 2.4 秒 |
| Haiku `xhigh` | 0/110 | 405 Token | 2.8 秒 |

- luna の `claim-05` は、どれを撤回したのか特定できない 2 件の候補の片方を `withdraws` に決め打ちする重い誤りで、`high` で増えたため effort では直りません。
- Haiku の `medium` の `claim-04` は値が食い違うだけの候補を `outside` ではなく `indeterminate` にする誤りで 10 回とも出ました（`high` と `xhigh` では出ません。前の記録 `all-claude-haiku-5-5-*-x1-effort-20261123/` の `medium` の 1 回の期待外れも同じ `claim-04` でした）。
- この結果から Haiku の `claim` を一度 `high` にしました（110 回の費用の見積もりは `medium` 約 $0.014・`high` 約 $0.020・`xhigh` 約 $0.028 でどれも小さいです）。
- 続けて指示文に「当てはまる候補が複数あり、文面がどれかを決めないときは、1 つを選ばずにすべて `indeterminate` にする」1 文を足しました（指紋 `c47347d2`）。luna の `medium` の `claim-05` は 40 回中 24 回から 40 回中 4 回に減り、ほかの 10 入力は 10 回ずつ全部通りました（`claim-luna-medium-x10-target-H*-20261123/`）。
- この 1 文の後は Haiku の `medium` も 110 回すべて通り `claim-04` のずれも出なかったため（`claim-claude-haiku-5-5-{high,medium}-x10-target-H-20261123/`）、`high` と合格の数が同じ Haiku の `claim` を `medium` に戻しました。
- luna は `high` で良くならなかったので `medium` のままです。

## まだ決めていないこと

1. **Haiku の `plan` の effort。** `medium` にすると費用が約 66% 減りますが、全件での比較は 1 回ずつしかありません（一方、7 入力×10 回の確認では不合格が増えたため、バッチ化による費用削減を優先検討しています。[batch-requests.md](../proposals/batch-requests.md#1-背景)）。
2. **luna の `claim-05` の決め打ちの残り。** 指示文の直しの後も 40 回中 4 回残っています。
3. **luna の `contents` の effort。** `medium` 以外と比べていません。
