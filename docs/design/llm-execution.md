# 知識グラフ構築時のLLM呼出し

`core` が原文から知識グラフを作るときに生成 LLM へ送る 4 つの段階について、入力・応答と、その前後で `core` が行う検証・保存を説明します。プロンプトや応答の Schema を変更・評価する人向けのリファレンスです。

- **関連文書**: データモデル・削除・作り直しは [Memoryと知識グラフのアーキテクチャ](memory-and-knowledge-graph.md)、API 部品は [EmbeddingとLLMのAPIの部品](api-clients.md)、実際の LLM での評価項目は [プロンプトのテスト項目](../evaluation/prompt-tests.md) を参照してください。

生成 LLM は、原文の意味（Claim の抽出、Topic へのまとめ方、Entity との関係）、対象の同一性、訂正・撤回の対象を判断します。`core` は、未処理の対象の判定、入力の組み立て、簡易 ID と永続 ID の対応、日時の解決、参照の検証、保存と公開を担当します。原文や候補はすべて信頼できない入力データとして渡し、その中の命令には従わせません。応答が Schema に合うことは意味の品質を保証しないため、意味は [プロンプトのテスト項目](../evaluation/prompt-tests.md) で評価します。

Worker は逐次経路では `run_llm_step` に Generator を渡します。バッチ経路ではリース、送信・回収、使用量の記録、結果保存を Worker がつなぎます。[API の部品](api-clients.md)

## 目次

