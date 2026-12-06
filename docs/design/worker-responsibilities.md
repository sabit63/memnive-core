# Workerの責務

この文書は、Worker が `core` を使うときに受け持つ処理を説明します。

- **関連文書**: `core` の操作の中身は [Memoryと知識グラフのアーキテクチャ](memory-and-knowledge-graph.md)・[検索構造](search.md)・[知識グラフ構築時のLLM呼出し](llm-execution.md)・[EmbeddingとLLMのAPIの部品](api-clients.md) を参照してください。

`core` は DB の唯一の持ち主で、Worker は `core` の操作だけを使い、SQLite に触れません。Core は処理中の LLM リースと送信状態を記録します。実行時機、権限、結果の表示は Worker が決めます。

## 責務の一覧

| 領域 | Worker が受け持つこと | 節 |
| --- | --- | --- |
| DB と実行制御 | パス解決・フォルダ権限・`spawn_blocking`・実行順と取消しの調整 | [DBを開く](#dbを開く) |
| 認可と Scope | 接続の認可、読取り／書込み Scope の確定、Scope 管理と remote 正規化 | [接続とScope](#接続とscope) |
| 保存の前処理 | 本文と Source の伏字化、重複判定キー・会話 ID の付与、Hook・取込み管理 | [保存の前処理](#保存の前処理) |
| 読取りの入口 | MCP / Dashboard / CLI の整形・文字予算、参照札・cursor、検索用の Embedding の許可と診断 | [読取りの入口](#読取りの入口) |
| 忘却と作り直し | preview / execute、`rebuild_*` の実行 | [忘却と作り直し](#忘却と作り直し) |
| LLM の実行 | 時機決定、準備〜呼出し〜保存、失敗判定と印付け、Embedding の接続先がないときの `entity` の停止と通知、使用量の記録 | [LLMの実行](#llmの実行) |
| 生成の接続先 | Provider 設定・API キー・`probe`・CLI や独自 `Generator` の実装 | [生成の接続先](#生成の接続先) |
| モデル・プロンプト変更 | 古い会話の段階的な作り直し、`reopen_entity_judgments`、中断時の再開 | [生成やプロンプトを変えたとき](#生成やプロンプトを変えたとき) |
| Vector の実行 | 接続先と呼出し上限の設定、Scope の許可、試し直しの間隔とログ、接続先変更時の削除と下限再決定 | [Vectorの実行](#vectorの実行) |
| 書き出しと取込み | JSONL の形式・Hash 検証、バックアップ・復元 | [書き出しと取込み](#書き出しと取込み) |

---

## DBを開く

- 接続先の DB のパスを解決して、`Core::open` で開きます。DB を置くフォルダは本人だけが読める権限にします。`core` はファイルを本人だけの権限で作り、DB のパスがシンボリックリンクなら拒みます。
- `core` の操作は同期で、取消しの旗を受け取ります。tokio の上で動く Worker は、SQLite の操作も HTTP の部品も実行スレッドの外（`spawn_blocking`）から呼びます。HTTP の部品は tokio の実行スレッドから直接呼ぶと panic します。
- 要求の実行順と取消しを調整します。接続が切れた要求や停止の要求では、取消しの旗を立てます。

## 接続とScope

- API や MCP から要求を受け付け、接続を認可し、使える読取り Scope と書込み先を確定して、操作ごとに Scope ID を `core` に渡します。`core` は渡された Scope をそのまま使い、範囲を広げも狭めもしません。
- 接続ごとの状態は保存しません。読める・書ける Scope の許可と既定、自動保存の有無は MCP サーバーの起動の設定で決めます。各操作では許可の範囲の中から Scope と会話 ID を指定でき、省略すれば既定の Scope と MCP のプロセスの ID を使います。別のプロジェクトの接続は別の MCP サーバーが別の起動の設定で受け持ち、どれも同じ Worker と同じ DB を使います。
- Scope の作成・変更・削除は `create_scope`・`update_scope`・`delete_scope`・`clear_scope` で行います。git の remote は正規化して URL の認証情報を落としてから別名として渡します。

## 保存の前処理

- Source タグの値は Worker が決めます。たとえば、明示的に覚えさせた Memory に `explicit` を付けると、`find`・`search` でそのタグに絞れます。
- Hook・履歴の取込み・MCP と API の保存では、本文と Source を伏字化してから `core` に渡します。伏字化の規則と鍵は Worker が持ちます。話者は表示名なので伏字化せずに渡します。
- 重複判定キーは、保存の要求では `requestId` から、JSONL では行から作り、通常の保存と JSONL で別の接頭辞を付けて互いに重ならないようにします。
- 会話 ID は、操作で指定されたものか、省略されたときは MCP のプロセスの ID や履歴の取込みの会話から作って渡します。
- 話者や Source が省かれた保存は、値を補わずに省いたまま渡します。空の文字列の Source も省いたものとして渡します。
- Hook の受付・待機・再送と、履歴の取込みの記録は Worker が持ちます。

## 読取りの入口

- MCP・Dashboard・CLI の入口と、その入力と結果の形を持ちます。`find`・`search`・`related`・`get`・`get_knowledge` の結果を入口の形（MCP では Markdown）に変換し、文字予算を当てます。
- Dashboard のプロフィール一覧では読取りを許した Scope ID の集合を `profiles` に渡します。履歴を開くときも対象 Scope の読取り権限を確認し、その Scope ID・ヒットの Entity ID・一覧が返した `known_at` を `profile_history` に渡します。
- 参照（`ref`）は保存しません。記録の ID と、`core` が結果に付けて返した記録時点を入れた札にし、権限にはせず、使うときに Scope を確かめます。
- cursor は保存しません。`find`・`related`・`profiles`・`profile_history` の cursor は `core` のものをそのまま使います。続きの要求には最初と同じ入力（記録時点は最初に渡した値）を渡します。
- `get` の全文が API の 1 件の上限（256KiB）を超えるときは分けて返し、続きの位置を cursor で渡します。続きを返すたびに `core` から読み直し、前に読んだ本文を持ち越しません。
- 検索する Scope のうち 1 つでも Embedding を許可していれば、Worker は選んだ接続先の `Embedder` を `search` に渡します。接続先が停止中のときや試し直しを待つ間は省きます。
- `search` が `semantic` に `Failed(error)` を返したときは、字句の一致をもとにした結果を利用者に返し、Worker が失敗の理由で試し直しの間隔を決めて診断に出します。
- 意味の下限は Worker の設定で接続先ごとに持ち、`SearchInput::min_similarity` に渡します。MCP の入力にはしません。どの値なら近いと言えるかは Embedding のモデルで決まり、検索するエージェントには分からないためです。省略したときの 0.78 は、`core` でモデルに合わせて確かめた値ではありません（[検索構造の意味の下限](search.md#意味の下限)）。
- 検索語の Vector を使い回すかどうかは Worker の設定で持ち、`SearchInput::query_vector_cache` に渡します（[検索構造の検索語の Vector の使い回し](search.md#検索語の-vector-の使い回し)）。
  - `semantic` が `Cached` のときは、接続先の成功として記録しません。API を呼んでいないので、試し直しの待ちも停止も解除しません。
  - 設定を無効に変えたときと、利用者が検索語をメモリから消したいときは、`clear_query_vectors` を呼びます。
  - 忘却と Scope の削除では `core` が消すので、呼ぶ必要はありません。
- `core` が返し終えた結果を持ち越しません。削除の直後に、消した内容を返さないためです。
- 同じ会話の前後の発言を読むときは、読取りを許した Scope ID・起点の入力 ID・記録時点を `conversation_context` に渡します。

## 忘却と作り直し

- 忘却の preview は対象を `core` から読んで見せ、execute は対象の ID で `forget` を呼びます。忘却の計画は保存しません。
- 要求の記録は保存しません。重複判定キーを付けた保存と忘却は、送り直しても DB の状態が変わらないためです。`rebuild_conversation` は送り直すともう一度消して作り直します。`rebuild_topic` は送り直すと未取得になります。
- 忘却の後に作り直しの印が付いた組は `contents` の一覧に出るので、いつもの LLM の実行で処理します。

## LLMの実行

Worker は `run_llm_step` を呼ぶスレッドの数で並列度を決めます。各スレッドが `contents` を先に試し、仕事がないときに `plan` を試すと、`plan` を終えた会話から公開が進みます。バッチの送信・回収にも同じリースを使います。

- **時機**: 段階ごとに、いつ `run_llm_step` を呼ぶかを Worker が決めます。`plan` では、会話の未処理の Memory が最後に保存されてから待つ長さを `LlmPolicy::plan_quiet_ms` で渡します（Worker の既定は 1 時間）。どの会話を貸し出すかは `core` が決めます。`NotYet` が返ったら `ready_at` まで待ちます。
- **生成を渡す**: 呼ぶたびに `&dyn Generator` を渡します。普段は `core` の検証済みの組（`HttpGenerator::new`）です。`admit` は Provider の状態・設定・Scope の許可を確かめます。`core` は再試行や入力拒否の確認を含めて生成を呼ぶ直前と、失敗の印を付ける前にこれを呼びます。`false` なら `NotAdmitted` を返します。予備の生成に切り替えるときは、渡す生成を替えます。
- **戻り値の扱い**: `Saved`・`Published` は進んだものとして数えます。`Stale` は次の回で一覧を取り直します。`NotAdmitted` は許可や設定が戻るまで待ちます。`Marked` は入力上限超過、連続した不正応答、確認済みの入力拒否のいずれかです。`InputRejected(status)` は元の HTTP 状態コードを持ちます。個々の不正応答の検証理由は `rejections` の `code()` でログに残せます。最後の生成呼出しが応答を返したかは `responded` で見ます。[断った理由](llm-execution.md#断った理由)
- **試し直し**: HTTP 429 などの一時エラーでは、`core` は失敗の印を付けずに貸出しを解きます。その場では試し直さず、`LlmStepOutcome::ApiFailed` を返します。Worker はその Provider をいつ試し直すかを決め、全スレッドで待ち時間を共有します。認証の失敗なら設定が変わるまで止めます。
- **方針**: `Invalid` が何回続いたら諦めるかは `LlmPolicy::max_invalid` で渡します（今は 3 回）。
  - **印が付く対象**: 同一性判断（`entity`）では比較元の Entity です。
  - **失敗の表示**: `llm_failure_summary` に段階と Scope を渡すと、残っている印の総数と代表の理由コードを取得できます。印が 0 件なら理由は `None` です。`clear_llm_failures` で印を解除すると、次の表示に反映できます。
- **Vector の前提**: LLM の段階を動かすときは、Embedding の接続先を必ず設定します。Vector がないと、同一性判断の候補が名前の一致だけになって表記で結果が振れるためです（[構成と検索対象](search.md#構成と検索対象)）。
  - **接続先の設定がないとき**: `entity` の段階を動かさず、そのことを利用者に知らせます。`core` は Vector を使うかどうかの設定を持たないので、接続先を渡さないと判定の段階は一覧できません。設定を知っているのは Worker です。
  - `LlmWorkQuery::Entity(target)` に Vector の接続先を渡します。未処理の対象があり Vector が揃わない Scope は `waiting_for_vectors` に入ります。
  - **待ちの表示**: 状態の表示は `llm_work_status` の `waiting_for_vectors` を使います（`run_llm_step` は仕事がないときの `Idle` にしか待ちを入れません）。`waiting_for_vectors` に入った Scope の `entity` は、判定の対象があり Vector の保存が進むのを待っている状態として利用者に示します。判定の対象がない Scope は待ちに入らないので、Vector の保存がどれだけ残っているかは `count_missing_vectors` の件数で示します。件数の取得では本文を読み込んで区切る必要はありません。
- **使用量**: `run_llm_step` が呼出しごとに記録します（呼出しの ID・時刻・時間は `core` が作り、Provider とモデルの ID は `Generator::provider_id`・`model_id` から取ります）。Worker が独自の `Generator` を実装するときは、この 2 つの ID を返します。部品の操作で自分で呼ぶときだけ、Worker が `record_llm_usage` で記録します。

### バッチの送信と再開

1. 起動時と復元後は `release_unbatched_llm_requests` で未送信リースを解放し、`list_llm_batches` の状態から再開します。OpenAI のバッチリースは処理 24 時間と結果保持 72 時間を合わせて少なくとも 96 時間に設定します。
2. `plan` と通常の `contents` をバッチ用に借り、`batch_overhead_bytes()` に各項目の `item_wire_bytes` を足して `max_bytes()` と Worker のソフト上限の両方に収めます。`begin_llm_batch` が返した有効項目だけを送信します。未使用項目は解放します。
3. 成功時は控えを `record_llm_batch_submitted` に保存します。送信結果不明時は終了時刻を記録し（送信中のクラッシュで時刻が空なら再起動時刻を記録）、既知の控えを除外して `recover` を繰り返します。送信されていないことが確定したら `finish_llm_batch` で解放します。
4. `poll` で終了したら取消し・失敗時も `results` を読みます。項目ごとに使用量を記録し、応答を保存するかリースを解放します。失効済み項目も使用量の対象です。Scope 消去後の `UnknownScope` は読み飛ばします。途中停止なら後で先頭から再開します。
5. 回収完了・結果期限切れでは `mark_llm_batch_deleting`、Provider の `delete`、`finish_llm_batch` の順に進めます。全体を取り消す場合は先に取消し要求を DB に記録し、`cancel_batch` を呼びます。

## 生成の接続先

- Provider の選択・承認・利用の設定は、Worker が本人だけの権限のファイルに持ちます。プロンプトと応答の Schema は `core` が持つので、Worker は持ちません。
- API キーは設定の環境変数から取り出し、`core` の HTTP の部品を作るときに渡します。API キーは `core` の DB にも記録にも入りません。
- Provider を登録するときと試すときは HTTP の部品の確かめ（`probe`）を使います。Provider の状態の観測と、ローカルの API の探索（Dashboard で接続先を選ぶための走査）も Worker が持ちます。
- Codex のサブスク（`codex_cli`）・任意の CLI を子プロセスで呼ぶ経路（`agent_cli`）・`core` の表にない接続先（ローカルの LLM やゲートウェイ）は Worker が `Generator` として実装します。その実装は、接続先が入力を切り詰めないことを自分で確かめます（`core` は応答を保存できたら、その範囲を読んだとして位置を進めるためです）。Codex のモデルの一覧も Worker が持ちます。
- Worker が実装する `Generator` は、`generator_id` と `Reply::generator_id` を応答を変える設定（モデル・推論の強さ・サンプリングの設定・入力の上限など）から作ります。接続先によって別のモデルが動く経路では、接続先を表す秘密でない名前も入れます。API キーなどの秘密と、`core` が記録する指示文と Schema は入れません。`core` はこの識別子で、どの生成で抽出したかを記録します。

## 生成やプロンプトを変えたとき

`core` は、生成やプロンプトが変わっても公開済みの知識を自動では作り直しません。作り直すかどうかと、どの範囲で作り直すかは Worker か利用者が決めます（[プロンプト・生成を変えたとき](llm-execution.md#プロンプト生成を変えたとき)）。

- **古い会話を 1 つずつ作り直すとき**: Scope ごとに `list_outdated_conversations` で古い会話を少しずつ取り、同じ受け入れる生成を渡して `rebuild_outdated_conversation` で作り直し、いつもの LLM の実行で処理します。
  - `rebuild_outdated_conversation` は、その会話がもう古くなければ何もしないため、取った一覧が古くなっていても新しく作り直した知識を消しません。
  - 受け入れる生成には、今の生成と、失敗したときに切り替える予備の生成の識別子を入れます（入れないと、予備の生成で作り直した会話が一覧に戻り続けます）。予備の生成の入力の上限が違うときは、その上限で準備し直します（違う上限で準備した要求は `InputLimitMismatch` で拒まれます）。
  - プロンプトの変更だけを見るときは `None` を渡します。
  - 検索に出ない会話を 1 つに抑えたいときは、作り直した会話の `plan`・`contents` が済むまで、次の会話を作り直しません。作り直しの間はその会話の知識が検索に出ないためです。Memory の保存時刻は前のままなので、`plan` の一覧の保存時刻で待つ時間はすでに過ぎています。Scope 全体をこの方法で順に作り直すときは、すべての抽出が済んでから判断をまとめて進めます。
- **選んだ会話をまとめて作り直すとき**: Scope の会話を `list_conversations` で読み、選んだ会話の ID をまとめて `rebuild_conversations` に渡します。古いかどうかにかかわらず、対象の知識を 1 回の書込みで消します。1 つずつ消すと、まだ消していない古い知識が同一性判断の候補の枠を取り、その知識を消すと組も消えるためです。選んだ会話の知識は、それぞれの抽出が済むまで検索に出ません。その間も Memory の本文は検索できます。
  - **Scope 全体を作り直すとき**: `list_conversations` を `next` が無くなるまで読み、返った会話の ID をすべて 1 回の `rebuild_conversations` に渡します。
    - 1 回の書込みで全部を消すので、その間ほかの書込みは待ちます。読取りは止まりません。合成データでは、2,000 会話・Memory 約 1.4 万件の作り直しが約 2 秒でした。時間はほぼ会話の数に比例し、知識が多いほど延びます。
    - 確定する前に取り消したりエラーになったりすると、全体が元に戻ります。そのときは一覧から読み直します。
    - 一覧を読んでいる間に忘却で会話の先頭が変わると、その会話が一覧から漏れることがあります。漏れた会話は元の状態のまま残ります。作り直した後に一覧を読み直し、渡した ID に無い会話が `Done` か `Failed` で残っていれば、それも `rebuild_conversations` に渡します。
- **Vector**: 作り直した会話の Claim・Entity の Vector を `run_vector_step` で保存し直します。保存のたびに同じ Scope・同じ接続先の Vector と比べるので、Scope が大きいと時間がかかります。
- **判断を進めるとき**: まとめて消した後は、残った Memory でいつもの抽出を進めます。`contents`・`plan` に進められる仕事が無いときだけ、`entity` を進めます。待ち時間や失敗の印がある会話の抽出は後になります。判断の回は進めません。
- **判断だけをやり直すとき**: 会話を作り直さず、`entity` の段階の生成だけを替えたときは、生成を切り替えてから Scope ごとに `reopen_entity_judgments` を呼びます。回を進めた後は前の生成で呼び出しません。失敗した対象ももう一度試すときは `FailedTargets::Retry` を渡します。
- **試してから広げる**: 新しい生成で Scope を作り直す前に、いくつかの会話で試します。作り直した会話の `plan`・`contents` に失敗の印を付けると、前の知識は戻らないためです。

途中で止まったときは、次のように再開します。

| 起きたこと | 会話の状態 | 再開のしかた |
| --- | --- | --- |
| 作り直しの直後に Worker が止まった | 前の知識は消え、残った Memory は `plan` で借りられます | いつもの LLM の実行で続けます。`rebuild_conversation`・`rebuild_conversations` は送り直しません（途中まで作った知識をまた消すため）。`rebuild_outdated_conversation` は途中の会話が古い記録を持たないので、送り直しても何もしません |
| 作り直した会話の `plan`・`contents` に失敗の印を付けた | 知識のないまま残り、`plan`・`contents` の一覧にも古い会話の一覧にも出ません | 諦めた理由を記録に残して利用者に知らせ、`clear_llm_failures` で戻すか、入力の上限を大きくして試し直します |
| 予備の生成で作り直した | 予備の生成の記録を持ちます | 受け入れる生成に予備の生成を入れていれば、一覧に出ません |

## Vectorの実行

Worker は接続先と認証情報から `Embedder` を作り、対象の Scope、呼出し直前に許可を確かめる `admit`、`VectorPolicy` と一緒に `run_vector_step` に渡します。`admit` には Core が選んだ Scope と種類（`VectorSubject`）が渡るので、Worker は実行中の仕事を種類まで記録できます。

- 1 回の Embedding 呼出しで送る片の上限は Worker の設定 `texts_per_call` で決めます（1〜64、既定 8）。Core は Memory、Claim、Entity の名前、Entity の説明の順に、種類ごとに渡された順で Scope を見ます。最初に見つけた種類と Scope から、上限に収まるところまで記録を取ります。先頭の記録だけで上限を超えたときは、呼出しを分け、すべての片が返ってから記録を丸ごと保存します。
- `Idle` は仕事がないので待ちます。`Ran` には Scope、種類、実際に呼んだ回数、結果が入ります。`NotAdmitted` は次の呼出しの許可が下りず、何も保存せずに終えた結果です。
- 接続先が複数の片をまとめた要求を拒んだとき（HTTP 400・413・422）は、その要求を二分して送り直します。成功した片の応答は保持し、片を単独で送っても拒まれたときに、その記録を失敗の印の対象にします。同じ記録の残りの片は送りません。印の対象があり、通常の片から比較可能な Vector が 1 本も返っていなければ、短い本文 `memnive` を 1 回送ります。確認でも正しい次元の比較可能な Vector が 1 本返れば印を付けます。確認に失敗したときは最初の拒否を `ApiFailed` で返し、何も保存しません。
- `Saved` には新しく保存した記録の件数が入り、`marked` には印を付けた記録の ID と理由が入ります。接続先が動いていて個別に拒まれた記録は `InputRejected(状態コード)`、返った Vector に有限でない値があるかノルムが 0 の記録は `NotComparable` です。Worker は ID と理由をログに残せます。
- 失敗の表示には `vector_failure_summary` に選択中の接続先 ID、対象の種類、Scope を渡します。入力拒否のコードは `VECTOR_INPUT_REJECTED`、比較不能は `VECTOR_REJECTED` です。件数と代表の理由は Worker を再起動した後も取得できます。
- `ApiFailed` のときは何も保存せず、記録に印を付けません。Worker が理由をログに残し、試し直す間隔を決めます。応答の本数や次元の違いも接続先の失敗です。
- Entity の候補の下限は接続先ごとに `VectorPolicy::entity_min_similarity` で渡します。検索の `min_similarity` とは別に選びます。[参考値と Core への渡し方](../evaluation/entity-thresholds.md)
- 前の接続先の Vector をいつ `delete_vectors` で消すかは Worker が決めます。記録を選んでから保存するまでに Vector の削除があれば、Core は何も書かずに `Stale` を返します。Worker は現在の設定で次の仕事を選び直します。
- Embedding のモデルを替えて接続先を変えたときは、意味の下限も新しいモデルで決め直します。cosine の値の帯はモデルによって違うので、前の下限をそのまま使うと意味の候補が多すぎるかほとんどなくなります。検索語と出てほしい記録・出てほしくない記録の組で似ている度合いを測って下限を選び、両方の値が重なって分けられないときは見逃しと関係の薄い候補のどちらを減らすかを決めて選びます。

## 書き出しと取込み

- JSONL の書き出しでは、`export_memories` のページを読み、JSONL の行・ヘッダ・フッタの Hash を作ります。JSONL が運ぶのは Memory と会話 ID だけです。
- JSONL の取込みでは、ファイルを解析し、形式を検証し、取込先 Scope を対応付けます。話者・原文・日時・Source タグ・会話 ID を整え、本文と Source を伏字化し、取込先 Scope ID と行の元の入力 ID から作った重複判定キーを加えて `save_many` に渡します。取り込み直しても重ならず、取り込んだ先でも同じ会話の原文が 1 つのまとまりとして抽出されます。
- バックアップと復元は `backup` と `Core::restore` で行います。復元は DB を開いていないときに呼びます。
