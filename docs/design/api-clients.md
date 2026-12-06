# EmbeddingとLLMのAPIの部品

この文書は、`core` が持つ Embedding と LLM の HTTP API を呼ぶ部品（[api.rs](../../crates/memnive-core/src/api.rs)）について、実装からは読み取りにくい決まりと理由を説明します。部品を使う開発者、自分の実装に差し替える開発者、接続先を足す開発者向けです。

- **関連文書**: LLM の各段階の入力と応答は [知識グラフ構築時のLLM呼出し](llm-execution.md)、モデルごとの effort・上限を決めた評価の経緯と根拠の数字は [生成モデルの設定の決め方](../evaluation/llm-model-settings.md)、Worker 側の接続先実装は [Workerの責務](worker-responsibilities.md#生成の接続先) を参照してください。

## 目次

- [役割の分け方](#役割の分け方)
- [生成の接続先は表の組だけ](#生成の接続先は表の組だけ)
- [生成の要求](#生成の要求)
  - [現行の固定設定](#現行の固定設定)
  - [要求の組み立てと制約](#要求の組み立てと制約)
  - [応答と生成の識別子](#応答と生成の識別子)
- [バッチ生成](#バッチ生成)
- [Embedding](#embedding)
- [通信の規則](#通信の規則)
- [取消しと実行スレッド](#取消しと実行スレッド)

---

## 役割の分け方

- **部品は通信だけを担当し、DB に触れません。** LLM の 1 単位の仕事の一覧・準備・呼出し・保存・使用量の記録は `Core::run_llm_step` がつなぎ、呼び出しのたびに渡された `Generator` で通信します。`core` は今の生成を持たず、認証情報も受け取りません（認証情報は呼び出し側が部品を作るときに渡します）。Vector は `Core::run_vector_step` が対象を選び、許可を確かめてから渡された `Embedder` で通信し、結果の保存と失敗の印付けを行います。
- **trait で自分の実装に差し替えられます。** 呼び出し側は HTTP の実装の代わりに、同じ trait（`Generator`・`Embedder`）の自分の実装を使えます。Codex のサブスク（`codex_cli`）・任意の CLI を子プロセスで呼ぶ経路（`agent_cli`）・`core` の表にない接続先は `core` に入れず、Worker が `Generator` として実装します（[Workerの責務](worker-responsibilities.md#生成の接続先)）。`core` は CLI の子プロセスを持ちません。
- **認証・管理は Worker が持ちます。** Provider 一覧・承認・環境変数からの API キーの取り出し・Provider の状態の観測は Worker が持ちます。API キーは保存せず、DB・エラー・使用量の記録のどこにも出しません。

## 生成の接続先は表の組だけ

`HttpGenerator` が呼ぶのは、`core` が定数で持つ表の組（`GenerationModel`）だけです。呼び出し側は URL・モデル名・上限を渡せません。理由は 3 つあります。

1. **入力を切り詰めないことが前提**: `core` は応答を保存できたら、そのチャンクを完了済みにします。接続先が入力を切り詰めずにモデルへ渡すことが前提です。表の API（OpenAI の Chat Completions と Anthropic の Messages API）は、入力が文脈の長さを超えたらエラーを返します。
2. **構造化出力の差**: 構造化出力が受け付ける Schema は Provider ごとに違います。
3. **評価の単位**: 指示文の出来は、指示文とモデルの組でしか評価できません。

表に入れるのは、指示文の評価の対象にする組（現在は `gpt-6-luna` と `claude-haiku-5-5` の 2 つ）です。モデルを入れ替えるときは `core` の版を変えます。モデルはプロンプトの指紋に入れないので、モデルを変えても同一性判断は比べ直しません。

- **Ollama の `/api/chat` を持たない理由**: Ollama は文脈の長さを超えた入力を既定では黙って切り詰め、応答に印を出しません。応答を保存すると読まれなかった Memory まで読んだことになるためです。表にない接続先を `Generator` として実装する呼び出し側は、接続先が入力を切り詰めないことを自分で確かめます。

## 生成の要求

### 現行の固定設定

effort と入力・出力の上限は表の組ごとに固定しており、呼び出し側からは変更できません。各値を決めた評価データと経緯は [生成モデルの設定の決め方](../evaluation/llm-model-settings.md) にまとめています。

| 項目 | `gpt-6-luna`（OpenAI） | `claude-haiku-5-5`（Anthropic） |
| --- | --- | --- |
| effort（`plan`） | `medium`（`reasoning_effort`） | `xhigh`（`output_config.effort`） |
| effort（`contents`・`entity`） | `medium`（`reasoning_effort`） | `medium`（`output_config.effort`） |
| 入力の上限（`plan`） | 128KiB | 48KiB |
| 入力の上限（`contents`・`entity`） | 256KiB | 48KiB |
| 出力の上限 | API に任せる（`max_completion_tokens` を送らない） | `max_tokens: 128,000` |
| thinking | — | `thinking: {type: "adaptive"}` を明示 |
| キャッシュ | 自動 | 指示文の text block に `cache_control: {type: "ephemeral"}` |
| サンプリング設定 | 送らない（`verbosity` も送らない） | 送らない（API 版 `2026-10-21` は `temperature`・`top_p`・`top_k` を受け付けない） |

- 段階は `LlmRequest::stage` で見ます。接続の確かめ（`probe`）は `plan` の要求として `plan` の effort で送ります。
- `gpt-6-luna` は `plan` の約 200KiB の入力で途中終了（終了理由 `stop` のまま前の方だけを抽出）が出たため `plan` の上限を 128KiB にしています。ほかの段階は作り直しの組のように全部を 1 回で送る入力があるため 256KiB のままです。
- `claude-haiku-5-5` は `plan` の `xhigh` で長い入力の thinking が出力枠を使い切るため、全段階の入力上限を 48KiB、`max_tokens` を 128,000 にしています。

### 要求の組み立てと制約

- **入力の上限の物差しは 1 つです。** `Generator::input_limit_bytes(stage)` は、指示文・入力の本文・応答の Schema の UTF-8 バイト数の合計です。実際に送る要求は JSON の包みと文字のエスケープ分だけこれより少し大きくなりますが、HTTP の実装は送る前に要求の大きさを確かめません。
- **準備と違う上限の要求は送りません。** `LlmRequest::input_limit_bytes` は準備に使った入力の上限です。`HttpGenerator` は、これがその段階の `input_limit_bytes(stage)` と違えば、送らずに `InputLimitMismatch` を返します。大きい上限で準備した入力を上限の小さいモデルに送らないためと、応答の `generator_id` が入力を区切った上限を表すようにするためです。Worker が実装する `Generator` も同じ規則に従います。
- **指示文と入力の本文を分けて送ります。** 指示文は system（`openai` は system message、`anthropic` は `system`）、入力の本文は user message です。Anthropic では指示文を 1 つの text block にし、`cache_control: {type: "ephemeral"}` を付けてキャッシュ対象にします。
- **`anthropic` には受け付けない Schema キーワードを外して送ります。** 文字数と数の範囲（`multipleOf` を含みます）、`maxItems`、2 以上の `minItems` です。外した制約は、保存のときに `core` が確かめます。

### 応答と生成の識別子

- **終了理由（`stop_reason`）**: OpenAI の最初の選択肢の `finish_reason`、または Anthropic の `stop_reason` の文字列がそのまま入ります。文字列が返らなかったときは `None` です。
- **Token 数の統一**: 入力の Token 数はキャッシュから読んだ分を含めた全体です。`anthropic` はキャッシュに書いた分と読んだ分を入力に足して、`openai` とそろえます。
- **生成の識別子（`generator_id`）**: `Reply::generator_id` は、その要求の段階の `Generator::generator_id` と同じ値です。`core` はリース時の識別子を抽出元として記録します。`run_llm_step` は応答の識別子がリースと異なる場合、使用量を記録し、リースを解放して `ApiFailed(InvalidResponse)` を返します（[プロンプト・生成を変えたとき](llm-execution.md#プロンプト生成を変えたとき)）。
  - **識別子に含める値**: Provider・モデル・その段階で送る effort・`max_tokens`（`anthropic` だけ）・その段階の入力の上限・要求の組み立ての版（`REQUEST_REVISION`）。どれも応答を変えるためです（入力の上限は `plan` で Memory の区切りを変えます）。
  - **識別子に含めない値**: URL と API キー。同じモデルを別の経路で呼んでも応答の質は変わらないため、作り直す理由にしません（Vector の接続先 ID が URL を入れるのは、別のサーバーが同じ名前で別のモデルを返すと Vector の空間が合わなくなるためで、生成にはこの事情がありません）。
  - **要求組み立ての版（`REQUEST_REVISION`）**: 要求の本文・ヘッダ・Schema の変換を変えたときに上げます。要求の本文を固定するテストがその変更を知らせます。

## バッチ生成

`HttpGenerator` は `BatchGenerator` も実装します。要求本文と応答の検証は逐次経路と共通です。Anthropic は Messages Batches に直接送信します。OpenAI は期限 25 時間の JSONL 入力をアップロードし、処理枠 24 時間・結果期限 72 時間でバッチを作成します。

送信結果が不明なら、OpenAI は作成時刻と metadata、Anthropic は終了済み結果の最初の custom_id から照合します。どちらも送信終了から 5 分間は、一覧に見つからなくても `NotYetKnown` を返します。Anthropic では、照合できる結果がまだない実行中の候補があれば、5 分を過ぎても待ちます。探索は 100 件ずつ最大 10 ページで、下限に届かなければエラーを返します。控えは Provider・モデル・送信と外部リソースの識別子を持ち、同じ Provider ならモデル設定変更後も利用できます。

結果は JSONL を順次読み、項目ごとに呼出し元スレッドで受け渡します。1 行 16 MiB、ストリーム全体 1 GiB、本文の受信待ちは 60 秒、通信全体は 10 分が上限です。応答ヘッダーは通常 60 秒まで待ち、入力ファイルのアップロードと Anthropic のバッチ送信では 10 分まで待ちます。JSON 応答と各 JSONL ファイルの先頭では UTF-8 BOM を 1 回だけ読み飛ばします。認証付き結果 URL はベース URL と同じオリジンに限定します。

削除は Anthropic では終了済みバッチ、OpenAI では入力・出力・エラーファイルが対象です。削除先が 404 または 410 を返した場合も削除済みとして扱います。OpenAI のバッチ詳細が既に 404 または 410 の場合は、控えに ID がある入力ファイルを削除して完了します。詳細を取得できず特定できない出力・エラーファイルは、作成時に指定した 72 時間の期限で失効します。

## Embedding

- **接続先の識別子**: 設定の種類・要求先に整形したエンドポイント・モデル・次元・最大の字数の SHA-256 です。これらの値が変わると別の接続先になり、前の接続先の Vector と混ざりません。
- **応答の検証**: HTTP の部品は本数・インデックス・次元をすべての経路で確かめます。`embed` と接続先の確認では、有限でない値やノルム 0 の Vector も応答の不正として扱います。保存用の `embed_for_storage` はその Vector を入力順に返し、Core が対象の記録にだけ印を付けます。独自の `Embedder` では、保存用の既定実装が `embed` を呼びます。
- **入力の送り方**: 問い合わせと文書は、どちらも前置きを付けずに送ります。保存時は `run_vector_step` が記録の片をまとめて渡します。検索時は `Core::search` が接続先を登録と照らし合わせてから、検索語全体を 1 件だけ渡します。`SearchInput::query_vector_cache` が真で、同じ接続先と検索語の Vector がメモリにあれば、`Embedder` を呼びません（[検索構造の検索語の Vector の使い回し](search.md#検索語の-vector-の使い回し)）。取消しは検索を打ち切り、それ以外の失敗は `SemanticSearch::Failed` と字句の一致をもとにした結果を返します。
- **平文 HTTP**: API キー付きの平文の HTTP も受け付けます（LAN の中の接続先で使うため）。公開の接続先に HTTPS を使うことは呼び出し側が確かめます。

## 通信の規則

- リダイレクトをたどりません。
- 自動の再送をしません。やり直すかどうかは呼び出し側が決めます。
- 応答の大きさに上限を置き、時間切れで打ち切ります。
- 圧縮した応答は求めず、届いたら応答の不正にします。
- HTTP なしでビルドする機能の切替えは作りません。

## 取消しと実行スレッド

- **同期呼出しと取消し**: 部品の呼出しは `core` のほかの操作と同じく同期で、取消しの旗を受け取ります。旗が立てば通信の途中でも打ち切ります。「取消し」の失敗は Token 数を持たず、呼び出し側はその使用量を記録しません（送った要求の分の課金は記録に残りません）。
- **tokio 上での実行**: tokio の上で動く呼び出し側は、実行スレッドの外（`spawn_blocking`）から部品を呼びます。HTTP の実装は tokio の実行スレッドから直接呼ぶと panic します。