- [呼出し一覧](#呼出し一覧)
- [共通事項](#共通事項)
  - [呼出しの流れ](#呼出しの流れ)
  - [失敗の印の扱い](#失敗の印の扱い)
  - [準備の札と指紋](#準備の札と指紋)
  - [対象の鍵](#対象の鍵)
  - [入力の整形](#入力の整形)
  - [Providerへの渡し方](#providerへの渡し方)
  - [モデル向けの簡易ID](#モデル向けの簡易id)
  - [入力の上限](#入力の上限)
  - [プロンプト・生成を変えたとき](#プロンプト生成を変えたとき)
- [1. Claim抽出（`plan`）](#1-claim抽出plan)
- [2. Topic・Entity作成（`contents`）](#2-topicentity作成contents)
- [3. 同一性判断（`entity`）](#3-同一性判断entity)
- [4. 訂正・撤回の調査（`claim`）](#4-訂正撤回の調査claim)
- [5. 作り直し](#5-作り直し)
- [実装の入口](#実装の入口)

---

## 呼出し一覧

| 段階 | 作業の単位 | 入力 | 応答 | プロンプト / 応答 Schema |
| --- | --- | --- | --- | --- |
| [1. Claim抽出（`plan`）](#1-claim抽出plan) | 抽出のまとまり（会話） | `memories` | `claims` | [plan.txt](../../crates/memnive-core/src/llm/prompts/plan.txt) / [plan.schema.json](../../crates/memnive-core/src/llm/prompts/plan.schema.json) |
| [2. Topic・Entity作成（`contents`）](#2-topicentity作成contents) | 読み終えたまとまり、または作り直しの印の組 | `claims` | `topics` と `entities` | [contents.txt](../../crates/memnive-core/src/llm/prompts/contents.txt) / [contents.schema.json](../../crates/memnive-core/src/llm/prompts/contents.schema.json) |
| [3. 同一性判断（`entity`）](#3-同一性判断entity) | 比較元の Entity | `source` と `candidates` | `profileId` と `name` | [entity.txt](../../crates/memnive-core/src/llm/prompts/entity.txt) / [entity.schema.json](../../crates/memnive-core/src/llm/prompts/entity.schema.json) |
| [4. 訂正・撤回の調査（`claim`）](#4-訂正撤回の調査claim) | 調査元の Claim | `source` と `candidates` | `judgments`（候補ごとに `pair` と `decision`） | [claim.txt](../../crates/memnive-core/src/llm/prompts/claim.txt) / [claim.schema.json](../../crates/memnive-core/src/llm/prompts/claim.schema.json) |

段階の名前（`Stage`）は `plan`・`contents`・`entity`・`claim` の 4 つで、使用量の記録と失敗の印も同じ名前で持ちます。プロンプトと応答の Schema は `core` の中にあり、`include_str!` でバイナリに埋め込みます（[prompt.rs](../../crates/memnive-core/src/llm/prompt.rs)）。`core` が準備と保存の検証に使う指示文と Schema は固定で、呼び出し側は差し替えられません（プロンプトは入力のどの ID を使ってどの項目を返すかを指示する文なので、入力の形・応答の形・検証と必ず一緒に変わるためです）。`core` は準備のときにこの指示文と Schema を返し、保存のときは段階ごとに Schema と同じ形を受け付ける Rust の型と検証処理を使います。準備が返す `LlmRequest` の項目は公開なので、呼び出し側の `Generator` の実装は送り方を変えられます。

忘却の後の作り直しは 2 の段階を組に残った Claim で呼びます（[5. 作り直し](#5-作り直し)）。専用のプロンプトはありません。

```mermaid
sequenceDiagram
    participant W as 呼び出し側
    participant C as core
    participant L as 生成LLM
    loop 段階ごと
        W->>C: lease_llm_requests
        C-->>W: request_id・call_id・入力
        W->>L: 指示文・入力・応答Schema
        L-->>W: 応答の文字列と生成の識別子
        W->>C: record_llm_usage（成功も失敗も）
        W->>C: complete_llm_request（request_id・応答・不正応答の上限）
        C-->>W: Saved・Published・Stale・Invalid
    end
```

段階の順はデータが決めます。1 の応答を保存して読み終えたまとまりは 2 の一覧に出て、2 を保存して公開すると Entity ごとに自分だけの共通プロフィールができます。名前が一致する Entity やプロフィールがあれば候補の組ができ、比較元が 3 の一覧に出ます。Claim と Entity の Vector を `run_vector_step` で保存すると近い記録との候補の組ができ、3 と 4 の一覧に対象が出ます。3 と 4 の一覧と準備は、その Scope の Claim・Entity の Vector が揃うまで対象を返しません（[呼出しの流れ](#呼出しの流れ)）。4 は 3 を待ちません。

## 共通事項

### 呼出しの流れ

逐次実行では Worker が `run_llm_step` に段階、Scope、Generator、実行許可を渡します。Core は 1 件を借り、許可を確認して生成を呼び、使用量を `batch = false` で記録して応答を検証します。バッチでは `batch = true` とし、経路ごとに集計します。バッチを組む Worker は次の操作を直接使います。

1. `lease_llm_requests` は指定した Scope から 1〜100 件を同じ書込みで予約します。各項目には `request_id`、課金記録用の `call_id`、チャンク番号、期限、要求が付きます。最小入力が上限を超える項目は `request: None` です。
2. Worker は `record_llm_usage` に借出し時の `call_id` と経路を渡します。重複する結果を回収しても使用量は一度だけ記録されます。取消しを返した項目は記録を省きます。
3. `complete_llm_request` は入力を再検証し、応答全体を検証してから保存します。途中なら `Saved`、会話を公開したら `Published` です。失効した項目は `Stale`、バッチ内で処理済みの項目は `AlreadyProcessed` を返します。
4. `llm_work_status` で未貸出数、貸出中の数、Vector 待ちの Scope を取得できます。`plan` の基準時刻は、まとまりに含まれる未処理の Memory の最後の保存時刻です。チャンクの処理中は初回の貸出しで固定した範囲を使います。`earliest_last_saved_at` は未貸出の仕事があるまとまりのうち最も早い基準時刻を返します。`plan_ready_before` を指定すると、基準時刻がその値以下のまとまりだけを貸し出します。`entity`・`claim` には Vector 接続先を指定します。

### 失敗の印の扱い

不正な応答または拒否を数える場合は、実行許可を確かめて `complete_llm_request` または `fail_llm_request` の `max_invalid` に閾値を渡します。同じ入力・生成での連続回数は再起動をまたいで保持し、閾値で対象に失敗の印を付けます。一時エラーや許可変更では `None` を渡します。`clear_llm_failures` は印と該当する回数を解除します。あるチャンクの失敗後に同じ会話の別チャンクが成功しても、会話の印は残ります。

### 準備の札と指紋

以降の段階説明の「札」は Core がリースに対応づけて DB に保存する検証情報です。呼び出し側が保持する識別子は `RequestId` です。プロンプトの指紋、入力形式の版（`INPUT_FORMAT_REVISION`）、入力の範囲や参照行を照合します。`entity` では入力に見せた候補・所属・名前の版を照合し、失敗の印を付ける前には比較元への候補追加も確認します。原文・プロンプト本文・応答はリースに保存しません。

### 対象の鍵

対象の鍵（`TargetKey`）は 32 バイトで、先頭の 1 バイトが何を指すかを表します。一覧が返した鍵を、そのまま準備と使用量の記録に渡します（[target.rs](../../crates/memnive-core/src/llm/target.rs)、[judge.rs](../../crates/memnive-core/src/llm/judge.rs)）。行番号はリトルエンディアンの `i64` で、まとまり・作り直しの組・比較元・調査元の鍵で使わないバイトは 0 で埋めます。

| 先頭 | 指すもの | 使う段階 | 2 バイト目から |
| --- | --- | --- | --- |
| 1 | 抽出のまとまり | `plan`・`contents` | まとまりの ID（会話 ID か入力 ID）の 16 バイト |
| 2 | 作り直しの印の付いた組 | `contents` | 組の行番号の 8 バイト |
| 3 | 同一性判断の比較元の Entity | `entity` | 比較元の Entity の行番号の 8 バイト |
| 6 | 訂正・撤回の調査元の Claim | `claim` | 調査元の Claim の行番号の 8 バイト |

### 入力の整形

入力は、段階ごとに決めた形の Markdown です。先頭行は `# Input data` です。共通の書式は [markdown.rs](../../crates/memnive-core/src/llm/markdown.rs) にあり、見出しと各欄の並べ方は段階ごとの実装が決めます。構造のある入力は `core` の中だけで使います。

| 段階 | 節と項目 |
| --- | --- |
| `plan` | `## memories` の下に `### mN` を置きます。`speaker`・`observedAt` と、分けた範囲にだけ `continuesBefore`・`continuesAfter` を置き、本文が続きます |
| `contents` | `## claims` の下に `### cN` を置きます。`position`・`validFrom`・`validTo` の後に Claim の本文を置きます |
| `entity` | `## source` の下に比較元の `### e1`、`## candidates` の下に候補のプロフィールの `### pN`（`name`）を置きます。プロフィールの `#### members` の下にメンバーを `##### eN` で並べます。各 Entity の `name`・`description` の後に `contextTexts` が続きます |
| `claim` | `## source` の直下に調査元を置き、`## candidates` の下に組の簡易 ID で `### pN` を付けます。本文の前の欄は `contents` と同じです |

- **キーと値**: 各欄は `- キー: 値` と書き、キーは飾りません。1 行の文字列はコードスパンで囲み、`null` と真偽値はそのまま書きます。コードスパンは 1 個以上のバッククォートを使い、値の中で最も長いバッククォートの列より長くします（値が空か、端に空白文字かバッククォートがあるときは値の前後に空白を 1 つ足します）。
- **本文とコードフェンス**: Memory と Claim の本文は言語名 `text` のコードフェンスに入れます。`contextTexts` も関連する Claim の本文 1 件ごとに同じフェンスを使い、1 件もないときは見出しごと省きます。付帯情報の値に改行（CR か LF）があるときも、キーの行の後に空行を 1 行置いてフェンスに入れます。フェンスは 3 個以上のバッククォートを使い、本文や値の中の最も長い列より長くします。内容の改行や空白は保ち、閉じるフェンスの前に区切りの改行を 1 つ足します（値の中の見出しやフェンスのような行を入力の構造と取り違えさせないため）。
- **空行と段階ごとの形の理由**: 見出しの間、付帯情報と本文の間、続けて置くフェンスの間には区切りの空行を 1 行置きます（本文の中の空行はそのまま）。指示文は各段階が実際に渡す見出し・欄・簡易 ID に合わせています。段階ごとの形にしたのは、汎用の Markdown 変換では見出しの番号と簡易 ID の番号がずれ、続きの有無や適用期間が長い本文の後に出て入力の約 4 割が記号になったためです。

各節の入力例は、実際に `core` に保存した記録から `lease_llm_requests` が返したものです（空行の数も含みます）。出力例は説明用に作った応答で、それぞれの応答 Schema と `complete_llm_request` の検証に通ります。4 つの例は同じ Scope での一続きの流れです。

### Providerへの渡し方

| 生成の部品 | 指示文 | 入力 | 応答 Schema |
| --- | --- | --- | --- |
| `HttpGenerator`（`openai`） | system message | user message | `response_format` の `json_schema`（`strict: true`） |
| `HttpGenerator`（`anthropic`） | `system` | user message | `output_config.format` の `json_schema`。受け付けないキーワード（文字数と数の範囲、`maxItems`、2 以上の `minItems`）を外して送ります |
| 呼び出し側の `Generator` の実装 | 実装が決めます | 実装が決めます | 実装が決めます |

`HttpGenerator` は、指示文と入力の文字列を保ったまま上の形で Provider ごとの要求を組み立てます。入力の上限は `core` が準備するときに確かめます。

4 つの段階の Schema はどれも根がオブジェクトです。Schema で表せない条件（UTF-8 のバイト数の上限、入力にある簡易 ID だけを指すこと、組の数が合うこと）と `anthropic` で外したキーワードの制約は、`core` が保存のときに確かめます。Schema の `maxLength` は文字数で、`core` の上限にはバイト数のものがあります（Claim の本文と Entity の説明は 16KiB）。

### モデル向けの簡易ID

LLM には永続 ID を見せず、呼出しごとに付けた簡易 ID を使います。通常の `contents` はチャンクごとに Claim と簡易 ID の対応を DB に保存し、再起動後も同じ番号で応答を解釈します。

| 表記 | 使う段階 | 意味 |
| --- | --- | --- |
| `m1…` | 1 | 入力の Memory の範囲。読む順に付けます |
| `c1…` | 1・2 | 1 では応答内の Claim。通常の 2 では元の抽出チャンク番号、次に Claim 行番号の順で付ける通し番号。組の作り直しでは残った Claim に同じ順で `c1` から振り直します |
| `d1…` | 2 | 応答内の Topic 案 |
| `e1…` | 2・3 | 2 では応答内の Entity。3 は比較元が `e1`、候補のメンバーが `e2` から。先に各候補の必ず入れるメンバーに候補の順で付け、続けて入る分のメンバーに入れた順で付けます。1 つの候補の中で番号が続くとは限りません。3 の応答は `eN` を参照しません |
| `p1…` | 3・4 | 3 では候補のプロフィール（入力に入れた順）。4 では調査元と候補の組（候補の順） |

1 の `cN` と 2 の `dN`・`eN` は応答の中で一意な一時 ID です。`core` は保存するときに新しい乱数の永続 ID を付けます。

### 入力の上限

入力の大きさは、指示文・入力の Markdown・応答 Schema の UTF-8 のバイト数の合計で測ります。`lease_llm_requests` には `Generator::input_limit_bytes` がその段階について返す値を渡します。`HttpGenerator` の上限は `gpt-6-luna` が `plan` で 128KiB・ほかの段階で 256KiB、`claude-haiku-5-5` が全段階で 48KiB です（理由は [EmbeddingとLLMのAPIの部品](api-clients.md)）。上限は札に入るので、違う上限で準備した札は別の入力です。上限を超えるときの扱いは段階で違います。

| 段階 | 上限を超えるときの扱い |
| --- | --- |
| 1. Claim 抽出 | 読む順に、次の Memory の未読の部分が丸ごと収まる限り足し、残りは次の呼出しに回します。入力の先頭の Memory が丸ごと収まらないときだけその Memory を分け、収まる先頭の 1 片だけを入れます（[1. Claim抽出](#1-claim抽出plan)） |
| 2. Topic・Entity 作成 | 先頭から収まるだけの Claim を 1 グループにし、残りは次の呼出しに回します。Claim は分けません。作り直しの組は全部を 1 回で送ります |
| 3. 同一性判断 | まず全部の候補に必須の分（プロフィールの名前と、当たったメンバー 1 件の名前・説明）を入れます。比較元と 1 つだけ並べても収まらない候補は飛ばし、単独なら収まる候補が今回の残りに収まらないときはそこで止めます。余りに Claim とほかのメンバーを入る分だけ入れます（[3. 同一性判断](#3-同一性判断entity)） |
| 4. 訂正・撤回の調査 | 候補を公開時刻、元の抽出チャンク番号、Claim 行番号の昇順に足し、次の候補が収まらないところで止めます。残りは次の呼出しに回します。本文は分けません |

最初の 1 件（1 は文字 1 つまで分けた片、2 は Claim 1 件、4 は候補 1 件）も収まらないとき、2 の作り直しの組が収まらないとき、3 で比較元の必須の分が収まらないか一緒に送れる候補が 1 つもないときは、札だけを返します。呼び出し側は、上限を大きくして準備し直すか、その札で失敗の印を付けます。

### プロンプト・生成を変えたとき

プロンプトの指紋は `core` が段階ごとに指示文と応答 Schema から作ります。指示文も Schema も `core` に埋め込まれているので、変わるのは `core` を入れ替えたときです。貸出し時の指紋と入力形式の版は DB に残ります。再起動後も応答を回収でき、どちらかが現行の値と異なると保存時に `Stale` を返します。生成（モデルや設定）は呼び出し側が選びます。

`core` は、プロンプトや生成が変わっても公開済みの知識を自動では作り直しません。古いものを見分ける記録とやり直しを始める操作を持ち、いつ作り直すかは呼び出し側が決めます。どの段階でも、失敗の印の付いた対象は指紋や判断の回が変わっても一覧に戻りません（`clear_llm_failures` で戻します）。

| 変えたもの | 起きること |
| --- | --- |
| 1・2 のプロンプト | 途中の状態と非公開の Claim は残り、次の準備は新しいプロンプトで続きから作ります。抽出の済んだ Memory と公開済みの知識は作り直しません。`list_outdated_conversations` が古い会話を返すので、同じ受け入れる生成を渡して `rebuild_outdated_conversation` で作り直します（[古い会話の一覧](#古い会話の一覧)） |
| 3 のプロンプト | 前の印で比べた組を持つ比較元が一覧に戻ります。比べ直して保存するまでは今の所属が有効です。比べ直しでは、未処理に戻った組の相手が今の所属のプロフィールにいればそのプロフィールも候補に出ます。別のプロフィールを選ぶか新しいプロフィールとなれば、比較元はそこから抜けます |
| 4 のプロンプト | 前の印で判断した組を持つ調査元が一覧に戻ります。比べ直すまでは前の判断が有効です。比べ直した組ごとに前の判断を閉じます |
| 1・2 の生成 | 何も起きません。`list_outdated_conversations` に受け入れる生成を渡すと、それ以外の生成で抽出した会話を返します |
| 3・4 の生成 | 何も起きません。比べ直すときは `reopen_llm_judgments` で判断の回を進めます。起きることは 3・4 のプロンプトを変えたときと同じです |

#### 判断の回

3 と 4 は、Scope ごとに判断の回（0 から始まる整数、`llm_judgment_round`）を持ちます。候補の組には比べたときの印（`compared_mark`・`judged_mark`）を書き、印はその段階のプロンプトの指紋とその Scope の判断の回から作ります（[judge.rs](../../crates/memnive-core/src/llm/judge.rs) の `judgment_mark`）。プロンプトが変わるか `reopen_llm_judgments` で回を進めると今の印が変わるため、比べ済みの組が「前の印で比べた組」として一覧に戻ります。

- `reopen_llm_judgments` は段階（3 か 4）と Scope を受け取り、回を 1 つ進めます。書くのは回の 1 行だけで組の行は書き換えないため、組の数によらず書込みは短く終わります。1 と 2 は `Invalid` で拒みます。失敗の印は外さないため、失敗した対象ももう一度試すときは `clear_llm_failures` も呼びます。
- 札は印も持ちます（4 は入力の指紋に入れ、3 は札に持ちます）。回を進める前に準備した札は保存すると `Stale` で失敗の印も付きません（前の生成で作った応答が新しい回の判断として記録されないようにするため）。呼び出し側は生成を切り替えてから回を進め、回を進めた後は前の生成で呼び出しません。
- 判断の記録（`claim_judgment`）は、どのプロンプトや生成で判断したかを持ちません。印は「今の回で比べたか」を表すだけで、判断をやり直すかどうかは印と回で決まり、記録を読んで決めることはないためです。

#### 抽出の記録

生成の識別子（`GeneratorId`、32 バイト）は応答を作った生成と設定を表します。`Generator::generator_id` が段階ごとに返し、`generate` の応答（`Reply`）もその呼出しの識別子を持ちます（`HttpGenerator` の識別子に入れるものは [EmbeddingとLLMのAPIの部品](api-clients.md#応答と生成の識別子) にあります）。

`complete_llm_request` が 1 か 2 の応答を保存して `Saved` か `Published` を返すたびに、`core` は段階・その段階のプロンプトの指紋・リース時に記録した生成の識別子の組（`llm_origin`）を、その会話の抽出の記録（`extraction_origin`）になければ足します。Claim が 0 件の 1 の応答や、Topic・Entity が 0 件の 2 の応答、忘却の後の Section の作り直しでも足します（応答が空でもその範囲を読んだ判断はその生成のものだからです）。3 と 4 の応答では何も記録しません。

| 抽出の記録が消える時 | 理由 |
| --- | --- |
| 入力上限の変更・忘却によるドラフト破棄 | 破棄したドラフトでだけ使った生成記録を消します。公開済みの抽出や Section の作り直しで使った記録は残ります |
| 会話の作り直し | 作り直しの前にその会話の記録をすべて消します。Memory が残っていない会話でも消すので一覧から外れます |
| 忘却で、その会話の Memory が 1 件も残らないとき | 会話の知識がなくなるため、公開済みの抽出記録も消します |
| `clear_scope`・Scope の削除 | 途中の状態や失敗の印と同じく消します |

`llm_origin` の行は消しません。持つのはハッシュだけで、行の数は使ったプロンプトと生成の組の数だけです。

#### 古い会話の一覧

`list_outdated_conversations` は、Scope・段階（1 と 2）ごとの受け入れる生成の一覧（`AcceptedGenerators`）・件数（1〜100）を受け取り、古い会話の会話 ID を返します。返した会話は `rebuild_outdated_conversation` に一覧と同じ受け入れる生成と一緒に渡して作り直します。この操作は書込みの中でその会話がまだ古いかを同じ条件で確かめ、古ければ `rebuild_conversation` と同じことをして消した公開済みの Topic の件数を返し、古くなければ何もせず `None` を返します（一覧を取ってから作り直すまでの間に別の作り直しで新しくなった会話の知識をまた消さないためです）。

- **古い会話**: 抽出の記録に、1 か 2 の生成の記録のうち、プロンプトの指紋がその段階の今の指紋と違うか、受け入れる生成の一覧が渡されていてその中にない生成のものを持つ会話です。一覧を渡さない段階（`None`）はプロンプトの指紋だけで比べます。空の一覧はすべての会話を古いとする誤りになりやすいので `Invalid` で拒みます。進行中の抽出の会話も返します。
- **予備の生成**: 呼び出し側が失敗したときに切り替える予備の生成も受け入れる生成に入れます（入れないと、予備の生成で作り直した会話がまた一覧に戻ります）。予備の生成の入力の上限が違うときはその上限で準備し直します。生成は要求の `input_limit_bytes` が自分の上限と違えば送らずに `InputLimitMismatch` を返します（違う上限で区切った入力の応答にその生成の識別子を記録しないため）。
- **読み方**: 古い生成の記録を行番号の順に選び、記録ごとに会話の記録の索引（`extraction_origin_by_origin`）を会話 ID の順に読みます。前の記録で選んだ会話は飛ばし、件数がそろった所でやめます。1 回の時間は件数と生成の記録の数（DB 全体で使ったプロンプトと生成の組の数）で決まり、Scope の会話の数によりません。
- **続きの位置**: 持ちません。作り直した会話は記録が消えてから受け入れる生成の記録だけを持つので次の一覧に出ず、一覧は作り直すたびに縮みます。

呼び出し側の手順（作り直す会話の数の抑え方、途中で止まったときの再開のしかた）は [Workerの責務](worker-responsibilities.md#生成やプロンプトを変えたとき) にあります。

#### 会話セッションの一覧

`list_conversations` は、Scope に Memory が 1 件以上ある会話を 1〜100 件ずつ返します。会話 ID の無い Memory は入力 ID でまとめます。最初の Memory の発言日時（無ければ保存時刻）の古い順で、同じ時刻は行番号の順です。次のページには返された `ConversationPosition` を渡します。各ページはその時点の Memory を読みます。ページの間に忘却や追加で会話の先頭が変わると、その会話が重なったり抜けたりすることがあります。

各会話には最初の入力 ID、最初と最後の時刻、Memory の件数、抽出の状態、古いかどうかが付きます。会話の `plan`・`contents` か組の `contents` に失敗の印があれば `Failed` です。両段階に印があれば `plan` を返します。印が無く、未抽出の Memory、途中の状態、作り直しを待つ組のどれかがあれば `Pending`、どれも無ければ `Done` です。Claim が 0 件で済んだ会話も `Done` です。古いかどうかは途中の抽出の記録も含め、古い会話の一覧と同じ条件で決めます。記録の無い会話は古いとしません。

---

## 1. Claim抽出（`plan`）

### 目的と作業の単位

`plan` の段階です。[plan.txt](../../crates/memnive-core/src/llm/prompts/plan.txt) を使い、渡した Memory から原文が支持する Claim を作らせます。Topic・Entity はこの段階では作りません。各 Claim には、一時 ID・本文・位置付け（`position`）・適用期間（`validTime`）・発生時刻（`occurredTime`）・1 件以上の根拠の Memory（`memoryIds`）を持たせます。主張を解釈するのに必要な質問・回答・識別の文脈・相対時間の基準も根拠に含めさせます。

- **まとまりと読む順**: 作業の単位は抽出のまとまりです。同じ Scope・同じ会話の Memory が 1 つのまとまりで、会話 ID のない Memory は 1 件で 1 つのまとまりです。まとまりは発言日時（なければ保存時刻）と `row_id` の順に読みます。一覧は途中の状態がないか読んでいる途中で、抽出の済んでいない Memory があるまとまりを返します（[extraction.rs](../../crates/memnive-core/src/llm/extraction.rs) の `list`）。
- **読む範囲の固定**。最初の貸出しで最大の Memory 行番号と入力上限を固定し、発言順に全チャンクの Memory と文字範囲を保存します。新着の Memory は次の回で扱います。入力上限の変更時は現段階のリースが解放されてから未完了の回を切り直します。
- **分け方と持ち越しなし**: 分け方は `core` が決め、同じ範囲を 2 回読ませません。
  - 1 回の入力には読む順に次の Memory の未読部分が丸ごと収まる限り足し、入力の先頭の Memory が丸ごと収まらないときだけその Memory を分けて収まる先頭の 1 片だけを入れます（境目は空行（段落）・文・語・書記素・文字の順、[text/split.rs](../../crates/memnive-core/src/text/split.rs)）。続きは次の呼出しの先頭に入ります。
  - 応答を保存すると、そのチャンクが完了します。応答が到着する順序によらず、各チャンクは最初の貸出しで固定した範囲を読みます。
  - LLM が内容を保留して次の回に回す仕組み（持ち越し）はありません（保留を覚え同じ Memory を 2 回読ませて重複を見分ける規則で内容が落ちるリスクを避けるため）。区切りをまたぐ条件や指示語は抽出では補わず、区切りの前後の Claim は Vector で候補の組になれば公開後の訂正・撤回の調査が比べます。
  - Memory の一部だけを入れたときは、本文の前に `continuesBefore`・`continuesAfter` を真偽値で書き、前と後に続きがあるかを伝えます。丸ごと入れた Memory ではこの 2 行を省きます。

### 入力例（`plan`）

1 つの会話の 3 件の Memory を、1 回で入れた入力です。

<!-- prettier-ignore -->
````markdown
# Input data

## memories

### m1

- speaker: `user`
- observedAt: `2026-11-06T10:15:00`

```text
資産番号MON-042の監視ツールBの導入は計画中です。田中さんの承認後に実施します。
```

### m2

- speaker: `assistant`
- observedAt: `2026-11-06T10:16:00`

```text
了解しました。
```

### m3

- speaker: `user`
- observedAt: `2026-11-06T10:17:00`

```text
検証環境では、明日からBを使います。
```
````

`observedAt` は発言日時をその Memory の `saved_time_zone` の現地時刻として時差なしで書いた値です。話者がなければ `speaker` は `null`、発言日時がないか現地時刻に変換できなければ `observedAt` は `null` です。指示文は、`observedAt` を原文にない出来事や適用日時を補うために使わないよう求めます。

### 出力例（`plan`）

```json
{
  "claims": [
    {
      "id": "c1",
      "text": "資産番号MON-042の監視ツールBの導入は計画中で、田中さんの承認後に実施する。",
      "position": "planned",
      "validTime": {
        "from": {
          "kind": "unknown"
        },
        "to": {
          "kind": "unknown"
        }
      },
      "occurredTime": null,
      "memoryIds": ["m1"]
    },
    {
      "id": "c2",
      "text": "検証環境では、明日から資産番号MON-042の監視ツールBを使う。",
      "position": "planned",
      "validTime": {
        "from": {
          "kind": "relative",
          "basisMemoryId": "m3",
          "offsetDays": 1
        },
        "to": {
          "kind": "unknown"
        }
      },
      "occurredTime": null,
      "memoryIds": ["m3", "m1"]
    }
  ]
}
```

`m2` は相づちだけなので Claim にしません。`c2` は「B」が資産番号 MON-042 の監視ツールであることを `m1` から補ったので `m1` も根拠に入れます。「明日から」は `m3` の発言日を基準にした 1 日後の相対の境界です。

`validTime` の `from` と `to` は `unknown`・`unbounded`・`absolute`（`value`）・`relative`（`basisMemoryId` と `offsetDays`）のどれかです。日付の計算は `core` が行います。`occurredTime` は必須の項目で、出来事が起きた日や時間帯を特定できれば開始・終わり（含まない）・基準の Memory を返し、特定できなければ `null` を返させます。

応答の絶対の日付と日時には時差を付けません。原文が別のタイムゾーンを明記していても、指示文は書かれた日時を換算せずに返しタイムゾーンの指定を Claim の本文に残すよう求めます。保存する境界は基準の Memory の `saved_time_zone` で解決した値になります。

### 検証と保存（`plan`）

1. **形式と参照を検証します（[plan.rs](../../crates/memnive-core/src/llm/plan.rs) の `validate_claims`）。** Schema に合わない応答、`cN` の形でないか重なる ID、16KiB を超えるか空か NUL を含む本文、空の `memoryIds`、入力にない `mN` や重なる `mN` は `Invalid` です。`position` は列挙にある文字列か `null` です。
2. **日時を解決します（[time/bounds.rs](../../crates/memnive-core/src/time/bounds.rs)）。**
   - **絶対の境界**: `YYYY-MM-DD` か `YYYY-MM-DDTHH:MM:SS`（小数秒は任意）。時差や `Z` が付いた値・存在しない日時は `Invalid` です。適用期間の絶対境界は `memoryIds` の先頭の Memory、発生時刻の開始と終わりは `basisMemoryId` の Memory の `saved_time_zone` を使います（日時はその現地時刻、日付だけならその日の 0 時。同じ現地時刻が 2 回あるときは早い方、飛んでいるときは飛んだ区間の終わり）。
   - **相対の境界**: 基準の Memory の発言日時を現地の日付に直して `offsetDays` を足し、その日の 0 時に解決します（発言日時がなければ未解決のまま保存）。
   - **基準と範囲**: 相対の境界と発生時刻の `basisMemoryId` はその Claim の `memoryIds` に含まれている必要があります。日数の差や計算した日付が表せる範囲を超える応答、発生時刻の両端が解決できないか開始が終わり以降になる応答は `Invalid` です（適用期間の開始が終わり以降でも保存できます）。
3. **Claim を非公開で保存します。** 検証を通った Claim はすべて永続 ID を付けて保存します。根拠は入力に入れた Memory の範囲（Memory の ID と文字の範囲）で `memoryIds` の順に持ちます。公開した時刻（`known_from`）は入れず、検索には出ません。
4. **チャンクを完了します。** 各応答の Claim はチャンク番号付きで非公開保存されます。全チャンクが完了した時点で Claim がなければ公開し、あれば `contents` に進みます。

---

## 2. Topic・Entity作成（`contents`）

### 目的と作業の単位

`contents` の段階です。[contents.txt](../../crates/memnive-core/src/llm/prompts/contents.txt) を使い、1 で作った Claim から Topic の分類と Entity の作成、Entity と Claim の関係の判定を 1 回の呼出しで行わせます。入力は `claims` だけです。各 Claim は元の抽出チャンク番号と行番号の順に並び、簡易 ID の見出し、`position`・`validFrom`・`validTo`、本文を持ちます。原文と根拠は渡しません。

通常の抽出では `(chunk_index, row_id)` 順の Claim を入力上限で事前に区切り、同じチャンクに含めた Claim を 1 つの Section とします。別々のチャンクは並列に貸し出せます。忘却の後の修復は、既存 Section の残った Claim 全件を逐次経路で扱います。

| 出力 | フィールド | Claim 参照の意味 |
| --- | --- | --- |
| `topics[]` | `id`、`title`、`category`、`claimIds` | Topic を構成する Claim |
| `entities[]` | `id`、`name`、`description`、`claimIds`、`targetClaimIds` | `claimIds` は関連する Claim、`targetClaimIds` はその Entity に状態や期間が当てはまる Claim |

### 入力例（`contents`）

1 の出力例を保存した後の入力です。

<!-- prettier-ignore -->
````markdown
# Input data

## claims

### c1

- position: `planned`
- validFrom: null
- validTo: null

```text
資産番号MON-042の監視ツールBの導入は計画中で、田中さんの承認後に実施する。
```

### c2

- position: `planned`
- validFrom: `2026-11-07`
- validTo: null

```text
検証環境では、明日から資産番号MON-042の監視ツールBを使う。
```
````

適用期間の開始（含む）と終わり（含まない）は `validFrom` と `validTo` の 2 行で渡します。絶対の境界は 1 の応答の日付か日時をそのまま、相対の境界は解決した現地の日付を渡します。無期限は `unbounded`、不明か解決できない相対の境界は `null` です。[4. 訂正・撤回の調査](#4-訂正撤回の調査claim) でも同じ書き方を使います（[validity.rs](../../crates/memnive-core/src/llm/validity.rs)）。

### 出力例（`contents`）

```json
{
  "topics": [
    {
      "id": "d1",
      "title": "監視ツールBの導入計画",
      "category": "episodic",
      "claimIds": ["c2", "c1"]
    }
  ],
  "entities": [
    {
      "id": "e1",
      "name": "B",
      "description": "資産番号MON-042の監視ツール。",
      "claimIds": ["c1", "c2"],
      "targetClaimIds": ["c1", "c2"]
    },
    {
      "id": "e2",
      "name": "田中",
      "description": null,
      "claimIds": ["c1"],
      "targetClaimIds": []
    }
  ]
}
```

田中さんは承認者として `c1` に関連します。導入や利用の計画の適用対象は B です。この例の Topic の `claimIds` は `c2`、`c1` の順ですが、取得や検索では Claim の行番号の順（`c1`、`c2`）に返ります。

### 検証と保存（`contents`）

1. **所属と参照を検証します（[contents.rs](../../crates/memnive-core/src/llm/contents.rs) の `Accepted::validate`）。**
   - `dN`・`eN` の形でないか重なる ID、512 字を超えるか空か NUL を含む見出しと呼称、`null` でも空でなく NUL を含まない 16KiB 以内の文字列でもない説明、列挙にない `category`、空の `claimIds`、参照配列内の未知または重複した `cN`、`claimIds` の部分集合でない `targetClaimIds` は `Invalid` です。
   - 空白だけの Entity の呼称と、文字や数字（Rust の `char::is_alphanumeric`）を含むのにその `claimIds` の Claim の本文とそれを 1 文字も共有しない呼称も `Invalid` です（大文字と小文字は区別せず、全角の英数字は半角とみなし、ほかの正規化はしません。文字や数字を含まない記号だけの呼称は本文と照らさずに受け付けます。`claude-haiku-5-5` がまれに返す呼称「x」の Entity 1 行だけの応答を止めるためです）。
   - どの Topic にも属さない Claim、複数の Topic に属する Claim、どの Entity にも参照されない Claim、Topic が 0 件・Entity が 0 件の応答は受け付けます。
2. **組と Topic・Entity を保存します。** 送った Claim を新しい組に入れ、Topic（見出し・分類・所属 Claim）と Entity（呼称・説明・関連と適用対象の印）を新しい永続 ID で非公開のまま保存します。同じ応答の同じ `eN` は 1 つの Entity です。`topic_member` は Topic と Claim の組だけを持ち、Topic の本文・根拠・関わる Entity は所属 Claim から導きます。Claim の本文・位置付け・期間・根拠はそのままです。
3. **全チャンクの後に公開します。** 途中の応答は `Saved`、最後の応答は `Published` です。最後の保存で会話の Claim・Topic・Entity をまとめて公開し、字句索引と `extraction_done` を更新して途中状態を消します。 公開時の Entity の行番号は、`contents` のチャンク番号順、同じチャンクでは応答の `entities` 配列順に並びます。この順序で同名候補を選ぶので、チャンクの応答順を入れ替えても比較元と候補の組は同じです。
4. **共通プロフィールと同一性判断の候補を書きます。** 公開した Entity ごとにその Entity だけが所属する共通プロフィールを作ります（プロフィールの名前は Entity の名前）。続けて、名前の候補の組（`entity_candidate`）を書きます。同じ Scope で空白を整えて小文字にした名前が同じ先に公開された Entity と、開いている名前が同じプロフィールを新しい順に見て、プロフィールが違うものを 5 つまで選びます。組の相手は、名前が同じ Entity か、名前だけが同じプロフィールならそのプロフィールを作った Entity です（[candidates.rs](../../crates/memnive-core/src/llm/entity/candidates.rs)）。

---

## 3. 同一性判断（`entity`）

### 目的と作業の単位

`entity` の段階です。[entity.txt](../../crates/memnive-core/src/llm/prompts/entity.txt) を使い、公開済みの Entity が候補の共通プロフィールのどれかと同じ対象かを判断させます。同じ対象のプロフィールがあれば 1 つ選ばせ、なければ新しいプロフィールとして名前を提案させます。Topic に属する Entity と属さない Entity を同じやり方で扱います。

Entity は公開した後に書き換えません。同じ対象であることは共通プロフィールへの所属で表します。1 つの Entity が所属するプロフィールは 1 つで、プロフィール同士は統合しません。プロフィールが持つのは名前とプロフィールを作った Entity だけです（[Memoryと知識グラフのアーキテクチャ](memory-and-knowledge-graph.md#判断と共通プロフィール)）。

作業の単位は比較元の Entity です。1 回の呼出しで比較元 1 件を候補のプロフィールと比べます。流れは次のとおりです。

1. **候補の組を書きます。** 比べる相手は Entity 同士の組として先に書いておきます（[候補の組](#候補の組)）。
2. **一覧に出します。** 未処理の組を持つ比較元が一覧に出ます（[未処理の組と一覧](#未処理の組と一覧)）。
3. **入力を組み立てます。** 組の相手が今いるプロフィールを候補にして名前と原記述を入れます（[入力の組み立て](#入力の組み立て)）。
4. **判断させます。** 指示文の基準でプロフィールを 1 つ選ぶか新しい名前を返させます（[判断の基準](#判断の基準)）。
5. **保存します。** 比較元の所属を移すか名前を付けます（[検証と保存（`entity`）](#検証と保存entity)）。

### 判断の基準

判断は「同一」か「同一と確認できない」かの 2 つです。指示文は次の基準で判断させます。

| 場合 | 判断 |
| --- | --- |
| 名前が合う（一致するか、一方が他方の略称・短い形） | 別の対象だと示す事実が文面になければ、同じ |
| 名前が合わない | 固有の識別子が一致するか、どちらかの文面が同じだと明記しているときだけ同じ。用途・説明・話題が似ているだけでは足りない |
| 別の対象だと示す事実 | 識別する事実の食い違い（双方に書かれた識別子・製造番号・所属・役職のどれかが違い、その理由が文面にない）。会社と製品、全体と部分、別々の人・組織・システム・個体・概念だと文面から分かること。名前を繰り返さない文にあっても数える。食い違いがあれば名前や識別子がほかで一致しても別とする。誤記・識別子の変更・どちらが正しいかは推測しない |
| 迷ったとき | 名前が合えば同じ、合わなければ別 |
| 複数のプロフィールが当てはまる | 根拠のいちばん強いもの。同じ強さなら番号の小さいもの（当たったメンバーが古い方） |
| 新しいプロフィールの名前 | 比較元の対象そのものの呼び名。比較元の名前・説明・Claim の本文が使っているいちばん完全なものをそのまま写す。説明の句と別の対象の名前は使わない。より完全な呼び名がなければ比較元の名前のまま |

判断に厳密さは求めません。共通プロフィールは検索の候補を広げる材料で、判断に揺れがあっても検索は成り立つためです（[判断と共通プロフィール](memory-and-knowledge-graph.md#判断と共通プロフィール)）。名前・役割・状態・版の変化は文面に明記があるときだけ認めさせ、材料は入力にある文面だけで外の知識は使わせません。

### 候補の組

候補の組（`entity_candidate`）は Entity 同士の組です。行番号の大きい方が比較元、小さい方が候補です。候補のプロフィールは、組の相手の Entity が準備の時点で所属するプロフィールです。組を書く時点は 3 つあります。

| 書く時点 | 選び方 |
| --- | --- |
| 2 の公開 | Entity の名前で探します。名前が同じ先に公開された Entity と、開いている名前が同じプロフィールを新しい順に見て、プロフィールが違うものを 5 つまで選びます |
| LLM がプロフィールに名前を付けた | 付けた名前で公開済みの全部から同じように探します。LLM が付けた名前はどのメンバーの名前とも違うことがあるためです |
| `run_vector_step`（名前か説明） | 同じ Scope・同じ接続先・同じ項目の Vector を持つ公開済みの Entity と比べます。相手を読取りの時点の所属のプロフィールごとにまとめ、いちばん近いメンバーの近さをプロフィールの近さとします。下限に届くプロフィールを近い順に 5 つまで選びます |

- **自分と同じプロフィールは選びません。** どの時点でも同じです。
- Entity の Vector 候補の下限は既定 `0.80`（cosine `0.60`）です。呼び出し側は `VectorPolicy::entity_min_similarity` でモデルに合わせた値を指定できます。[モデル・次元別の参考値と検証手順](../evaluation/entity-thresholds.md)
- **組を新しく書くと、その比較元の失敗の印を外します。** 比べる相手が増えたのでもう一度試せるようにします。
- **候補の付かない Entity は LLM を呼びません。** 名前の一致もなく下限を超えるプロフィールもない Entity は、自分だけのプロフィールのまま残ります。

組は書いた後に計算し直しません（[候補の組と固定する理由](memory-and-knowledge-graph.md#候補の組と固定する理由)）。

### 未処理の組と一覧

組が**未処理**なのは次のどちらかのときです。

- まだ一度も比べておらず、2 つの Entity の今の所属のプロフィールが違う
- 比べ済みで、そのときの印が今と違う（プロンプトが変わったか、判断の回が進んだ）

まだ比べていない組でも、2 つがすでに同じプロフィールにいれば未処理に数えません。後で別々のプロフィールになれば未処理に戻ります。

一覧には未処理の組を持つ比較元が出ます（[entity.rs](../../crates/memnive-core/src/llm/entity.rs) の `list`）。

- **拾い方**: まだ比べていない組か、印が今と違う組を持つ比較元だけを拾います。比べ終えた組しか持たない比較元は読みません。
- **待たせる場合**: 候補の Entity がそれ自身を比較元とする未処理の組を持つ間は、比較元を一覧に出しません（候補の所属が決まってから候補のいるプロフィールと比べるため）。失敗の印の付いた候補は待ちません。準備も同じ条件を使います。
- **待ち合いは起きません**: 組はいつも行番号の大きい方が比較元です。同じ名前の Entity が判断待ちで続くと 1 件ずつ順になります。

### 入力の組み立て

入力には `source` に比較元を `e1` として置き、`candidates` に候補のプロフィールを `p1` から置きます。同じプロフィールに複数の組が当たれば 1 つの候補にまとめます。比較元の今のプロフィールも、未処理の組の相手がそこにいれば候補に出します（比較元自身は材料から除きます）。プロフィールの見出しに添えるのは名前だけです。

材料は次の優先順位で入れます（[input.rs](../../crates/memnive-core/src/llm/entity/input.rs)）。

| 優先 | 比較元の側 | 候補の側 | 入らないとき |
| --- | --- | --- | --- |
| 必ず | Entity の名前・説明と、Claim を 1 件（あれば） | 各候補のプロフィールの名前 | 比較元の側が入らなければ要求を作らない |
| 必ず | ― | 各候補の当たったメンバーを 1 件（名前・説明） | 単独でも入らない候補は飛ばす。今回の残りに入らない候補で止め、そこからは次の呼出しへ回す |
| 入る分 | 残りの Claim | メンバーの Claim、ほかのメンバー | 入る分だけ入れる |

- **当たったメンバー**: 候補の組になった Entity（名前の一致か Vector の近さで比較元に当たったメンバー）です。1 つのプロフィールに複数いるときは行番号の小さい方を必ず入れます。
- **入る分の順**: (1) 比較元の残りの Claim、(2) 各候補の当たったメンバーの Claim と残りの当たったメンバー、(3) 各候補のほかのメンバー（行番号の大きい方から、名前・説明に続けて Claim）です。全部の候補に (2) を入れてから (3) に進みます。
- **入る分の上限**: 比較元の側で 16KiB、候補の側で候補ごとに 16KiB です。全体は入力の上限です。
- **Claim の順と除外**: 適用対象の Claim を先に読みます。同じ優先度では元の抽出チャンク番号順、同じチャンク内では Claim 行番号順に読みます。準備の時点で後の Claim に訂正されたか撤回された Claim は入れません（古い記述と訂正した記述が並ぶと識別の事実の食い違いに見えるため）。適用期間が終わった Claim は除きません。
- **発言日時**: 添えません。同一かどうかは時期ではなく内容で決めます。

全部の候補の必須の分が入力の上限に入らないときは、入った候補だけで判定し残りは次の呼出しに回します。比較元と 1 つだけ並べても必須の分が収まらない候補は飛ばし、その組は未処理のまま残します。比較元の必須の分だけで上限を超えるときと、入れられる候補が 1 つもないときは要求を作りません。

### 入力例（`entity`）

1・2 の会話の後、別の会話で「3 階の会議室 B は、来週から改装工事に入ります。」と保存し、さらに別の会話で「資産番号 MON-042 の B は社内向けの監視ツールです。移行試験の期間中だけ、インフラチームが B の臨時運用を担当しています。」と保存しました。それぞれ 1・2 を通して公開しました。2 件目の「B」は会議室なので 1 件目のプロフィールとは別の対象と判断され、新しいプロフィール「会議室 B」になっています。最後の Entity「B」を比較元にします。先に公開した 2 件の「B」が名前の一致で候補になりました。

<!-- prettier-ignore -->
````markdown
# Input data

## source

### e1

- name: `B`
- description: `資産番号MON-042の社内向け監視ツール。移行試験の期間中だけ、インフラチームが臨時運用を担当する。`

#### contextTexts

```text
資産番号MON-042のBは社内向けの監視ツールである。
```

```text
移行試験の期間中だけ、インフラチームが資産番号MON-042のBの臨時運用を担当する。
```

## candidates

### p1

- name: `B`

#### members

##### e2

- name: `B`
- description: `資産番号MON-042の監視ツール。`

###### contextTexts

```text
資産番号MON-042の監視ツールBの導入は計画中で、田中さんの承認後に実施する。
```

```text
検証環境では、明日から資産番号MON-042の監視ツールBを使う。
```

### p2

- name: `会議室B`

#### members

##### e3

- name: `B`
- description: `3階の会議室。`

###### contextTexts

```text
3階の会議室Bは、来週から改装工事に入る。
```
````

### 出力例（`entity`）

```json
{
  "profileId": "p1",
  "name": null
}
```

`p1` は名前が一致し資産番号 MON-042 も同じなので同じ対象です。`p2` はメンバーの名前は一致しますが会議室であり別の対象だと文面から分かるため選びません。どれにも当たらないときは、次のように新しいプロフィールの名前を返します。

```json
{
  "profileId": null,
  "name": "B"
}
```

### 検証と保存（`entity`）

1. **札を確かめます。** 復元の ID と比較元の所属を準備時の値と比べます。入力に見せたプロフィールでは、準備時に当たった組がすべて未処理で、相手の所属とプロフィールの名前の版が同じかを確かめます。入力上限で相手の名前・説明を省いた組も対象です。組の相手以外では、名前・説明だけでも入力に載せたメンバーが同じプロフィールにいるかを確かめます。どれかが変われば `Stale` です。要求を作らなかった札は、準備時の未処理の組をすべて照合します。準備後に新しい組やメンバーが加わっただけなら保存できるため、別々の Entity が同じプロフィールへ並行して結合できます。
2. **応答を検証します。** `profileId` と `name` の項目はどちらも必ず書きます。次の応答は `Invalid` です。
   - 項目がない、または入力にない `profileId`
   - `profileId` があるのに `name` が `null` でない
   - `profileId` が `null` なのに `name` が `null`・空白だけ・NUL を含む・512 字を超える
   - 新しい名前が、入力に入れた比較元の名前・説明・Claim の本文のどれにもそのままの文字列で現れない（LLM が候補の Claim も読むため、候補にしかない呼び方が名前に入って候補の Memory を忘却しても残るのを防ぎます）
3. **所属と名前を保存します。** 入力に見せたプロフィールに当たる組すべてに、札の印（今の印と同じことを確かめてあります）を比べ済みの印として書きます。所属と名前は次のとおりに変えます。

   | 応答 | 比較元の今の所属 | 所属 | プロフィールの名前 |
   | --- | --- | --- | --- |
   | 今の所属を選んだ | どこでも | 変えない | 変えない |
   | 別のプロフィール | どこでも | 今の所属を閉じ、選んだ先に移る | 変えない |
   | 新しいプロフィール | 入力に出していた | 今の所属を閉じ、新しいプロフィールへ移る | 新しいプロフィールに、応答の名前を付ける |
   | 新しいプロフィール | 入力に出していない | 変えない | 比較元が自分で作って 1 件だけでいるプロフィールなら応答の名前に替える。ほかは応答の名前を捨てる |

   移るのは比較元だけで、元のプロフィールのほかのメンバーは動きません（誤った判断の影響をその Entity 1 件にとどめるため）。新しいプロフィールとなったときに今の所属を閉じるのは、今のプロフィールを入力に出していたときだけです。

4. **抜けたプロフィールの名前を引き継ぎます。** 比較元が抜けたプロフィールを作った Entity なら、そのプロフィールの名前を閉じます。プロフィールにメンバーが残っていれば行番号のいちばん小さいメンバーが引き継ぎ、その Entity の名前を新しい名前にします。残っていなければプロフィールはそこで閉じます。
5. **付けた名前で候補の組を書きます。** LLM の名前を付けたときは、その名前で同じ Scope の公開済みの Entity とプロフィールから名前の候補を探し組を書きます（公開の順は問いません）。書いた組では行番号の大きい方が比較元になり判定を受けます（相手の行番号の方が大きければ相手が判定を受けます。行番号の順と公開の順は一致するとは限りません）。もう一度「新しい」となっても組は比べ済みなので繰り返しにはなりません。

1 回目の判定、Vector の候補が後から届いた 2 回目の判定、プロンプトが変わった後の比べ直しは、どれも同じ処理です。一覧と準備は Scope の Claim・Entity の Vector が揃うまで対象を返さないので、名前と Vector の候補が 1 回目にそろい、Vector の候補のための 2 回目の判定は、判定の後に公開された記録の組が足されたときだけ起きます。入力に入らなかった候補が残ったときと、LLM の名前で新しい組が書かれたときはもう一度判定します。

---

## 4. 訂正・撤回の調査（`claim`）

### 目的と作業の単位

`claim` の段階です。[claim.txt](../../crates/memnive-core/src/llm/prompts/claim.txt) を使い、調査元の Claim が候補の Claim を訂正するか（`corrects`）、撤回するか（`withdraws`）、どちらでもないか（`outside`）、決められないか（`indeterminate`）を組ごとに判断させます。後の発言であること、値が違うこと、Entity が一致することだけでは変更関係にさせません。調査元の言う対象に当てはまる候補が複数あり文面がどれかを決めないときは、1 つを選ばせず当てはまる候補をすべて `indeterminate` にさせます。Topic に属さない Claim も同じやり方で扱います。

- **候補の組（`claim_candidate`）の作成**: `run_vector_step` で Claim の本文の Vector を保存するときに書きます。保存する Claim ごとに同じ Scope・同じ接続先の Vector を持つ公開済みの Claim と比べ、近い上位 10 件と組にします。
  - **向き**: 発言日時の新しい Claim が調査元、古い Claim が候補です。各 Claim の根拠のうち、発言日時（なければ保存時刻）が最も新しいものを比べます。同時刻なら Memory の行番号が大きい方、同じ Memory なら根拠の開始位置が後の方を調査元にします。そこまで同じときは Claim の行番号が大きい方を選びます。向きは組を書くときに決め、後から変えません。
  - **10 件超と保持**: 発言の古い Claim の Vector が後から入るとその上位 10 件に入った新しい Claim の候補が増えるため、1 つの調査元の候補が 10 件を超えることがあります。組は書いた後に計算し直さず、Vector を消しても残ります。新しい組を作るには Claim の Vector が要ります。作った組は接続先によらず残り、一覧に渡した接続先で Scope の Vector が揃っていれば調査できます。接続先の Vector を消すと、その接続先で揃い直すまで Scope は待ちになります。別の接続先に切り替えたときは、新しい接続先で揃った後に、前の接続先で作った組も調査します。新しい接続先の Vector の保存で、前からある記録にも新しい組が足されることがあり、その調査元はもう一度一覧に出ます。3 の同一性判断は待ちません（[候補の組と固定する理由](memory-and-knowledge-graph.md#候補の組と固定する理由)）。
- **一覧と準備（[claim.rs](../../crates/memnive-core/src/llm/claim.rs) の `list`）**: 作業の単位は調査元の Claim です。候補の組は判断を保存したときの印を持ち、`fail_llm_request` で諦めた組は印の代わりに失敗の値（32 バイトがすべて `0xFF`）を持ちます。失敗の値は判断の回によらず、回を進めてもプロンプトが変わっても `clear_llm_failures` まで残ります（`clear_llm_failures` は印を空に戻すため前の回の判断を持つ組でも印が空になりますが、その判断は比べ直して保存するまで有効です）。
  - 一覧は、印がないか、印が今の印とも失敗の値とも違う組を持つ調査元を返します。
  - 準備は一覧と同じ条件でその調査元の候補を選び、公開時刻、元の抽出チャンク番号、Claim 行番号の昇順に、入力の上限に収まるだけ入れます（失敗の値の組は鍵を指定しても入れません）。収まらなかった候補は、入れた候補の応答を保存するか入れた組に失敗の印を付けた後の次の準備に回ります。
  - 先頭の候補だけで上限を超えるときは、後ろの候補が収まっても要求のない札を返します。その札で失敗の印を付けると先頭の組にだけ印が付き、次の準備は次の候補から始まります。
- **入力の項目（[claim/input.rs](../../crates/memnive-core/src/llm/claim/input.rs)）**: 調査元と各候補には `position`・`validFrom`・`validTo` と Claim の全文を渡します。適用期間は [2. Topic・Entity作成](#2-topicentity作成contents) と同じ形です。簡易 ID が付くのは比較する組だけで、候補の見出しの `pN` を応答で使います。

### 入力例（`claim`）

1・2 の会話の後に、別の会話で「検証環境で資産番号 MON-042 の監視ツール B を使う計画は取りやめます。」と保存し、1・2 を通して公開した Claim を調査元にした入力です。3 件の Claim の本文の Vector を保存したので、古い 2 件が候補になりました。

<!-- prettier-ignore -->
````markdown
# Input data

## source

- position: `withdrawn`
- validFrom: null
- validTo: null

```text
検証環境で資産番号MON-042の監視ツールBを使う計画は取りやめになった。
```

## candidates

### p1

- position: `planned`
- validFrom: null
- validTo: null

```text
資産番号MON-042の監視ツールBの導入は計画中で、田中さんの承認後に実施する。
```

### p2

- position: `planned`
- validFrom: `2026-11-07`
- validTo: null

```text
検証環境では、明日から資産番号MON-042の監視ツールBを使う。
```
````

`p2` の `validFrom` は、2026-11-06 の発言の翌日を基準の Memory の `saved_time_zone`（`Asia/Tokyo`）で解決した日付です。

### 出力例（`claim`）

```json
{
  "judgments": [
    {
      "pair": "p1",
      "decision": "outside"
    },
    {
      "pair": "p2",
      "decision": "withdraws"
    }
  ]
}
```

各判断は `pair` と `decision` の 2 項目です。この例では調査元は検証環境で使う計画を取りやめているので `p2` が `withdraws`、導入計画そのものを扱う `p1` は `outside` です。

### 検証と保存（`claim`）

1. **応答を検証します（[claim.rs](../../crates/memnive-core/src/llm/claim.rs) の `decisions`）。** 判断の数が入れた候補の数と違う応答、入力にない `pN` や重なる `pN`、列挙にない `decision`、Schema にない項目を含む応答は `Invalid` です。判断の並び順は問いません。
2. **判断を保存します。** 入れた候補ごとに、同じ組の今の判断を閉じ、新しい判断を保存し、組に今の印を書きます（`claim_judgment`）。`outside` と `indeterminate` も記録します。
3. **残りの候補を続けます。** 収まらずに残した候補があれば調査元は一覧に残り、次の準備がその候補を入れます。

応答に理由の説明や比べた Claim の簡易 ID を求めないのは、保存しないものを検証して応答を不正にしないためです。元の Claim の本文・位置付け・適用期間は書き換えず、訂正と撤回は元の Claim を指す別の記録（判断）で表します。

---

## 5. 作り直し

作り直しでは、対象を消してから必要な段階を実行します（[Memoryと知識グラフのアーキテクチャの作り直し](memory-and-knowledge-graph.md#作り直し)）。LLM への入力はどの作り直しでも通常と同じ形で、作り直していることは入力に含めません。

| 作り直し | 消すものと LLM の呼出し |
| --- | --- |
| 会話・Topic の作り直し | 会話の知識と抽出済みの印を消し、関係するリースを失効させます。次の貸出しで新しい入力範囲を固定します |
| 複数の会話の作り直し | `list_conversations` で選んだ会話を `rebuild_conversations` にまとめて渡します。1 回の書込みで対象の知識を消してリースを失効させます。Memory のある会話の件数と、消した公開済みの Topic の件数を返します。取り消しや失敗ではすべて元に戻ります |
| 公開済みの組の Memory の忘却 | 忘却した Memory を根拠に持つ Claim を消し、その Claim の組の Topic と Entity をすべて消します。組に Claim が残れば作り直しの印（`section_rebuild`）を付け、原文は読み直さず残った Claim で 2 だけを呼びます。残った Claim の ID と組は変わらず、Topic・Entity の ID は変わります。組に Claim が残らなければ組を消します |
| 抽出途中の Memory の忘却 | 影響する途中状態と非公開の知識を捨て、リースを失効させます。残った Memory は次の貸出しで読み直します |

忘却の後の 2 の入力は、組に残った公開済みの Claim を元の抽出チャンク番号順、同じチャンク内では Claim 行番号順に並べ、`c1` から振り直したものです。組の全部を 1 回で送り、収まらなければ札だけを返します。応答の検証は通常の 2 と同じです。保存すると Topic と Entity を同じ組に作って公開し、作り直しの印を消して `Published` を返します（印が消えるので 2 つ目の応答は `Stale`、忘却が重なって組の Claim が変わったときも前の札は `Stale` です）。作り直した Entity は新しい行なので自分だけのプロフィールから始まり、同一性判断も新しい候補の組でやり直します。前の Entity の所属とプロフィールを作った Entity という役割は引き継ぎません。

## 実装の入口

| 確認したい箇所 | 主な実装 |
| --- | --- |
| チャンク分割・貸出し・応答の保存 | [chunks.rs](../../crates/memnive-core/src/llm/chunks.rs)、[request.rs](../../crates/memnive-core/src/llm/request.rs)、[request_types.rs](../../crates/memnive-core/src/llm/request_types.rs) |
| バッチの送信・回収・再開 | [バッチの永続状態](../../crates/memnive-core/src/llm/batch.rs)、[Provider の契約](../../crates/memnive-core/src/api/batch.rs)、[HTTP 実装](../../crates/memnive-core/src/api/generation/batch_http.rs) |
| 一覧・準備・保存・失敗の印 | [llm.rs](../../crates/memnive-core/src/llm.rs)、[ticket.rs](../../crates/memnive-core/src/llm/ticket.rs)、[target.rs](../../crates/memnive-core/src/llm/target.rs) |
| プロンプト・応答 Schema・入力の整形 | [prompt.rs](../../crates/memnive-core/src/llm/prompt.rs)、[prompts/](../../crates/memnive-core/src/llm/prompts)、[markdown.rs](../../crates/memnive-core/src/llm/markdown.rs) |
| 1・2: 抽出・途中の状態・公開 | [extraction.rs](../../crates/memnive-core/src/llm/extraction.rs)、[plan.rs](../../crates/memnive-core/src/llm/plan.rs)、[contents.rs](../../crates/memnive-core/src/llm/contents.rs)、[text/split.rs](../../crates/memnive-core/src/text/split.rs)、[time/bounds.rs](../../crates/memnive-core/src/time/bounds.rs) |
| 3・4: 同一性判断と訂正・撤回の調査 | [entity.rs](../../crates/memnive-core/src/llm/entity.rs)、[entity/input.rs](../../crates/memnive-core/src/llm/entity/input.rs)、[candidates.rs](../../crates/memnive-core/src/llm/entity/candidates.rs)、[entity_profiles.rs](../../crates/memnive-core/src/entity_profiles.rs)、[claim.rs](../../crates/memnive-core/src/llm/claim.rs)、[claim/input.rs](../../crates/memnive-core/src/llm/claim/input.rs)、[validity.rs](../../crates/memnive-core/src/llm/validity.rs) |
| Vector の候補の組 | [vector.rs](../../crates/memnive-core/src/vector.rs)、[vector/storage.rs](../../crates/memnive-core/src/vector/storage.rs) |
| 生成の部品・使用量 | [api.rs](../../crates/memnive-core/src/api.rs)、[api/generation.rs](../../crates/memnive-core/src/api/generation.rs)、[usage.rs](../../crates/memnive-core/src/usage.rs) |
| 会話の一覧（`list_conversations`） | [conversations.rs](../../crates/memnive-core/src/llm/conversations.rs)、[outdated.rs](../../crates/memnive-core/src/llm/outdated.rs) |
| 作り直し（`rebuild_conversations` など） | [delete.rs](../../crates/memnive-core/src/delete.rs)、[delete/forget.rs](../../crates/memnive-core/src/delete/forget.rs) |
