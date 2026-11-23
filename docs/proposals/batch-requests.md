# `plan` と `contents` をバッチで送る（設計案）

- **作成日**: 2026-11-23
- **最終更新**: 2026-11-24（Codex の敵対的レビューを反映しました。13 章）
- **ステータス**: 設計案（未実装）。9.2 の「実装の前に決めること」が残っています
- **関連文書**:
  - [知識グラフ構築時のLLM呼出し](../design/llm-execution.md)（「呼出しの流れ」「準備の札と指紋」）
  - [EmbeddingとLLMのAPIの部品](../design/api-clients.md)（「生成の要求」「通信の規則」）
  - [Workerの責務](../design/worker-responsibilities.md)（「LLMの実行」「忘却と作り直し」）
  - [生成モデルの設定の決め方](../evaluation/llm-model-settings.md)
  - [DBの設計](../design/database.md)

## 目次

- [1. 背景](#1-背景)
- [2. 方針](#2-方針)
- [3. 確かめたこと](#3-確かめたこと)
- [4. `api` のバッチのtrait](#4-api-のバッチのtrait)
- [5. 札の直列化](#5-札の直列化)
- [6. `core` のそのほかの変更](#6-core-のそのほかの変更)
- [7. Workerの手順](#7-workerの手順)
- [8. Provider側に残るデータ](#8-provider側に残るデータ)
- [9. 採らなかった案と未決](#9-採らなかった案と未決)
- [10. 変更の一覧](#10-変更の一覧)
- [11. 文書の更新](#11-文書の更新)
- [12. テスト](#12-テスト)
- [13. 後からの変更](#13-後からの変更)

---

## 1. 背景

生成の費用のほとんどは `plan` にあります。`claude-haiku-5-5` の今の設定で、1回あたりの費用の見積もりは次のとおりです。

| 段階 | effort | 1回あたり | 割合（各1回ずつなら） |
| --- | --- | ---: | ---: |
| `plan` | `xhigh` | 約$0.0032 | 約75% |
| `contents` | `medium` | 約$0.0010 | 約22% |
| `entity`・`claim` | `medium` | 約$0.0001 | 約3% |

費用を下げる手は3つありましたが、残ったのはバッチだけです。

| 手 | 結果 |
| --- | --- |
| Haikuの `plan` のeffortを `medium` に下げる | 採れません。前の文で決まった名前を後のClaimに書かない誤りと、撤回のClaimの立場を誤る誤りが増えました（7入力を10回ずつで、70回中19回が不合格） |
| `gpt-6-luna` をFlexで呼ぶ | 採りません。単価はバッチと同じですが、Flexはベータの終了が予告されていて、新しいモデルには追加されません |
| バッチ | 同じモデルと同じ設定のまま、Tokenの単価が半分になります |

バッチが合うのは、急がない取込みです。`plan` は、最初の未処理のMemoryを保存してから待って始める使い方（今は24時間）が普通で、応答が数分〜数時間遅れても困りません。会話どうしは独立です。急ぐ呼出しは、同期の経路に残します（7.2）。

## 2. 方針

| 項目 | 決めたこと |
| --- | --- |
| 目的 | 費用の削減 |
| Provider | `anthropic` と `openai` の両方に入れます |
| 対象の段階 | `plan` と `contents`。`entity` と `claim` は同期の呼出しのままです |
| 長い会話 | 今と同じく直列です。1つのチャンクが、1回のバッチの1件になります |
| 送信中の状態 | Workerが持ちます。`core` はJobを持たない、という分担を保ちます |

`core` に足すのは4つです。

| 足すもの | 場所 | 役割 |
| --- | --- | --- |
| バッチのtrait（`BatchGenerator`）と、`HttpGenerator` の実装 | `api` | 送信・探し直し・状態・結果・取消し・削除 |
| 札の直列化 | `llm` | 応答が届くまで、Workerが札を自分の記録に置けるようにします |
| 未処理の一覧の続きの取得 | `llm` | 送信中の対象が先頭に溜まっても、その先の対象を取れるようにします |
| 使用量の記録の、バッチかどうかの欄 | `usage` | 記録から出す費用を、単価の違いで分けられるようにします |

同期の経路は残ります。`entity`・`claim`、接続の確かめ（`probe`）、Workerが実装する `Generator`（`codex_cli`・`agent_cli`）は、今のままです。

## 3. 確かめたこと

2026-11-23に、両方のProviderへ確認用の小さなバッチを送りました。本文は `HttpGenerator` が組み立てるものと同じ形で、`plan` の指示文と、評価用の入力6件を使いました。

| 確かめたこと | `anthropic`（`claude-haiku-5-5`・`xhigh`） | `openai`（`gpt-6-luna`・`medium`） |
| --- | --- | --- |
| 構造化出力 | 6件とも正しいJSON | 6件とも正しいJSON |
| effortの指定 | 通ります | 通ります |
| 終了までの時間 | 約6分 | 約4.5分 |
| キャッシュ（5分のまま） | 6件中5件で命中 | 6件中5件で命中 |
| 使用量 | 1件ごとに返ります。`service_tier` が `batch` です | 1件ごとに返ります。`service_tier` は `default` で、バッチの印はありません |
| 結果の順 | 送った順と違いました | 送った順でした（保証はありません） |
| 不正なeffortの1件 | 作成は通り、結果の中でその1件だけが `errored`（`invalid_request_error`）になります | 作成は通り、その1件だけがエラーファイルに入ります（`status_code` が400） |
| 作成直後の取消し | 約30秒で終了し、結果は `canceled` です | 約10分で `cancelled` になり、ファイルは作られず、使用量は0です |
| 処理が始まった後の取消し | 確かめていません | 約10分で `cancelled` になり、エラーファイルが作られます。各件は `batch_cancelled` で、使用量は0です |
| 削除 | `DELETE` の後は、バッチも結果も404です | 入力・出力・エラーのファイルは消せて、404になります。バッチの記録（件数や使用量）は残ります |

あわせて、次のことが分かりました。

- **`anthropic` の `custom_id`** は、`^[a-zA-Z0-9_-]{1,64}$` です。65文字と、`:` や `/` を含むIDは、作成のときに400で断られます。
- **`openai` の入力ファイル** は、何も指定しないと30日残ります。上げるときに期限（`expires_after`）を指定できますが、24時間ちょうどでは、バッチの作成が「期限が短すぎる」で失敗します。25時間は通りました。
- **`openai` の出力ファイル** は、何も指定しないと30日残ります。バッチの作成のときに `output_expires_after` で24時間を指定すると、出力ファイルの期限がそのとおりになりました。1時間の指定も受理されました。エラーファイルの期限が同じ指定に従うかは、確かめていません。
- **`openai` は、処理中のバッチの入力ファイルの削除を受け付けます。** そのバッチがその後どう進むかは、確かめていません。
- **終了までの時間は、当てになりません。** `openai` の小さな要求3件のバッチが、約15分たっても1件も終わっていませんでした。

確かめたのは、APIの上での動きです。品質が同期の呼出しと同じかどうかは、6件では裏付けられません。モデルと設定が同じであることを根拠にしています。`DELETE` の後に、Providerの内部でいつ消えるかも、確かめられません。

## 4. `api` のバッチのtrait

### 4.1 形

```rust
/// Sends generation requests as a Provider batch and collects the replies later.
pub trait BatchGenerator: Send + Sync {
    /// The same value as [`Generator::input_limit_bytes`] of the synchronous path.
    fn input_limit_bytes(&self, stage: Stage) -> u32;

    /// The same value as [`Generator::generator_id`] of the synchronous path.
    fn generator_id(&self, stage: Stage) -> GeneratorId;

    /// Checks the items as [`Self::submit`] does, without sending anything.
    fn check(&self, items: &[BatchItem<'_>]) -> Result<(), BatchRefusal>;

    /// Sends the items as one batch and returns the receipt to keep.
    fn submit(
        &self,
        submission: SubmissionId,
        items: &[BatchItem<'_>],
        cancel: &Cancel,
    ) -> Result<BatchReceipt, SubmitError>;

    /// Looks for the batch of a submission whose outcome was not learned.
    fn recover(
        &self,
        submission: SubmissionId,
        since: i64,
        cancel: &Cancel,
    ) -> Result<Recovery, ApiError>;

    /// Whether the batch has ended, and how.
    fn poll(&self, receipt: &BatchReceipt, cancel: &Cancel) -> Result<BatchState, ApiError>;

    /// Passes the result of each item of an ended batch to `sink`, in no
    /// particular order. Reading again passes the same results again.
    fn results(
        &self,
        receipt: &BatchReceipt,
        sink: &mut dyn FnMut(BatchResult),
        cancel: &Cancel,
    ) -> Result<(), ApiError>;

    /// Asks the Provider to stop a batch that has not ended.
    fn cancel_batch(&self, receipt: &BatchReceipt, cancel: &Cancel) -> Result<(), ApiError>;

    /// Deletes what the Provider keeps of an ended batch. Deleting twice succeeds.
    fn delete(&self, receipt: &BatchReceipt, cancel: &Cancel) -> Result<(), ApiError>;
}

/// The caller's random ID for one submission (16 bytes).
pub struct SubmissionId([u8; 16]);

pub struct BatchItem<'a> {
    /// The caller's key for the item (16 bytes), unique in the batch.
    pub key: [u8; 16],
    pub request: &'a LlmRequest,
}

/// What the caller keeps to poll, collect, cancel and delete a batch.
/// `to_bytes` and `from_bytes` convert it for storage. It holds no secret.
pub struct BatchReceipt { /* private */ }

pub enum SubmitError {
    /// Nothing was sent, or the Provider refused the batch. Nothing is left there.
    NotSent(ApiError),
    /// The items break a limit; nothing was sent.
    Refused(BatchRefusal),
    /// The Provider may have accepted the batch. Use [`BatchGenerator::recover`].
    Unknown(ApiError),
}

pub enum Recovery {
    Found(BatchReceipt),
    /// No batch of this submission exists.
    NotFound,
    /// A batch that is still running may be this submission's. Ask again later.
    NotYetKnown,
}

pub enum BatchState { Running, Ended(BatchEnd) }
pub enum BatchEnd { Completed, Failed, Expired, Cancelled }

pub struct BatchResult {
    pub key: [u8; 16],
    pub outcome: Result<BatchReply, BatchItemError>,
}

/// A reply without the generator ID; the caller keeps the ID it had at submission.
pub struct BatchReply {
    pub text: String,
    pub usage: TokenUsage,
    pub stop_reason: Option<String>,
}

pub enum BatchItemError {
    /// The Provider refused this request as invalid. Sending it again will fail again.
    Refused { status: Option<u16>, usage: TokenUsage },
    /// The Provider failed on its side, or the item expired or was cancelled.
    Retryable { end: BatchItemEnd, usage: TokenUsage },
    /// The reply was not what the API defines.
    InvalidResponse { usage: TokenUsage },
}
```

- **本文は、同期の経路と同じ組み立てを使います。** `openai` は `/v1/chat/completions` の本文、`anthropic` はMessagesの本文を、そのまま1件として載せます。応答を読む処理も共通です。
- **生成の識別子は、同期の経路と同じ値です。** 同じモデル・effort・入力の上限・要求の組み立てで送るためです。バッチに替えても、[古い会話の一覧](../design/llm-execution.md#古い会話の一覧)には何も出ません。
- **結果は、生成の識別子を返しません。** 結果を読むときの設定は、送ったときの設定と違うことがあるためです（`core` の入れ替えや、設定の変更）。呼び出し側が、送信のときに `generator_id(stage)` を項目ごとに記録し、保存のときにそれを渡します。
- **送る前に、全部を確かめます。** `check` と `submit` は、件数、実際に送る形（JSONの包みと、JSONLの改行を含みます）でのバイト数、鍵の重複、全件の入力の上限を確かめます。1件でも上限が違えば、何も送らずに断ります。Workerは、`check` でバッチの切り方を決めます。
- **Providerに送るIDは、実装が作ります。** 送信のIDと項目の鍵を、URLに使えるbase64で `<送信のID>-<項目の鍵>` の45文字にします。`anthropic` の規則（64文字まで、英数字と `_`・`-`）を、両方のProviderで満たします。
- **結果は項目の鍵で突き合わせます。** 順には意味を持たせません。送っていない鍵の結果と、同じ鍵の2つ目の結果は、実装が捨てます。結果のない鍵は、呼び出し側が見つけます（7.3）。
- **結果は1件ずつ渡します。** 全件を1つの文字列や配列にはしません。1件の応答の上限は、同期の経路の値（16MiB）です。途中で読めなくなったときは、そこまでの結果を渡した後にエラーを返します。読み直すと、同じ結果がもう一度渡ります。
- **控え（`BatchReceipt`）は、秘密を含みません。** `anthropic` ではバッチのID、`openai` ではバッチのIDと入力ファイルのIDが入ります。Providerとモデルも入れて、別の `HttpGenerator` に渡したら断ります。出力とエラーのファイルのIDは、状態を取り直せば分かるので、入れません。
- **`Cancel` と `cancel_batch` は別のものです。** `Cancel` は、今のHTTPの呼出しをやめます。Providerが受け付けたバッチは止まりません。

### 4.2 Providerごとの実装

| 操作 | `anthropic` | `openai` |
| --- | --- | --- |
| 送信 | `POST /v1/messages/batches` に、IDと本文の組を並べて送ります | JSONLのファイルを上げ（`purpose` は `batch`、期限は25時間、ファイル名に送信のID）、`POST /v1/batches` でバッチを作ります（`completion_window` は `24h`、`output_expires_after` は24時間、`metadata` に送信のID） |
| 探し直し | `since` より後に作られたバッチを一覧で取り、終わっているものは結果の先頭の1件のIDで見分けます。処理中のものは見分けられないので、`NotYetKnown` を返します | バッチの一覧から、`metadata` の送信のIDで見分けます。バッチがなく、ファイルだけ残っていれば、ファイルを消して `NotFound` を返します |
| 状態 | `processing_status` が `ended` なら終了です | `status` が `completed`・`failed`・`expired`・`cancelled` なら終了です |
| 結果 | 結果のJSONLを1つ読みます | 出力ファイルとエラーファイルを読みます。どちらも、ないことがあります。`failed` のバッチは、全件を `Retryable` として渡します |
| 取消し | `POST …/cancel` | `POST …/cancel` |
| 削除 | `DELETE` でバッチを消します | 入力・出力・エラーのファイルを、あるものだけ消します。バッチの記録は消せません（本文も応答も含みません） |
| 1回の上限 | 100,000件、256MB | 50,000件、200MB、1ファイルに1モデル |

- **受け付けたかどうか分からない失敗を、区別します。** 時間切れ・接続の切断・読めない応答では、Providerがバッチを受け付けたかもしれません。このとき `submit` は `Unknown` を返し、何も消しません。`openai` でバッチの作成が時間切れになったときに入力ファイルを消すと、処理中のバッチの入力を消すことになるためです。Providerが断ったとき（4xx）だけ、`NotSent` を返します。`openai` では、このとき上げたファイルをその場で消します。
- **`openai` で残ったファイルは、期限で消えます。** ファイルを上げた後、バッチを作る前に止まっても、25時間で消えます。探し直しのときにも消します。
- **1つのバッチに、`plan` と `contents` を混ぜて載せられます。** effortは1件ごとの本文に入り、`HttpGenerator` は1つのモデルだけを扱うので、`openai` の「1ファイルに1モデル」にも反しません。
- **通信の規則は、今の `POST` と同じです。** 足す `GET`・`DELETE`・ファイルの送信でも、決まったホスト、リダイレクトをたどらない、自動で送り直さない、圧縮された応答を受け付けない、大きさと時間の上限、APIキーをデバッグ出力に出さない、を保ちます（[通信の規則](../design/api-clients.md#通信の規則)）。結果の全体にも、件数と受け取る量の上限を置きます。

`anthropic` と `openai` の一覧のAPIでの探し直しは、実際の呼出しでは確かめていません。実装の前に確かめます（9.2）。

## 5. 札の直列化

応答が届くのは、数分後から24時間後です。その間、札をWorkerの記録に置けるようにします。

```rust
impl Ticket {
    /// The ticket as bytes to store, or `None` for an Entity or Claim ticket.
    pub fn to_bytes(&self) -> Option<Vec<u8>>;

    /// Reads a ticket written by [`Self::to_bytes`].
    ///
    /// # Errors
    /// [`Error::Invalid`] for bytes this build does not understand.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self>;
}
```

- **直列化できるのは、`plan` と `contents` の札だけです。** バッチの対象がこの2つだけだからです。`entity` の札は、入力に見せた組や名前まで持ち、大きさも決まりません。
- **形式は、2つの版の印と、札の欄をそのまま並べたものです。** 欄は、段階・Scope・対象の鍵・入力の上限・入力の指紋・最初の `plan` の読む範囲で、100バイトに収まります。
- **版の印の1つは、直列化の形式の版です。** もう1つは、入力の組み立てと応答の読み方の版です。札の指紋は、入力に使った記録のIDと内容から作り、Markdownへの整形や簡易IDの振り方は入っていません。`core` を入れ替えて整形が変わると、前の整形への応答を、今の整形の簡易IDで読んでしまいます。そこで、整形か応答の読み方を変えたら、この版を上げます。入力の整形を固定するテストが、その変更を知らせます。版の違う札は `Invalid` で、呼び出し側は `Stale` と同じに扱います。
- **読み戻した札は、今の札と同じ検査を受けます。** 保存のとき、`core` は札と今のデータから入力を作り直し、指紋を比べます。書き換えられた札は、指紋が合わずに `Stale` になるだけで、検査を通り抜けません。プロンプトやSchemaを変えた後の札も、指紋が変わるので `Stale` です。
- **準備の後に同じ会話へMemoryを足しても、最初の `plan` の札は使えます。** 札が読む範囲を固定しているためです。範囲の中の未抽出のMemoryを忘却すると、`Stale` になります。
- **札と応答の組は、`core` には確かめられません。** `core` が確かめるのは、札が今の入力と合うことまでです。別の項目の応答を渡されても、簡易ID（`m1`・`c1`）が偶然合えば保存できます。同期の経路にもある性質ですが、バッチでは札と応答が記録を経由します。そこで、項目の鍵を札から作ります（7.1）。

届いた応答に対して準備し直す方法は、採りません。準備し直すと、今のデータに合う札ができ、前の入力への応答をそのまま保存できてしまうためです。

## 6. `core` のそのほかの変更

### 6.1 未処理の一覧の続き

`list_llm_work` は100件までしか返さず、続きを取る手段がありません。送信中の対象も一覧に出続けるので、先頭の100件がすべて送信中だと、101件目より後の対象を取れなくなります。取込みでは、数千の会話が同時に送信中になります。

一覧に、続きの位置を足します。

```rust
pub fn list_llm_work(
    &self,
    stage: Stage,
    scope_ids: &[ScopeId],
    limit: u32,
    after: Option<&LlmWorkCursor>,
    cancel: &Cancel,
) -> Result<LlmWorkPage>

pub struct LlmWorkPage {
    pub work: Vec<LlmWork>,
    /// Where to continue, or `None` at the end of the list.
    pub next: Option<LlmWorkCursor>,
}
```

- **位置は、一覧の順の上の場所です。** 中身の見えない値で、`core` は状態を持ちません。
- **ページの間でデータが変わると、抜けや重なりが出ます。** 準備が対象を確かめ直すので、害はありません。抜けた対象は、次に先頭から取り直したときに出ます。
- **段階ごとの一覧の順に、続きの位置を素直に置けるかは、実装のときに確かめます。** 要るのは `plan` と `contents` です。

送信中の対象を `core` に渡して除かせる方法は、渡す量に上限がないので採りません。

### 6.2 使用量の記録

`llm_usage` に、バッチで送った呼出しかどうかの欄を足します。

```sql
batch INTEGER NOT NULL CHECK (batch IN (0, 1)),
```

- **`LlmUsageRecord` に `batch: bool` を足します。** `openai` の応答にはバッチの印がないので、Providerの返す値ではなく、呼び出し側が渡します。
- **集計（`LlmUsageSummary`）は、この欄でも分けます。** バッチの単価は半分なので、混ぜると費用を出せません。
- **1件ごとに記録します。** `started_at` は送信の時刻、`duration_ms` は、送信から、その項目の結果を読むまでの時間です。同期の呼出しの時間とは意味が違います。
- **結果は、応答を取れたかどうかです。** 保存が `Invalid` や `Stale` になっても、応答を取れていれば `Completed` です。同期の経路と同じです。
- **失敗でも、Providerが使用量を返していれば記録します。** `BatchItemError` は、どの種類も使用量を持ちます。
- **スキーマが変わります。** まだリリースしていないので、移行は持ちません。変更前のDBは開けなくなり、変更前のバックアップも復元できなくなります（[DBの設計](../design/database.md)）。

この欄では、費用を正確には出せません。`anthropic` のキャッシュに書いた分は、今は入力のToken数に足していて、別の欄がないためです。書いた分は単価が違います。今の同期の経路にもある制約で、この設計では変えません（9.3）。

## 7. Workerの手順

### 7.1 送信中の表

Workerは、送信中の表を自分の記録に持ちます。同期の呼出しも、この表で対象を予約します。同じ対象を、同期とバッチの両方で同時に呼ばないためです。

| 列 | 中身 |
| --- | --- |
| 送信のID | `SubmissionId`。バッチで送る項目だけが持ちます |
| 送信の状態 | 未送信・受付不明・受付済み・削除待ち |
| バッチの控え | `BatchReceipt` のバイト列。受付済みになるまでは空です |
| Providerとモデル | どの `BatchGenerator` で送ったか |
| 段階・Scope・対象の鍵 | 予約の単位です。この3つの組は、表に1つだけ置けます |
| 項目の鍵 | 札のバイト列のハッシュの先頭16バイト |
| 札 | `Ticket::to_bytes` のバイト列 |
| 生成の識別子 | 送信のときの `generator_id(stage)` |
| 呼出しのID | 使用量の記録に使う `call_id` |
| 項目の状態 | 結果待ち・処理済み・手放した |
| 送信の時刻 | |

- **項目の鍵を札から作ります。** 結果が届いたら、表の札から鍵を作り直し、結果の鍵と合うことを確かめてから保存します。札と応答の取り違えを、表の結合に頼らずに見つけられます。
- **予約は、行を書くトランザクションで取ります。** 空いていることを確かめてから行を書くまでの間に、別の経路が同じ対象を取らないようにします。
- **手放した項目は、予約を外します。** 作り直し（`rebuild_conversation`）や忘却で、その対象の結果が要らなくなったときです。行は、Provider側を消すまで残します。予約を外さないと、作り直した後の新しい仕事が隠れます。

### 7.2 どちらの経路で呼ぶか

| 呼出し | 経路 |
| --- | --- |
| 普段の取込み（待ってから始める `plan`、その後の `contents`） | バッチ |
| 待たずに始める抽出 | 同期 |
| 忘却の後の、作り直しの印の付いた組の `contents` | 同期 |
| 会話の作り直し（`rebuild_conversation`）の後の `plan`・`contents` | Workerが決めます。作り直しの間、その会話の知識は検索に出ません。モデルやプロンプトを変えたときの大量の作り直しは、費用を見てバッチにできます |
| `entity`・`claim` | 同期 |

- **待つ長さの上限を、Workerが持ちます。** バッチの期限は24時間です。それより早く進めたい項目は、手放して同期で呼び直せます。届いた結果は `Stale` になり、費用は戻りません。
- **Scopeの会話を作り直している間に `entity`・`claim` を止める今の手順は、そのままです。**

### 7.3 手順

1. **一覧を取ります。** `list_llm_work` の結果から、表に予約のある対象を除きます。足りなければ、続きの位置で先を取ります。
2. **準備します。** `prepare_llm_input` で札と要求を取ります。入力が上限に収まらない札は、同期の経路と同じく扱います。
3. **表に書きます。** 項目の行を「未送信」で書き、予約を取ります。
4. **送ります。** 送る直前に、行を「受付不明」に変えます。`submit` が控えを返したら「受付済み」にし、`NotSent` なら行を消します。`Unknown` なら「受付不明」のままにします。
5. **受付不明を片づけます。** `recover` を呼びます。`Found` なら「受付済み」にし、`NotFound` なら行を消して送り直せるようにします。`NotYetKnown` なら、時間を置いて呼び直します。予約は持ったままなので、二重には送りません。Workerが止まった後の起動のときも、「受付不明」の行をこの手順で片づけます。
6. **状態を確かめます。** `poll` が `Ended` を返すまで、時間を置いて確かめます。
7. **結果を処理します。** 1件ごとに、項目の鍵を確かめ、`record_llm_usage` で記録し、`save_llm_response` に渡し、項目を「処理済み」にします。処理済みの項目の結果がもう一度渡っても、何もしません。結果のない項目は、`Retryable` として扱います。
8. **Provider側を消します。** 全件を処理したら `delete` を呼び、成功したら行を消します。失敗したら「削除待ち」にして、後で試し直します。

結果ごとの扱いは次のとおりです。

| 結果 | 扱い |
| --- | --- |
| 応答があり、保存が `Saved`・`Published` | 進んだものとして数えます。同じ会話の次のチャンクは、次の一覧に出ます |
| 応答があり、保存が `Stale` | 準備し直して、次のバッチに載せます。費用は戻りません |
| 応答があり、保存が `Invalid` | 同期の経路と同じく、何回で諦めるかを数え、続けば `mark_llm_failed` で印を付けます |
| `Refused`（Providerが、その要求を不正として断った） | `Invalid` と同じく数えます |
| `InvalidResponse`（応答がAPIの形でない） | 印を付けず、次のバッチに載せます。続くときは、Workerが止めて記録します |
| `Retryable`（Provider側の失敗、期限切れ、取消し） | 印を付けず、次のバッチに載せます |
| バッチ全体の失敗、認証の失敗、混雑 | 対象には印を付けません。Providerや設定の問題として、Workerが記録します |

- **失敗の回数は、札の指紋ごとに数えます。** 同じ結果を読み直しても、1回です。入力や生成の設定が変わったら、数え直します。
- **`mark_llm_failed` が `false` を返したら、一覧を取り直します。** 札が今のデータと合わないという合図です。
- **使用量の記録は、同じ送信の結果なら、同じ `call_id` を使います。** 読み直しても二重に記録されません。送り直した項目には、新しいIDを付けます。
- **取消しで戻った項目には、使用量を記録しません。** 同期の経路の規則と同じです。取消しの前に終わっていた項目と、期限切れの項目は、記録します。
- **Scopeが消えていると、`record_llm_usage` は `UnknownScope` を返します。** そこで止めず、その項目を処理済みにして、Provider側の削除まで進めます。
- **長い会話は、往復を重ねます。** 1回のバッチが終わるたびに、次のチャンクが一覧に出ます。往復の時間は、確認では約5分のことも、15分以上のこともありました。
- **キャッシュは5分のままにします。** 1時間のキャッシュは書き込みが2倍の単価で、確認では5分のままで6件中5件に命中しました。

## 8. Provider側に残るデータ

バッチでは、結果を回収して消すまで、要求と応答を後から取り出せる形で、Providerに置くことになります。同期の呼出しでは、この形では置きません。Providerが内部でどう保持するかは、どちらの経路でも、各社の規約によります。

| | `anthropic` | `openai` |
| --- | --- | --- |
| 残るもの | バッチ（要求と結果） | 入力・出力・エラーのファイル |
| 回収の後 | `delete` ですぐ消します | `delete` ですぐ消します |
| Workerが動いているとき | バッチが終わり（最長24時間）、Workerが結果を処理して消すまで | 同じ |
| Workerが戻らないとき | 最長29日残ります。期限は指定できません | 入力は25時間、出力は作られてから24時間で消えます |
| 処理中の削除 | できません。先に取消しが要ります | 入力ファイルは消せます（その後のバッチの進み方は確かめていません） |

- **忘却と送信を、Workerが調停します。** 準備の後、送信の前に忘却が確定すると、忘却した内容を送ってしまいます。同じScopeの忘却・Scopeの削除と、「準備してから送るまで」を、同時に進めないようにします。
- **送信中の項目に忘却がかかったとき**: 取り消さず、バッチが終わるまで待ちます。届いた応答は `Stale` になるので、保存されません。全件を処理した後の `delete` で、Provider側からも消えます。忘却した内容がProvider側に残るのは、バッチが終わるまで（最長24時間）と、Workerが消すまでの間です。取り消す案は採りませんでした（9.1）。
- **Workerが止まっていた後**: 起動のとき、表に残るバッチを、終わっていれば回収して消し、終わっていなければ待ちます。`anthropic` の29日は、この処理で補います。表に残らなかったバッチは、探し直し（7.3の5）で見つけます。
- **`openai` の出力の期限を24時間にする理由**: Workerが24時間以上止まると、結果を失います。送り直せば済み、費用は小さいので、残る期間を短くする方を採りました。

## 9. 採らなかった案と未決

### 9.1 採らなかった案

| 案 | 採らなかった理由 |
| --- | --- |
| `anthropic` だけに入れる | 片方のProviderだけ費用が半分になるのは、中途半端です |
| `gpt-6-luna` はFlexで済ませる | 終了が予告された機能に頼ることになります |
| `openai` のBackground mode | 値引きが30〜40%で、バッチより小さいです。仕組みは調べていません |
| `entity`・`claim` もバッチにする | `entity` は、同じ名前のEntityを1件ずつ順に判定するので、N件でN回のバッチになります。2つの段階を合わせても、費用は全体の約3%です |
| 送信中の状態を `core` に持たせる | `core` はJobを持たない、という分担に反します |
| 1つの会話のチャンクを、まとめて準備して1回で送る | 次のチャンクの準備は、前の保存で進んだ読み位置から始まります。まとめて準備するには、札の検査を作り直す必要があります。まず直列で入れ、遅さが問題になったら見直します |
| 届いた応答に対して準備し直す | 前の入力への応答を、今の入力の札で保存できてしまいます（5章） |
| キャッシュを1時間にする | 書き込みの単価が2倍です。5分のままで命中しました |
| 一覧に、送信中の対象を渡して除かせる | 渡す量に上限がありません（6.1） |
| 送信中の項目に忘却がかかったら、バッチを取り消す | 同じバッチのほかの項目を送り直すことになり、終わっていた分の費用のほかに、手順も増えます。取消しにかかる時間は、確認では約30秒〜10分で、処理が始まった後の `anthropic` では確かめていません。待つ方が単純で、残る時間の上限（24時間）もはっきりしています |

### 9.2 実装の前に決めること

- **探し直しを、実際の呼出しで確かめること。** `anthropic` はバッチの一覧と、終わったバッチの結果の先頭の1件で、`openai` はバッチとファイルの一覧と `metadata` で、自分の送信を見分けます。どちらも、文書の記述をもとにした設計で、呼んで確かめていません。確かめられなければ、「受付不明」の扱いを決め直します。同じAPIキーをほかの用途と共有していると、`anthropic` では、ほかの用途のバッチの結果の先頭の1件を読むことになります。消すのは、自分の送信と分かったものだけです。
- **`openai` の出力の期限。** 24時間を案にしています（8章）。

### 9.3 対象外と、確かめていないこと

- **遅れて付く失敗の印**: `plan` の失敗の印は、会話に付きます。印の付いた会話は、後からMemoryを足しても、一覧に出ません。忘却で印が外れた後でも、範囲の外の忘却なら前の札はまだ使えるので、前の試行の失敗で印を付け直せます。どちらも今の同期の経路にある動きで、バッチでは、準備から失敗までの時間が延びる分、起きやすくなります。この設計では `core` を変えず、失敗の回数を札の指紋ごとに数える規則（7.3）で抑えます。`core` の側で防ぐかどうかは、別の設計で扱います。
- **キャッシュに書いたToken数の欄**: 費用を記録から正確に出すなら要ります（6.2）。
- **バックアップの復元をまたいだ結果**: DBを復元して、準備のときと同じ状態に戻ると、復元の前に送った項目の札がまた通ります。応答は、その入力に対するものなので、保存しても誤りではありません。対処は足しません。
- **大きなバッチでのキャッシュの命中率**: 6件で確かめただけです。数千件のバッチでは下がる可能性があります。全部外れても、費用は約38%減る見込みです。
- **混雑時の往復の時間**: 小さなバッチでも、5分から15分以上までばらつきました。長い会話の遅さは、実際の取込みで測ります。
- **`openai` の、入力ファイルを消した処理中のバッチの扱い**: 確かめていません。
- **`openai` のエラーファイルの期限**: `output_expires_after` に従うかは、確かめていません。
- **`openai` の `custom_id` の上限**: 512文字と記号入りのIDは検証を通りましたが、完走は確かめていません。`anthropic` の規則を満たすIDを使うので、設計には影響しません。

## 10. 変更の一覧

| 場所 | 変更 |
| --- | --- |
| `api.rs` | `BatchGenerator` と、その引数と戻り値の型（`SubmissionId`・`BatchItem`・`BatchReceipt`・`SubmitError`・`BatchRefusal`・`Recovery`・`BatchState`・`BatchEnd`・`BatchResult`・`BatchReply`・`BatchItemError`・`BatchItemEnd`） |
| `api/generation.rs` | `HttpGenerator` の `BatchGenerator` の実装。要求の本文と応答の読取りを、同期の経路と共有します |
| `api/transport.rs` | `GET`・`DELETE`・ファイルの送信（`multipart/form-data`）と、大きな応答を1行ずつ読む処理 |
| `llm/ticket.rs` | `Ticket::to_bytes`・`Ticket::from_bytes`、入力の組み立てと応答の読み方の版 |
| `llm.rs`・`llm/extraction.rs` ほか | `list_llm_work` の続きの位置（`LlmWorkCursor`・`LlmWorkPage`） |
| `usage.rs`・`schema.sql` | `llm_usage.batch`、`LlmUsageRecord::batch`、集計の分け方 |
| 呼び出し側 | `examples/`、統合テスト、SQLを直接書くテストの準備。`list_llm_work` の戻り値と `LlmUsageRecord` の欄が変わります |

## 11. 文書の更新

実装のときに、次の文書を直します。

- [EmbeddingとLLMのAPIの部品](../design/api-clients.md): バッチの要求、Providerごとの差、期限の値、通信の規則。
- [知識グラフ構築時のLLM呼出し](../design/llm-execution.md): 呼出しの流れのバッチの経路、札の直列化、一覧の続き、使用量の記録。
- [Workerの責務](../design/worker-responsibilities.md): 送信中の表、経路の選び方、手順、Provider側のデータの削除、忘却との調停。
- [DBの設計](../design/database.md): `llm_usage.batch`。
- [Memoryと知識グラフのアーキテクチャ](../design/memory-and-knowledge-graph.md): 使用量の記録の説明。

## 12. テスト

- **要求の形**: テスト用のサーバーで、両方のProviderの送信の本文を固定します。本文の1件が、同期の経路の本文と一致することを確かめます。
- **送る前の検査**: 件数・バイト数・鍵の重複・入力の上限の違いを、何も送らずに断ること。
- **受け付けたか分からない失敗**: 時間切れと切断で `Unknown` を返し、何も消さないこと。4xxで `NotSent` を返し、`openai` では上げたファイルを消すこと。探し直しが、見つかった・ない・まだ分からない、を返すこと。
- **結果の読取り**: 成功・Providerが断った要求・Provider側の失敗・期限切れ・取消しのそれぞれと、順が入れ替わった結果、知らない鍵と重複した鍵、途中で切れた結果、`openai` の出力とエラーのファイルの片方だけがある場合、バッチ全体の失敗。
- **削除**: `openai` で、あるファイルだけを消すこと、2回目の削除が成功すること。
- **通信の規則**: `GET`・`DELETE`・ファイルの送信で、リダイレクトをたどらないこと、上限を超える応答を断ること、取消しで止まること。
- **札**: 直列化して読み戻した札で保存できること、データが変わった後は `Stale` になること、準備の後にMemoryを足しても最初の `plan` の札で保存できること、`entity`・`claim` の札は `None` を返すこと、知らない版の印は `Invalid` になること。
- **一覧の続き**: 101件目より後の対象を取れること、ページの間でデータが変わっても失敗しないこと。
- **使用量**: バッチの欄で集計が分かれること、同じ `call_id` の再送が二重に記録されないこと。
- **Workerの受入条件**（Workerの実装のとき）: 送信の前後で止まった後の再開、同期とバッチの予約の競合、混ぜて載せた `plan` と `contents` の生成の識別子、結果の読み直しで失敗の回数が増えないこと、Scopeが消えた後に削除まで進むこと。
- **実際の呼出し**: 評価の道具に、バッチで送る経路を足すかどうかは、実装のときに決めます。

## 13. 後からの変更

### Codexの敵対的レビュー（2026-11-24）

指摘11件のうち、9件を反映し、2件は一部だけ反映しました。

| 指摘 | 反映 |
| --- | --- |
| 行を先に書いても、Providerが受け付けたか分からない状態が残る | 送信のID、`Unknown` と `recover`、表の「受付不明」を足しました（4章・7章）。探し直しを確かめることを、実装の前の条件にしました（9.2） |
| 忘却の後に残る期間「最長24時間」は成り立たない。準備と送信の間の忘却で、忘却した内容を送れる | 残る期間の書き方を直し、確かめていないことを分けました（3章・8章）。忘却と送信の調停を足し、送信中の扱いを未決に戻しました。その後、取り消さずに待つ形に決めました（8章・9.1） |
| 一覧の後で送信中を除くと、101件目より後に届かない。同期とバッチで二重に送れる | 一覧の続きの位置を足しました（6.1）。予約を、同期とバッチで共有します（7.1） |
| 遅れて付く失敗の印が、送っていないMemoryまで隠す | 一部を反映しました。今の同期の経路にある動きなので、`core` は変えず、回数の数え方の規則と、認証や混雑で印を付けない規則を足しました（7.3・9.3） |
| 指紋は、応答と札の組までは確かめない。復元の後に、使った札がまた通る | 一部を反映しました。項目の鍵を札から作ります（5章・7.1）。復元は、保存しても誤りではないので、対処を足しませんでした（9.3） |
| 混ぜて載せたときと再起動のときに、生成の識別子を復元できない。整形を変えた `core` で、前の応答を読んでしまう | 結果から生成の識別子を外し、送信のときに記録します（4.1・7.1）。札に、入力の組み立ての版を足しました（5章） |
| 結果の一部だけの回収と、処理済みの項目からの再開を表せない | 結果を1件ずつ渡す形にし、終了の理由、項目の状態、`UnknownScope` の扱いを足しました（4.1・7章） |
| 通信の規則と、送る前の検査が足りない。控えを読み戻す手段がない | `check`、控えの変換、通信の規則、全体の上限を足しました（4章） |
| `batch` の欄だけでは費用を再現できない。失敗の使用量と `InvalidResponse` の扱いがない | 制約として書き、使用量と `call_id` の規則、`InvalidResponse` の扱いを足しました（6.2・7.3） |
| 24時間待つ取込みを基準に、作り直しの遅れまで許している | 経路の選び方を足しました（7.2） |
| 変更の一覧とテストが、公開の型と再開の動きを覆っていない | 足しました（10〜12章）。`claim` の札を直列化しないことも書きました（5章） |
