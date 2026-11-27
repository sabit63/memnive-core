# 生成の手順を `core` で回す（設計案）

- **作成日**: 2026-11-27
- **ステータス**: 設計案（承認済み・`core` は実装済み、Worker は未対応）。6 章の 5 つの判断は 2026-11-27 に利用者が承認し、同日 10 章の変更を加えました
- **関連文書**:
  - [Workerの責務](../design/worker-responsibilities.md)（「LLMの実行」）
  - [知識グラフ構築時のLLM呼出し](../design/llm-execution.md)（「呼出しの流れ」）
  - [EmbeddingとLLMのAPIの部品](../design/api-clients.md)（「役割の分け方」）
  - [判定の段階の Vector の前提を `core` で確かめる](judgment-vector-readiness.md)

## 目次

- [1. 背景](#1-背景)
- [2. 方針](#2-方針)
- [3. 確かめたこと](#3-確かめたこと)
- [4. 公開 API](#4-公開-api)
- [5. 手順](#5-手順)
- [6. 決めたこと](#6-決めたこと)
- [7. 採らなかった案](#7-採らなかった案)
- [8. 変更の一覧](#8-変更の一覧)
- [9. テスト](#9-テスト)
- [10. 後からの変更](#10-後からの変更)

---

## 1. 背景

境界の線は「いつ・どの生成で呼ぶかは Worker、処理する対象・受け取る形式・手順は `core`」です。生成は呼び出しのたびに Worker が `&dyn Generator` で渡します（`core` は今の生成を持ちません）。普段は `core` の検証済みの組（`HttpGenerator::new(GenerationModel, ApiKey)`）を渡します。

ところが今は、一覧・準備・呼出し・使用量の記録・保存をつなぐ手順を Worker が書いています。入力の上限を生成から取って準備に渡すこと、上限に収まらない入力や続けて `Invalid` になった応答に印を付けること、`Stale` で準備し直すこと、使用量の値を組み立てることは、どれも `core` の決まりの写しです。

## 2. 方針

`core` に、1 単位の仕事を一覧から保存まで回す `run_llm_step` を足します。Worker は、いつ呼ぶか・どの Scope を渡すか・どの生成を渡すか・方針（何回で諦めるか、`plan` を待つ長さ）を決め、戻り値を見て再試行の待ち方・Provider の状態・記録と通知を決めます。

## 3. 確かめたこと

- Worker は呼出しの直前に `admit()` で、Provider の停止・設定の変更・終了中かを確かめています。`core` が手順を回すと、確かめられるのは手順を呼ぶ前だけです。準備にかかる数ミリ秒の間に設定が変わっても、古い設定で 1 回呼ぶだけです。
- Worker の `lock_writes()` は、LLM の印と Worker の失敗の一覧（`failures`）を「再試行」の操作と食い違わせないためのものです。Vector の保存では、削除された接続先の復活（継ぎ目 B）も防いでいます。
- `core` は `uuid` に依存しているので、使用量の記録の `call_id` を作れます。
- Worker は、取消しの前に返った応答の使用量と保存を、取消しの効かない旗で書いています（呼んだ費用を記録から落とさないため）。
- Worker の失敗の理由コードは `failure_code` にあります（`AUTHENTICATION_FAILED`・`CONNECTION_FAILED`・`TIMEOUT`・`INVALID_RESPONSE`・`MODEL_UNAVAILABLE`（HTTP 404）・`HTTP_ERROR`・`UNKNOWN`）。

## 4. 公開 API

```rust
impl Core {
    pub fn run_llm_step(
        &self,
        query: LlmWorkQuery,
        scope_ids: &[ScopeId],
        generator: &dyn Generator,
        policy: &LlmPolicy,
        cancel: &Cancel,
    ) -> Result<LlmStep>;
}

/// How `run_llm_step` gives up and waits.
pub struct LlmPolicy {
    /// Consecutive invalid responses before the work is marked failed (1 or more).
    pub max_invalid: u32,
    /// For `Plan`: how long after the first pending Memory was saved to wait (0 or more).
    pub plan_min_age_ms: i64,
}

pub enum LlmStep {
    /// No work, or only Scopes waiting for Vectors.
    Idle { waiting_for_vectors: Vec<ScopeId> },
    /// `Plan` work exists but its wait has not passed.
    NotYet { ready_at: i64 },
    /// One unit was processed.
    Ran(LlmStepReport),
}

pub struct LlmStepReport {
    pub scope_id: ScopeId,
    pub target_key: TargetKey,
    /// Generation calls made (0 when the input did not fit).
    pub calls: u32,
    pub outcome: LlmStepOutcome,
}

pub enum LlmStepOutcome {
    Saved,
    Published,
    /// The work changed or vanished; the next step lists it again.
    Stale,
    Marked(LlmMarkReason),
    /// The last call failed; nothing was marked. The caller waits and retries.
    ApiFailed(ApiError),
}

pub enum LlmMarkReason { InputTooLarge, InvalidResponse }

pub trait Generator {
    // 今の 3 つに足す
    /// The Provider identifier recorded with LLM usage (1 to 256 scalars).
    fn provider_id(&self) -> &str;
    /// The model identifier recorded with LLM usage (1 to 256 scalars).
    fn model_id(&self) -> &str;
}
```

- **`Default` の `LlmPolicy`**: `max_invalid = 3`、`plan_min_age_ms = 0`。`plan` を待つ長さは Worker の方針なので、既定は待ちません。
- **部品の API は残します**（判断 3）。`list_llm_work`・`prepare_llm_input`・`save_llm_response`・`mark_llm_failed`・`record_llm_usage` は、テスト・ベンチマーク・将来のバッチのための低い層です。

## 5. 手順

1. `list_llm_work(query, scope_ids, 1)` で 1 件取ります。空なら `Idle`（`waiting_for_vectors` をそのまま返します）。
2. `Plan` で、最初の未処理の Memory の保存時刻 + `plan_min_age_ms` が今より後なら `NotYet`。
3. `invalid = 0` から、次を繰り返します。
   1. `generator.input_limit_bytes(stage)` で準備します。`None`（対象が消えた、Vector 待ちになった）なら `Stale`。
   2. 要求が `None`（上限に収まらない）なら `mark_llm_failed`。`true` なら `Marked(InputTooLarge)`、`false` なら `Stale`。
   3. 生成を呼びます。呼ぶ前と、`Cancelled` が返ったときは、記録せずに `Error::Cancelled` を返します。
   4. 応答が返ったら（成功でも失敗でも）、取消しの効かない旗で使用量を記録します。`call_id` は `core` が作り、時刻と時間は `core` が測り、Provider とモデルの ID は生成から取ります。失敗の理由は 3 章のコードです。
   5. 失敗なら `ApiFailed`。
   6. 取消しの効かない旗で `save_llm_response` を呼びます。`Saved`・`Published`・`Stale` はそのまま返します。`Invalid` なら `invalid += 1`。`max_invalid` に届けば `mark_llm_failed` で `Marked(InvalidResponse)`（`false` なら `Stale`）、届かなければ準備からやり直します。
4. 取消しの旗は、生成を呼ぶ前と準備の中で確かめます。記録と保存の後に旗が立っていれば、結果を返します（書いたものは残ります）。

## 6. 決めたこと

2026-11-27 に利用者が 5 つとも承認しました。

1. **形**: 1 回の呼出しで 1 単位を最後まで回す形にします（7 章）。
2. **Vector の手順は後**: `run_vector_step` は継ぎ目 B（`save_vectors` が削除された接続先を登録し直す）を直してから入れます。今は Worker の `vector_epoch` と書込みロックがそれを防いでおり、保存を `core` の中に入れると守れなくなるためです。
3. **部品の API は残す**: 公開のまま残し、文書では `run_llm_step` を標準の道、部品を低い層と書きます。
4. **印と Worker の失敗の一覧の食い違いは受け入れる**: `core` が印を付けてから Worker が `Marked` を受け取るまでの間に「再試行」が走ると、DB の印は消えたのに Worker の一覧に失敗が残ることがあります。表示が古くなるだけです。根本の対策（Worker の失敗の表示を `core` の印から読む）は別の作業にします。
5. **`Stale` は回さない**: `Stale` はすぐに返し、Worker の次の回で一覧を取り直します。`core` の中で回すと取消しまでの時間が延びるためです。

## 7. 採らなかった案

- **始める・終えるの 2 回に分ける**（`begin_llm_call` → Worker が生成を呼ぶ → `finish_llm_call`）: `admit()` を呼出しの直前に挟め、将来のバッチにも合いますが、Worker が 3 つの呼出しの順を守り、`Invalid` での準備し直しの流れも Worker に戻ります。バッチは設計案の段階で、`admit()` の隙間に実害はないので採りません。バッチを入れるときは別の入口を足します。
- **`core` が今の生成を持つ**（API キーだけを外から設定する）: Scope ごとの送信の許可・予備の生成への切替え・キーの更新を `core` が持つことになり、「`core` は接続ごとの状態を持たない」原則と食い違うので採りません。

## 8. 変更の一覧

`core`:

- `src/llm.rs`（または新しい `src/llm/step.rs`）: `run_llm_step`・`LlmPolicy`・`LlmStep`・`LlmStepReport`・`LlmStepOutcome`・`LlmMarkReason`。
- `src/api.rs`・`src/api/generation.rs`: `Generator` に `provider_id`・`model_id` を足し、`HttpGenerator` で実装します。
- `src/lib.rs`: 新しい型の公開。
- テスト用の偽の生成（`src/llm/tests/prompt_eval.rs` など）と examples を新しい trait に合わせます。

文書: `docs/design/api-clients.md`（役割の分け方）・`docs/design/llm-execution.md`（呼出しの流れ）・`docs/design/worker-responsibilities.md`（LLMの実行）。

memnive: `worker/work/generation.rs` の手順を `run_llm_step` に置き換え、Worker の `Generator` の実装に `provider_id`・`model_id` を足します。

## 9. テスト

- 仕事がないと `Idle`、Vector 待ちの Scope は `waiting_for_vectors` に入ります。
- `Plan` の待ち時間が過ぎていなければ `NotYet` で、生成を呼びません。
- 保存できると `Saved`／`Published`、`calls == 1`、使用量が 1 行記録され、Provider とモデルの ID が生成のものです。
- 入力が上限に収まらないと `Marked(InputTooLarge)`、`calls == 0`、生成を呼びません。
- `Invalid` が `max_invalid` 回続くと `Marked(InvalidResponse)`、`calls == max_invalid`、使用量が `max_invalid` 行です。途中で正しい応答が返れば保存します。
- API の失敗は `ApiFailed` で、使用量に失敗の理由コードが記録され、印は付きません。
- 取消し: 呼ぶ前なら `Cancelled` で何も記録しません。生成が `Cancelled` を返したら記録しません。応答が返った後に旗が立っても、使用量と保存は書かれます。
- `max_invalid == 0` と負の `plan_min_age_ms` は `Invalid` です。

## 10. 後からの変更

### 10.1 レビューで足した処理（2026-11-27、Codex のレビューを Claude が検証して採用）

5 章の手順に次を足しました。どれも手順の意味を変えず、端の場合を正しく扱うためのものです。

- **生成の ID を先に確かめる**: Provider とモデルの ID を、生成を呼ぶ前に使用量の記録と同じ規則で確かめます。費用のかかる呼出しの後で記録が拒まれないためです。
- **保存を先に、記録の失敗は後で返す**: 使用量の記録が DB の都合で失敗しても、応答の保存を済ませてからエラーを返します。費用をかけた応答を落とさないためです。
- **一覧の後に消えた Scope は `Stale`**: 準備・記録・保存・印付けで `UnknownScope` になったら、仕事が消えたものとして `Stale` を返します（記録は Scope と一緒に消えます）。
- **`Invalid` の回数は同じ入力にだけ数える**: やり直しの準備で仕事が前と違えば `Stale` を返します。札で比べますが、両方が会話の最初の `plan` の札（下書きがまだない）のときだけは、モデルに送る入力の文面（`request.input`）で比べます。最初の `plan` の札は DB 全体の最大の Memory の行番号を指紋に含み、別の Scope の保存で変わるためです。文面だけで比べないのは、`claim` の入力が組の ID を文面に出さず、続きの `plan` のまとまりが Memory を `m1` から番号付けし直すので、別の仕事が同じ文面になりうるためです。やり直しで入力が上限に収まらなくなったときも、前の入力は収まっていたので、印を付けずに `Stale` を返します。
- **確かめた ID で記録する**: 最初に確かめた Provider とモデルの ID を、すべての呼出しの使用量の記録に使います。
- **応答したかを返す**: `LlmStepReport::responded` に、最後の呼出しが応答を返したかを入れます。結果が `Stale` でも、通信の失敗の後に Scope が消えた場合があり、結果だけでは Provider の状態を判断できないためです。
- **ほかの呼出し側が付けた印を確かめる**: 準備は失敗の印を確かめないので、`plan`・`contents`・`entity` では準備の後・呼出しの前に印を確かめ、付いていれば `Stale` を返します（`claim` の組は準備が印の付いた組を除きます）。

採らなかった指摘:

- `plan` の待ち時間を準備と同じ読取りで確かめること。一覧と準備の間に最古の Memory が忘却されたときだけ起き、会話の抽出が少し早まるだけでデータは壊れないためです。
- やり直しの間に Memory が忘却され、同じ文面の別の Memory に置き換わったとき `Invalid` の回数を引き継ぐこと。数秒の間に忘却と同じ文面の保存が重なるときだけ起き、引き継いでも `Invalid` になった入力と同じ文面に印を付けるだけです。
- `Ran` にも Vector 待ちの Scope を入れること。Worker の状態表示は `list_llm_work` から待ちを取るので、生成を回す側には要りません。
- 区切れない記録が大量にあるときの一覧の速さ（a27db3f のレビュー）。1 つの書記素が最大の字数を超える本文はほぼ異常な入力だけで、普段の一覧の速さは変わらないためです。その後、区切れない記録そのものをなくしました（[判定の段階の Vector の前提 11.2](judgment-vector-readiness.md#112-区切れない記録をなくす2026-11-27利用者が承認)）。

### 10.2 呼ぶたびに許可を確かめる関数を渡す（2026-11-27、利用者が承認）

`Invalid` のやり直しは `run_llm_step` の中で生成をもう一度呼びます。Worker は送るたびに `admit()` で送信の許可・Provider の停止・設定の変更を確かめていますが、最初の形ではやり直しの前に確かめられず、Scope の送信の許可を取り消した後に最大 `max_invalid - 1` 回送ることになりました。6 章で受け入れたのは「古い設定で 1 回呼ぶ」までなので、利用者の承認を得て形を変えました。

- **変更**: `run_llm_step` に `admit: &dyn Fn(ScopeId) -> bool` を足し（生成の後ろ）、選んだ仕事の Scope を渡して、生成を呼ぶたびに直前に呼びます。上限に収まらない入力と、`Invalid` が続いた応答に印を付ける前にも呼びます（拒まれた生成が印を付けると、切り替えた先の生成でも一覧に出なくなるためです）。`false` なら呼ばず印も付けずに `LlmStepOutcome::NotAdmitted` を返します。何も送らず書かず、仕事は残ります。
- **Scope を渡す理由**: Worker は複数の Scope をまとめて渡すので、どの Scope の仕事が選ばれたかが分からないと、Scope ごとの送信の許可を確かめられません（Codex のレビューの指摘を採用）。
- **あわせて直したこと**: 通信の失敗の間に Scope が消えたときも `Stale` を返します（`ApiFailed` で待たせず、一覧を取り直させるため）。
- **6 章の判断 1 との関係**: 最初の呼出しの前にも確かめるので、3 章で受け入れた「手順を呼ぶ前にしか確かめられない」隙間もなくなります。
- **採らなかった案**: Worker が `max_invalid = 1` を渡してやり直しをさせない案（API は変わらないが、`Invalid` が 1 回で印が付く）と、余分に送ることを受け入れる案。
