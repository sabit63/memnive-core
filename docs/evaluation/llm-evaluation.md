# LLM 評価とモデル設定

`core` が持つ 3 段階の指示文（プロンプト）を実際の LLM で評価するための基準・実行手順（`prompt_eval`）と、評価結果から決めた 2 モデル（`gpt-6-luna`・`claude-haiku-5-5`）の effort・入出力上限の根拠をまとめます。

- **関連文書**: 95 項目・125 入力のテスト項目一覧と指示文対応表は [プロンプトのテスト項目一覧](prompt-tests.md)、3 段階の入出力・検証仕様とバッチ送信は [知識グラフ構築パイプラインとAPI部品](../design/knowledge-pipeline.md)、検索・Embedding 閾値の評価は [検索・Embedding 評価ガイド](search-and-embedding.md) を参照してください。

この文書の数値は `llm::tests::prompt_eval::record` で実際に呼んだ記録から取っています。記録と分析は `reports/` に置きますが、`reports/` は `.gitignore` で除外しているためリポジトリには含まれません。本文中の記録フォルダー名は手元で参照するための名前です。「期待外れ」は、機械の期待に合わなかったか保存できなかった応答の数を指します。

## 目次

- [評価の対象と範囲](#評価の対象と範囲)
- [現行のモデル設定と共通の決め事](#現行のモデル設定と共通の決め事)
  - [現行の固定設定](#現行の固定設定)
  - [共通の決め事](#共通の決め事)
- [段階ごとのモデル設定の決定経緯](#段階ごとのモデル設定の決定経緯)
  - [`plan`（Claim抽出）](#planclaim抽出)
  - [`contents`（Topic・Entityの作成）](#contentstopicentityの作成)
  - [`entity`（同一性判断）](#entity同一性判断)
- [判定の決まり](#判定の決まり)
- [`prompt_eval` の走らせ方](#prompt_eval-の走らせ方)
  - [コマンド例](#コマンド例)
  - [環境変数](#環境変数)
  - [呼出し数・記録・再開・分析](#呼出し数記録再開分析)
- [未決事項・残課題](#未決事項残課題)

---

## 評価の対象と範囲

- **対象**：3 つの段階（Claim 抽出 `plan`、Topic・Entity 作成 `contents`、同一性判断 `entity`）の、1 回の呼出しにおける「指示文・入力の本文・応答の Schema → モデルの応答」です。`core` の表にある 2 つの組（`gpt-6-luna` と `claude-haiku-5-5`）で確かめます。
- **対象に含めるもの**：応答が `core` の保存時の検証を通る形かどうか。形の合わない応答は保存できないため、指示文の出来の一部として扱います。
- **対象外**：DB への保存の流れ、Vector、検索、削除、再開、複数の呼出しをつないだ後の結果です。
- **既存の単体テストとの違い**：[`llm/tests/contract.rs`](../../crates/memnive-core/src/llm/tests/contract.rs) や [`llm/tests/markdown.rs`](../../crates/memnive-core/src/llm/tests/markdown.rs) はモデルを呼ばずに Schema・指示文・入力・検証の形の一致を確かめます。`prompt_eval` は実際の応答の中身を確かめます。
- **テスト項目と入力データ**：全 95 項目・125 入力の仕様は [プロンプトのテスト項目一覧](prompt-tests.md)、入力全文は [`crates/memnive-core/prompt-cases/`](../../crates/memnive-core/prompt-cases)（型と静的検証は [`prompt_cases.rs`](../../crates/memnive-core/src/llm/tests/prompt_cases.rs)）、指示文と応答 Schema は [`crates/memnive-core/src/llm/prompts/`](../../crates/memnive-core/src/llm/prompts) にあります。

---

## 現行のモデル設定と共通の決め事

### 現行の固定設定

[generation.rs](../../crates/memnive-core/src/api/generation.rs) の `GPT_6_LUNA`・`CLAUDE_HAIKU_55` の値です（送り方の規則は [生成の要求](../design/knowledge-pipeline.md#生成の要求)）。

| 段階 | `gpt-6-luna` の effort | `claude-haiku-5-5` の effort | `gpt-6-luna` の入力上限 | `claude-haiku-5-5` の入力上限 | 決め方 |
| --- | --- | --- | ---: | ---: | --- |
| `plan` | `medium` | `xhigh` | 128KiB | 48KiB | 両方の組とも、effort を比べる評価で決めた |
| `contents` | `medium` | `medium` | 256KiB | 48KiB | Haiku は `medium` と `xhigh` を比べて決めた。luna は比べていない |
| `entity` | `medium` | `medium` | 256KiB | 48KiB | 両方の組とも `medium` で評価して決めた。luna は `high` とも一部で比べた |

Haiku は `plan` だけを `xhigh` にし、ほかを `medium` にしています。全段階共通の主な仕様は `claude-haiku-5-5` が `max_tokens: 128,000`（`gpt-6-luna` は `max_completion_tokens` 非送信で API 任せ）、応答サイズ上限 16MiB・タイムアウト 600 秒、接続確認（`probe`）は `plan` の要求・effort で送信です。thinking・キャッシュ・サンプリング設定を含む要求仕様の正本は [生成の要求](../design/knowledge-pipeline.md#生成の要求) を参照してください。

### 共通の決め事

- **組は 2 つに限ります。** 指示文の出来は指示文とモデルの組でしか評価できないため、`core` の表（`GenerationModel`）に入れた組だけを呼びます（`ac10e8a`、[生成の接続先は表の組だけ](../design/knowledge-pipeline.md#生成の接続先は表の組だけ)）。この 2 つのモデルを選んだ理由は、調べた範囲のコミットと `reports/` の記録には見つかりませんでした。
- **effort は組ごとに固定します。** 呼び出し側からは変えられません。評価のときだけ `MEMNIVE_PROMPT_EVAL_EFFORT` で上書きできます（`7517eb5`）。
- **段階ごとに値を変えるのは、必要が出たところだけです。** effort は表の組が 3 つの段階の値をそれぞれ持ちます。入力の上限は、組の値と段階ごとの上書き（luna の `plan`）だけを持ちます。
- **入力の上限の物差し。** 指示文・入力の本文・応答の Schema の UTF-8 バイト数の合計です。組の上限を超える評価の入力は、その組では呼ばずに飛ばします（`e645803`）。

---

## 段階ごとのモデル設定の決定経緯

### `plan`（Claim抽出）

#### `gpt-6-luna`：`medium`・入力の上限 128KiB

1. **`medium` に決めた（2026-11-22）。** `plan` の 32 件を `medium` と `high` で 1 回ずつ比べました。1 回目の期待外れは `medium` 2 件・`high` 4 件で、出力も `medium` のほうが少なかったため `medium` にしました（`plan-gpt-6-luna-medium-x3-20261122/`・`plan-gpt-6-luna-high-x1-20261122/`）。`medium` の 3 回では 7/96 で、残った誤り（`plan-07`・`plan-21`・`plan-24`）は `high` でも同じように出たため、effort ではなく指示文の側で直しました。
2. **全件を `high` でも確かめた（2026-11-23）。** Schema のキー順を直した後の全件で `medium` 1 件（`plan-26/l`）、`high` 0 件でした。35 件の出力合計は `high` が `medium` の約 2 倍でした。`high` は `plan-26/l` で 216 件全部を拾い 270 秒かかりましたが、`medium` の `plan-26/l` は 216 件中 12 件で途中で止まり 52 秒で終わっています（`plan-gpt-6-luna-high-x1-kind-first-20261123/`）。
3. **入力の上限を `plan` だけ 128KiB にした（`b0ba21f`）。** 約 200KiB の入力で「前の方だけを抽出して止まる」「文書ごとに 1 件にまとめる」「Claim を 1 件も出さない」といった崩れが出ました。終了は `stop` で保存もできるため保存時検証では見つかりません。`plan-26/l`（36 の手順書・約 197KiB）では `medium` で 17 回中 13 回崩れました（前日は 3 回とも完走）。形の違う `plan-27`〜`plan-30` を約 60・120・200KiB で評価すると、止まる崩れは約 200KiB のときだけで、約 127KiB 以下ではどの形でも出ませんでした。`plan-26/l` はこのときにケースから外しました。
   - `high` にすると崩れは減りました（`plan-27`〜`plan-29` の `l` で 9 回中 3 回 → 9 回中 1 回）が、なくなりませんでした。そこで effort は `medium` のままにして上限を下げました（`plan-long-inputs-gpt-6-luna-20261123.md`）。
   - ほかの段階は 256KiB のままです。作り直しの組のように全部を 1 回で送る入力が収まらなくなるためです。
4. 上限を下げた後の全件（42 回）で途中で止まる崩れは出ていません。長い文書の段落をまとめる、または落とす崩れ（`plan-28`）は上限の内側でも残っています。

#### `claude-haiku-5-5`：`xhigh`・入力の上限 48KiB・`max_tokens` 128,000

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
   - それでも `plan-26` の `m`（約 81KiB／要求の大きさ約 83KB）は 3 回中 2 回、`l`（約 197KiB／要求約 202KB）は 3 回とも `max_tokens` 64,000 に届き保存できませんでした。
   - `max_tokens` を 128,000 にすると `l` も通りましたが枠の 98% を使い時間は 405 秒でした。`high`（`max_tokens` 64,000）にすると `l` の規則 216 件中 77 件を `end_turn` のまま黙って落としました。
   - そこで入力の上限を 256KiB から 48KiB に下げ、`max_tokens` を 128,000 にしました。決めたときに 48KiB 以下の入力で一番多かった出力は約 46,000 Token で枠の約 36% でした（`plan-26-haiku-budget-measure-20261122/`）。その後の全件の記録では 48KiB 以下の最大は 60,726 Token（枠の 47%）、別の版の記録では 70,409 Token です。
4. **相対の期間の誤りは、effort ではなく Schema の直しで消えた。** `xhigh` でも相対の期間を 3 割ほど `relative` にしない誤りがありましたが、原因は Schema のキー順でした。直した後は `xhigh` で対象の入力を呼んで 30 回中 30 回通り、`high` の全 33 件でも相対の期間の誤りは出ていません（`plan-10-claude-haiku-5-5-boundary-key-order-20261122.md`）。
5. **`xhigh` を下げるかは未決（2026-11-23）。** 全 33 件を 1 回ずつ比べた結果は次のとおりです（`all-claude-haiku-5-5-{high,medium}-x1-effort-20261123/`）。費用は `medium` で約 66% 減りますが、全件比較は 1 回ずつで品質差はまだ結論づけていません（後続の 7 入力×10 回の確認で不合格が増えたため、`medium` は採らない前提とし、費用削減策としてバッチ送信を先に実装しました。`xhigh` と `high` の比較は次の項目です。[バッチ生成](../design/knowledge-pipeline.md#バッチ生成)）。

   | effort | 期待外れ | 費用の見積もり | 最長 |
   | --- | ---: | ---: | ---: |
   | `xhigh` | 1 | 約 $0.104 | 160 秒 |
   | `high` | 2 | 約 $0.054 | 64 秒 |
   | `medium` | 2 | 約 $0.035 | 51 秒 |
6. **`high` には下げなかった（2026-12-27）。** 今の指示文（指紋 `9372dd4f`）で `high` と `xhigh` を比べました（`p1-2-final/`）。出力は半分以下になりますが、理由・経緯・採られなかった案を決定の Claim に束ねる規則が `high` では保てないため、`xhigh` のままにしました。
   - **`plan-03`・`13`・`21` を 10 回ずつ**：期待外れは `plan-03` だけで、`high` 2 回・`xhigh` 2 回でした（どちらも、並んだ Claim から共通の文脈が落ちる形）。
   - **18 入力を `high` で 3 回ずつ**：全入力が 3 回中 2 回以上で通り、1 回だけの期待外れは 54 回中 4 回でした。
   - **48KiB 以下の `plan` の全 56 入力を 1 回ずつ**：機械の検査の期待外れは `high` 2 件・`xhigh` 1 件でした。出力は `high` が約 14.5 万 Token、`xhigh` が約 31.5 万 Token、合計の時間は 596 秒と 1,248 秒です。
   - **`plan-32` の 3 入力**：束ねずに別の Claim を重ねた回は、`high` が 18 回中 11 回、`xhigh` が 12 回中 1 回でした。`decision-en` は `high` で 6 回中 5 回です。

### `contents`（Topic・Entityの作成）

#### `gpt-6-luna`：`medium`

表の値は `medium` で、ほかの effort とは比べていません。崩れ方（活動の行が対象そのものの直接対象を奪う）には指示文の直しで対処しました（`contents-gpt-6-luna-claude-haiku-5-5-20261123.md`）。

#### `claude-haiku-5-5`：`medium`（`73033db`）

1. **費用のほとんどが `xhigh` の思考だった。** `contents` で Haiku の 1 回あたりの出力は luna の 4.1 倍で、費用の見積もりの 88% が思考でした。指示文はキャッシュから読んでいるためキャッシュではほとんど減らせません（`haiku-cost-20261123.md`）。
2. **先に基準を決めて比べた。** `contents` の全 23 件を `medium` と `xhigh` で 5 回ずつ（各 115 回）呼び、「`medium` の critical な崩れが `xhigh` より 2 件以上多ければ `medium` にしない」と事前に決めて比べました。崩れには機械の不合格・意味の判定の critical・保存できない応答・中身のない応答を数えます。

   | effort | critical な崩れ | 費用の見積もり | 最長 |
   | --- | ---: | ---: | ---: |
   | `medium` | 2 | 約 $0.102 | 36 秒 |
   | `xhigh` | 2 | 約 $0.417 | 177 秒 |

3. 崩れの数が同じで費用が約 76% 少ないため、`contents` を `medium` にしました。このとき表に `contents` 専用の effort 欄を足し（`73033db`）、現在は表の組が 3 つの段階の effort をそれぞれ持つ形です（`0b791fb`）。
4. 崩れの質は異なります。`xhigh` の 2 件はどちらも中身のない応答で保存の検証で止まり（やり直すかは呼び出し側が判断）、`medium` の 2 件（報告者に直接対象を付けた、点検の行を作らなかった）はそのまま保存されます。

### `entity`（同一性判断）

#### `gpt-6-luna`：`medium`

表の値は `medium` です。2026-11-23 に次のように確かめました（`entity-gpt-6-luna-claude-haiku-5-5-20261123.md`）。指示文はこの日に 2 か所直しています（`4958784`：所属や役職の食い違いの文、名前のない文にある区別の事実の文）。

- 1 つ目の直しの後の版（指紋 `6973a6b0`）で難しい入力（`entity-06`・`14`・`15`・`16`・`19`）を `high` で 10 回ずつ呼ぶと期待外れは 50 回中 3 回（`entity-06` のまとめすぎ 1 回、`entity-14` の分けすぎ 2 回）、同じ版の `medium` は 50 回中 5 回（`entity-06` のまとめすぎ 2 回、`entity-16` の番号の大きい候補 1 回、`entity-19` の分けすぎ 2 回）でした。誤りの種類も違い回数が少ないため `high` を採るほどの差とは見ていません（`entity-luna-high-x10-hard-20261123/`・`entity-both-medium-x10-20261123/`）。`entity-06` のまとめすぎは effort ではなく 2 つ目の直しで 40 回中 7 回から 0 回になりました。
- 今の版（指紋 `a67fed03`）で全 24 入力を 10 回ずつ（240 回）呼んで期待外れは 1 回でした（`entity-14` の分けすぎ）。別の対象をまとめる誤りは 0 回です（`entity-both-medium-x10-passage-20261123/`）。

#### `claude-haiku-5-5`：`medium`

- それまでの `xhigh` は `plan` の評価で決めた組の既定で、`entity` で比べて決めた値ではありませんでした。
- 2026-11-23 に `entity` は Haiku を `medium` で評価すると決めました。今の版（指紋 `a67fed03`）で全 24 入力を 10 回ずつ（240 回）呼んだ結果は期待外れ 3 回（`entity-19` の分けすぎ 2 回、`entity-11` で新しい名前から装置番号が落ちた 1 回）、別の対象をまとめる誤りは 0 回でした（`entity-both-medium-x10-passage-20261123/`）。
- 1 つ目の直しの後の版（指紋 `6973a6b0`）では同じ 24 入力で両方を比べられ、`xhigh` は 72 回中 0 回、`medium` は 240 回中 3 回でした（`entity-both-default-x3-final-20261123/`・`entity-both-medium-x10-20261123/`）。今の版の `xhigh` の記録はなく回数が違うため `medium` が劣るかどうかはまだ言えません。
- 同じ版（`6973a6b0`）での 1 回あたりの中央値は出力が `xhigh` 227 Token・`medium` 158 Token、時間が `xhigh` 1.95 秒・`medium` 1.61 秒で、入力が小さいためどちらでも費用は小さいです。
- 別の対象をまとめる誤りが出なかったため `entity` を `medium` にし、同じときに表を段階ごとの effort を持つ形にして Haiku は `plan` だけを `xhigh` にしました（`0b791fb`）。

> [!NOTE]
> `2f06248` より前には Entity のプロフィールを作る `profile` 段階がありました。Haiku の `high`・`medium` で 1 回ずつ呼んだ記録だけが残っています（`all-claude-haiku-5-5-*-x1-effort-20261123/`）が、その段階は廃止済みです。

---

## 判定の決まり

[プロンプトのテスト項目一覧](prompt-tests.md) の各表で使う判定記号と採点ルールです。

- **判定の方法**：表の「機」は機械で判定できる検査、「読」はレビュー担当が入力と応答を全文で比べて判定する検査、「機＋読」は形・参照・日時を機械で確かめ、意味（どの主張を表すか、帰属や条件が保たれているか）を全文で確かめる検査です。レビューの観点（`review`）はモデルには渡しません。
- **機械の期待の照合**：ケースの `expect` には機械で判定できる点だけを書きます。書いていない点は機械では判定しません。
  - Claim と Entity は、`about`・`name` に書いた文字列をすべて含むもので探します（言い換えに左右されないよう固有の名前や識別子だけを書きます）。見つかったもののうち 1 件でも条件をすべて満たせば合格です（同じ名前を含む活動の Entity「北星K2の設定のバックアップ」などが別にあっても不合格にしません。一方、同じ対象が複数の行に割れるとどの行も条件を満たさなくなり不合格になります）。
  - 対象そのものの行に限って確かめたいとき（部分や活動の行が同じ名前を含むとき）は、Entity の期待に `name` の代わりに `nameIs` を書き、名前がそのどれかと完全に一致する行だけを探します（呼び方の揺れで不合格になったときは `nameIs` に候補を足します）。
  - `entity` の段階の `name` の期待は許す名前の一覧で、応答の `name` がそのどれかと完全に一致すれば合格です。
  - `plan` の期待の Claim は、それぞれ別の応答の Claim に割り当てます（余分な応答の Claim 自体は不合格にせず、2 つの主張を 1 件にまとめた誤りを通さないため）。
  - 割りすぎを確かめる項目（`plan-32`〜`plan-34`）だけ、`plan` の期待に上限を書きます。`maxContaining` は、`about` の文字列をすべて含む応答の Claim が `max` 件以下であることを確かめます。同じ発言の理由・数値・却下案を、それを含む Claim とは別の Claim に重ねて出す誤りを捉えます。原文が複数の主張の理由として述べる文字列は、その主張の数まで認めます（`plan-32/decision-*` の却下案は決定と方針の両方に掛かるので2件）。`maxClaims` は応答の Claim の総数の上限です。
  - `contents` の別名は [別名の判定規則](prompt-tests.md#contents--27-項目30-入力) に従い、主名と同じ行で照合します。誤帰属を調べる場合は、必要な別名と全行の別名総数を組み合わせます。特定の語の混入だけを調べる場合は `absentAliases` を使います。
  - `contents` の期待の `absentEntities` は、文字列をすべて含む名前の Entity がないことを確かめます。数量や、Claim の決定・判断を言い換えただけの名詞句を Entity にする誤りを捉えます。裸の数字は番号付きの識別子にも当たるため、入力の識別子と重ならない文字列を書きます。
- **重大度の基準**
  - **C（Critical）**：その応答を保存できない。対象・否定・時点・成立状態が大きく変わる。誤った操作につながる条件や例外が抜ける。
  - **N（Non-critical）**：軽い省略や、読みやすさの問題。
  - **許容**：意味が同じ言い換え、JSON のキー順、指示が順序を指定していない配列の並び、根拠のある分け方の違い。特定の正解文との一致は合格の条件にしません。
- **順序と重複**：`plan.memoryIds` は主発言が先頭です。同じ参照配列の中で ID の重複を検査します。同じ `cN` は複数の Topic や Entity から参照できます。`entity` はプロフィールを 1 つ選ぶか、新しい名前を返します。
- **◇（モデル差の観察目印）**：2 つのモデルの差を観察する項目の目印です。`core` は OpenAI には元の Schema を `strict: true` で渡し、Anthropic には文字数・数の範囲（`multipleOf` を含む）・`maxItems`・2 以上の `minItems` を外した Schema を渡します。呼出しの失敗、応答の契約違反、内容の欠落は分けて記録します。Provider が返した終了理由（`stopReason`）も記録するため、OpenAI の `length` や Anthropic の `max_tokens` で終わったかを見分けられます。
- **入力の作り方**：入力本文は公開 API `lease_llm_requests` と同じ形式の Markdown にします。`prepare_llm_input` は共通の入力準備処理を呼ぶ `#[cfg(test)]` の内部ヘルパーです。`contents` 以降は正しい固定の入力を直接渡します。`plan` の `observedAt` は `Asia/Tokyo` の現地時刻を時差なしで渡します。`contents` の入力には Claim が 1 件以上あります。
- **どの応答にも掛ける検査**：両モデルの全項目に、元の Schema と段階ごとの保存時検証を適用します。共通の `common-01`（形）・`common-04`（ID）・`common-05`（長さ）の機械検査も各段階に応じて掛け、表にある項目固有の条件を加えて判定します。`entity` は選択した `profileId` が入力にあることと、新しい場合の `name` が比較元に現れることを検査します。
- **区切りの決まり**：各回では、その回に渡された本文が支える実質的な主張をすべて出します。条件があることだけが見えていればそこまでを出し、指示対象が見えない条件・例外・状態は未解決の参照を保って表せる範囲で出します。同じ回に見える独立した主張も出します（[Claim抽出（`plan`）](../design/knowledge-pipeline.md#1-claim抽出plan)）。`plan-13`〜`plan-16` と `plan-25` がこれを確かめます。この 5 項目の結果は、区切りの直前を「読むだけの文脈」として付けるかどうかを決める材料にもなります。
- **繰り返し**：同じ入力を複数回呼び、項目ごとに一番重い重大度と各回の内訳を記録します。1 回の結果と、繰り返したときの安定性は分けて書きます。

---

## `prompt_eval` の走らせ方

入口は、ふだんは走らないテスト `llm::tests::prompt_eval::record` です（[`prompt_eval.rs`](../../crates/memnive-core/src/llm/tests/prompt_eval.rs)）。設定は環境変数で渡します。実際に呼ぶと API 費用が掛かるため、既定では呼びません（`list` モード）。

### コマンド例

まず呼ばずに、対象の入力、モデルごとの effort、これから行う呼出しの数を確かめます。
`list` は `<OUTPUT>/requests.jsonl` に、これから呼ぶ入力×モデル×回ごとに、送信予定の入力と記録用の fingerprint/hash を 1 行ずつ書き出します。入力上限を超える組は含めず、モデルや API キーにはアクセスしません。

```sh
MEMNIVE_PROMPT_EVAL_OUTPUT="$PWD/reports/entity-medium" \
MEMNIVE_PROMPT_EVAL_CASES=entity \
cargo test --offline -p memnive-core --lib llm::tests::prompt_eval::record -- --ignored --exact --nocapture
```

実際に呼ぶときは、`MEMNIVE_PROMPT_EVAL_MODE=record` を足し、呼ぶ組の API キーを環境変数に入れておきます。

```sh
MEMNIVE_PROMPT_EVAL_OUTPUT="$PWD/reports/entity-medium" \
MEMNIVE_PROMPT_EVAL_CASES=entity \
MEMNIVE_PROMPT_EVAL_MODE=record \
cargo test --offline -p memnive-core --lib llm::tests::prompt_eval::record -- --ignored --exact --nocapture
```

### 環境変数

| 環境変数 | 意味 | 既定 |
| --- | --- | --- |
| `MEMNIVE_PROMPT_EVAL_OUTPUT` | 記録を置くフォルダーです。なければ作ります。 | 必須 |
| `MEMNIVE_PROMPT_EVAL_MODE` | `list` は呼ばずに対象と呼出し数を表示します。`record` は呼んで記録します。 | `list` |
| `MEMNIVE_PROMPT_EVAL_MODELS` | 呼ぶ組です。`gpt-6-luna`・`claude-haiku-5-5` をカンマで区切ります。 | 両方 |
| `MEMNIVE_PROMPT_EVAL_EFFORT` | 選んだ組の effort を全段階で上書きします。`low`・`medium`・`high`・`xhigh`・`max` を指定できます。 | `gpt-6-luna` は `medium`、`claude-haiku-5-5` は `medium`（`plan` は `xhigh`） |
| `MEMNIVE_PROMPT_EVAL_CASES` | 対象です。カンマ区切りで、段階（`plan`）・共通の全入力（`common`）・項目（`plan-16`）・入力（`plan-16/after`）を書けます。 | 全部 |
| `MEMNIVE_PROMPT_EVAL_REPEATS` | 1 つの入力を 1 つの組で呼ぶ回数です（1〜10）。 | 1 |
| `MEMNIVE_PROMPT_EVAL_MAX_CALLS` | これから行う呼出し数の上限です。超えるときは `list` でも 1 回も呼ばずに止まります。 | 250 |
| `MEMNIVE_PROMPT_EVAL_PARALLEL` | 同時に呼ぶ数です（1〜8）。 | 4 |
| `OPENAI_API_KEY`・`ANTHROPIC_API_KEY` | API キーです。`record` のときに選んだ組の分だけ読みます。記録・表示・エラー文には出しません。 | — |

`MEMNIVE_PROMPT_EVAL_EFFORT` は OpenAI と Anthropic のどちらか 1 つだけを選んだときも使えます。表にない値を指定したときは呼ばずに止まります。

### 呼出し数・記録・再開・分析

- **呼出しの数**：全部の入力（125 件）を 2 つの組で 1 回ずつ評価すると最大 250 回です（`claude-haiku-5-5` の 48KiB 上限を超える 9 件を飛ばすと **241 回**）。入力が組の上限を超える場合は、その組での未記録の呼出しを飛ばします。飛ばした分は `list` の呼出し予定数と `MEMNIVE_PROMPT_EVAL_MAX_CALLS` の判定から外します。段階を指定すると（`plan` など）、その段階の共通の入力も対象に入ります。
- **記録**：1 回の呼出しを 1 つのファイルにします。場所は `<OUTPUT>/<モデル名>/<項目>[.<入力の名前>].<回>.json` です。実際に送った入力の本文、応答の文字列、使用量、判定の結果、レビューの観点が入ります。両方の組で `model.reasoningEffort` にその呼出しの段階で送った effort を入れ、完了した呼出しの `outcome.stopReason` に Provider が返した終了理由の文字列を入れます（文字列が返らなかったときは `null`）。指示文と応答 Schema は `<OUTPUT>/prompts/` に段階ごとに 1 回だけ書きます。
- **再開**：記録が既にある呼出しは呼びません。途中で止めても、同じコマンドで続きから走ります。指示文・Schema・入力・モデルの設定（effort を含む）が記録を作ったときと違っていたら、1 回も呼ばずに止まります（違う条件の結果を混ぜないためです）。条件を変えたら別のフォルダーに記録します。
- **機械の判定**：記録の `checks` に入ります。
  - `saveable`：応答が `core` の保存時の検証を通るかどうかです。公開 API `complete_llm_request` と同じ検証処理で判定します。`save_llm_response` はこの検証・保存処理を呼ぶ `#[cfg(test)]` の内部ヘルパーです。抽出の日付は Memory を保存したときのタイムゾーンを `Asia/Tokyo` に固定して解釈します。
  - `expect`：入力に書いた期待ごとの結果です。通らなかったときは理由が入ります。保存できない応答には判定しません。
- **集計**：`<OUTPUT>/summary.json` と画面の表に出ます。組と入力ごとに、記録の数・失敗した呼出しの数・保存できない応答の数・期待が通らなかった数・期待を判定しなかった数を数えます。組ごと、および組と入力ごとに、上限で飛ばした呼出しの数を `skipped` に残します。飛ばした分の呼出し記録は作りません。
- **意味の判定**：自動では行いません。記録の `semanticStatus` は `not_evaluated` のままです。レビュー担当が、記録の `review`（破ったら重大な点と、許容する違い）を見ながら入力と応答を全文で比べます。
- **結果の置き場と分析**：指定がない限り、`MEMNIVE_PROMPT_EVAL_OUTPUT` は `reports/<段階>-<モデル名>-<effort>-x<回数>-<日付>/` にします。走らせた後は、同じ `reports/` に分析の文書 `reports/<段階>-<モデル名>-<日付>.md` を書きます。分析には条件（モデル・effort・回数・コードの版）、集計（失敗・保存できない応答・期待に合わなかった数・終了理由・Token 数・時間）、期待に合わなかった項目とその原因の見立て、まだしていないことを書きます。`reports/` は `.gitignore` で除外しているためコミットには入りません。
- **注意点**：
  - 応答が途中で切れていたら `outcome.stopReason` を見ます。出力の上限を調べるときは OpenAI の `length` や Anthropic の `max_tokens` で終わったかを確かめます。
  - テストとして走るため、環境変数のプロキシは使いません。

---

## 未決事項・残課題

1. **Haiku の `plan` の effort**：2026-12-27 の比較で `xhigh` のままにしました。`high` は出力が半分以下になりますが、`plan-32` の束ねる規則が崩れます。この規則を `high` でも保てる指示文になれば、下げる余地があります（`medium` は、7 入力×10 回の確認で不合格が増えたため採りません）。
2. **luna の `contents` の effort**：`medium` 以外と比べていません。
3. **上限付近・長文での残課題**：長い文書（`plan-28`）で段落をまとめる、または落とす崩れは入力上限の内側でも残っています。また、`contents` 以降の段階の上限付近（`contents-16` は約 25KB）はまだ確かめていません。
4. **繰り返し回数と意味判定の運用**：既定は 1 回です。全 125 入力を 2 モデルで 3 回ずつ評価すると最大 750 回（Haiku 超過分を除くと 723 回）になるため、`list` で予定数を確認して `MEMNIVE_PROMPT_EVAL_MAX_CALLS` を調整します。意味の判定を人手で行うかレビュー担当エージェントに任せるかは運用ごとに決め、結果はほかの分析と同じく `reports/` に残します。
