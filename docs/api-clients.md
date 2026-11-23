# EmbeddingとLLMのAPIの部品

この文書は、`core` が持つ、EmbeddingとLLMのHTTPのAPIを呼ぶ部品（[api.rs](../crates/memnive-core/src/api.rs)）について、実装からは読み取りにくい決まりと理由を説明します。部品を使う開発者、自分の実装に差し替える開発者、接続先を足す開発者向けです。LLMの各段階の入力と応答は[知識グラフ構築時のLLM呼出し](knowledge-graph-llm-execution.md)を参照してください。

## 役割の分け方

- 部品は呼ぶだけで、DBに触れません。未処理の一覧・準備・呼出し・保存・使用量の記録をつなぐのは、呼び出し側です。`core` のVectorとLLMの操作は通信せず、認証情報も受け取りません。
- 呼び出し側は、HTTPの実装の代わりに、同じtrait（`Generator`・`Embedder`）の自分の実装を使えます。Codexのサブスク（`codex_cli`）・任意のCLIを子プロセスで呼ぶ経路（`agent_cli`）・`core` の表にない接続先は `core` に入れず、Workerが `Generator` として実装します（[Workerの責務](worker-responsibilities.md#生成の接続先)）。`core` は、CLIの子プロセスを持ちません。
- Provider一覧・承認・環境変数からのAPIキーの取り出し・Providerの状態の観測は、Workerが持ちます。APIキーは保存せず、DB・エラー・使用量の記録のどこにも出しません。

## 生成の接続先は表の組だけ

`HttpGenerator` が呼ぶのは、`core` が定数で持つ表の組（`GenerationModel`）だけです。呼び出し側は、URL・モデル名・上限を渡せません。理由は3つあります。

- `core` は、応答を保存できたら、その範囲を読んだとして位置を進めます。接続先が、入力を切り詰めずにモデルへ渡すことが前提です。表のAPI（OpenAIのChat CompletionsとAnthropicのMessages API）は、入力が文脈の長さを超えたら、エラーを返します。
- 構造化出力が受け付けるSchemaは、Providerごとに違います。
- 指示文の出来は、指示文とモデルの組でしか評価できません。

表に入れるのは、指示文の評価の対象にする組です。対象は `gpt-6-luna` と `claude-haiku-5-5` の2つです。モデルを入れ替えるときは、`core` の版を変えます。モデルはプロンプトの指紋に入れないので、モデルを変えても、同一性判断と訂正・撤回の調査は比べ直しません。

Ollamaの `/api/chat` は持ちません。Ollamaは、文脈の長さを超えた入力を、既定では黙って切り詰め、応答に印を出しません。応答を保存すると、読まれなかったMemoryまで読んだことになるためです。表にない接続先を `Generator` として実装する呼び出し側は、接続先が入力を切り詰めないことを、自分で確かめます。

## 生成の要求

- **入力の上限の物差しは1つです。** `input_limit_bytes` は、指示文・入力の本文・応答のSchemaのUTF-8のバイト数の合計です。実際に送る要求は、JSONの包みと文字の逃がしの分、これより少し大きくなりますが、HTTPの実装は、送る前に要求の大きさを確かめません。
- **入力と出力の上限は組ごとに設定します。** `gpt-6-luna` の入力は、`plan` の段階が128KiB、ほかの段階が256KiBで、出力の上限はAPIに任せます。`claude-haiku-5-5` の入力は全段階で48KiBで、`max_tokens` は128,000です。上限は段階ごとに `Generator::input_limit_bytes(stage)` が返します。lunaは `plan` の約200KiBの入力で、前の方だけを抽出して止まることがあり（終了は `stop` で、保存もできるので検証では見つかりません）、`plan-26`〜`plan-30` の5つの形の評価で、約127KiB以下では出なかったため、`plan` だけをこの値にしました。ほかの段階には、作り直しの組のように全部を1回で送る入力があり、上限を下げると今まで収まった入力が収まらなくなるので、256KiBのままにしました。Haikuの `xhigh` は規則の多い長い入力でthinkingが出力の枠を使い切るため、`plan-26` の評価をもとにこの値を決めました。
- **指示文と入力の本文を分けて送ります。** 指示文はsystem（`openai` はsystem message、`anthropic` は `system`）、入力の本文はuser messageです。Anthropicでは指示文を1つのtext blockにし、`cache_control: {type: "ephemeral"}` を付けてキャッシュ対象にします。
- **effortは表の組ごとに固定します。** `gpt-6-luna` は全段階で `medium` を `reasoning_effort` で送ります。`claude-haiku-5-5` は `output_config.effort` で、`plan` の段階は `xhigh`、ほかの段階は `medium` を送ります。段階は `LlmRequest::stage` で見ます。`plan` の値は、`plan` の評価で決めました。`gpt-6-luna` は `high` を採るほどの改善が確かめられず、`claude-haiku-5-5` は `xhigh` で、段落の後半の文のClaimが名前を落とす誤りがなくなりました。`claude-haiku-5-5` の `contents` は、全23件を5回ずつ評価して、`medium` と `xhigh` で崩れの数が同じ（115回中2回ずつ）で、費用が約76%少なかったので `medium` にしました。`entity` は `medium` で評価して、別の対象をまとめる誤りが出なかったので `medium` にしました。`claim` は、11件を10回ずつ評価して、指示文を直した後に `medium` と `high` の両方で全件が通ったので `medium` にしました。接続の確かめ（`probe`）は、`plan` の要求として、`plan` のeffortで送ります。呼び出し側からは変更できません。段階ごとの決め方の経緯と根拠の数字は、[生成モデルの設定の決め方](llm-model-settings.md)にまとめています。Anthropicには `thinking: {type: "adaptive"}` も明示して送ります。サンプリングの設定は送りません。AnthropicのAPIの版 `2026-10-21` では、`temperature`・`top_p`・`top_k` を受け付けません。OpenAIには `verbosity` と `max_completion_tokens` も送りません。
- **`anthropic` には、受け付けないSchemaのキーワードを外して送ります。** 文字数と数の範囲（`multipleOf` を含みます）、`maxItems`、2以上の `minItems` です。外した制約は、保存のときに `core` が確かめます。
- **`Reply` は終了理由を返します。** `stop_reason` には、OpenAIの最初の選択肢の `finish_reason`、またはAnthropicの `stop_reason` の文字列がそのまま入ります。文字列が返らなかったときは `None` です。
- **`Reply` は生成の識別子を返します。** `generator_id` は、その要求の段階の `Generator::generator_id` と同じ値です。呼び出し側は、これを `save_llm_response` に渡し、`core` は、どの生成で抽出したかを記録します（[プロンプト・生成を変えたとき](knowledge-graph-llm-execution.md#プロンプト生成を変えたとき)）。`HttpGenerator` は、Provider・モデル・その段階で送るeffort・`max_tokens`（`anthropic` だけ）・その段階の入力の上限・要求の組み立ての版（`REQUEST_REVISION`）から作ります。どれも応答を変えるためです。入力の上限は、`plan` でMemoryの区切りを変えます。URLとAPIキーは入れません。同じモデルを別の経路で呼んでも応答の質は変わらないので、作り直す理由にしないためです。Vectorの接続先IDがURLを入れるのは、別のサーバーが同じ名前で別のモデルを返すと、Vectorの空間が合わなくなるからで、生成にはこの事情がありません。要求の本文・ヘッダ・Schemaの変換を変えたときは、要求の組み立ての版を上げます。要求の本文を固定するテストが、その変更を知らせます。
- **準備と違う上限の要求は送りません。** `LlmRequest` の `input_limit_bytes` は、準備に使った入力の上限です。`HttpGenerator` は、これがその段階の `input_limit_bytes(stage)` と違えば、送らずに `InputLimitMismatch` を返します。大きい上限で準備した入力を、上限の小さいモデルに送らないためと、応答の `generator_id` が、入力を区切った上限を表すようにするためです。Workerが実装する `Generator` も、同じ規則に従います。
- **Token数の意味を、Providerの間でそろえます。** 入力のToken数は、キャッシュから読んだ分を含めた全体です。`anthropic` は、キャッシュに書いた分と読んだ分を入力に足して、`openai` とそろえます。

## Embedding

- 接続先の識別子は、設定の種類・要求先に整形したエンドポイント・モデル・次元・最大の字数のSHA-256です。これらの値が変わると別の接続先になり、前の接続先のVectorと混ざりません。
- 返ったVectorの数や次元が合わないとき、有限でない値を含むとき、長さ（ノルム）が0のときは、応答の不正にします。`save_vectors` と `search` が拒むVectorを、部品が返さないためです。1回の呼出しを中で何回かに分けて送ったときは、どれか1回でも失敗したら全体を失敗にします。
- 問い合わせと文書は、どちらも前置きを付けずに送ります。
- どの対象のテキストを束ねて渡すかは、呼び出し側が決めます。失敗を対象に結び付けたいときは、1つの対象ずつ渡します。
- APIキー付きの平文のHTTPも受け付けます。LANの中の接続先で使うためです。公開の接続先にHTTPSを使うことは、呼び出し側が確かめます。

## 通信の規則

- リダイレクトをたどりません。
- 自動の再送をしません。やり直すかどうかは、呼び出し側が決めます。
- 応答の大きさに上限を置き、時間切れで打ち切ります。
- 圧縮した応答は求めず、届いたら応答の不正にします。
- HTTPなしでビルドする機能の切替えは作りません。

## 取消しと実行スレッド

- 部品の呼出しは、`core` のほかの操作と同じく同期で、取消しの旗を受け取ります。旗が立てば、通信の途中でも打ち切ります。「取消し」の失敗はToken数を持たず、呼び出し側はその使用量を記録しません。送った要求の分の課金は、記録に残りません。
- tokioの上で動く呼び出し側は、実行スレッドの外（`spawn_blocking`）から部品を呼びます。HTTPの実装は、tokioの実行スレッドから直接呼ぶと、panicします。
