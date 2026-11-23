# 生成のモデルやプロンプトを変えたときの作り直し（設計案）

- **作成日**: 2026-11-23
- **最終更新**: 2026-11-23（Codexの敵対的レビューを反映し、実装しました）
- **ステータス**: 実装済み（`feat/rebuild-outdated-knowledge`）。動きの説明は、関連文書に移しました。この文書は、決めた理由と採らなかった案の記録です
- **関連文書**:
  - [知識グラフ構築時のLLM呼出し](../knowledge-graph-llm-execution.md)（特に「プロンプト・Schemaを変えたとき」）
  - [Memoryと知識グラフのアーキテクチャ](../memory-knowledge-graph-architecture.md)（「途中の状態と印」「作り直し」）
  - [Workerの責務](../worker-responsibilities.md)
  - [DBの設計](../database.md)

---

## 1. 背景

今の `core` では、生成のモデルやプロンプトを変えたときに、次のことが起きます。

| 変えたもの | 自動で起きること |
| --- | --- |
| `plan`・`contents` のプロンプト | 何も作り直しません。進行中の抽出だけが、新しいプロンプトで続きます |
| `entity`・`claim` のプロンプト | 前の指紋で比べた組が一覧に戻り、比べ直されます |
| 生成のモデル・effort | 何も起きません。どの指紋にも入っていません |

ここには、対処が要る穴が3つあります。

1. **判断だけをやり直す手段がありません。** モデルやeffortを変えたときに `entity`・`claim` の判断をやり直すには、`core` を入れ替えてプロンプトの指紋を変えるか、会話を丸ごと抽出し直すしかありません。
2. **抽出に使った生成が記録されていません。** 会話の抽出に使ったプロンプトもモデルも残らないので、古いもので抽出した会話だけを選べません。
3. **作り直す会話を選ぶ操作がありません。** `rebuild_conversation` は会話を1つずつ受け取りますが、会話の一覧を返す操作がありません。Workerは `export_memories` で全Memoryを読んで会話IDを集めることになります。

## 2. 方針

`core` はJobを持たず、いつ何を実行するかはWorkerが決める、という今の分担を保ちます。`core` は、古くなったものを見分ける材料と、やり直しを始める操作だけを足します。

| 穴 | 対処 | 足す操作・表 |
| --- | --- | --- |
| 1 | 段階・Scopeごとに「判断の回」を持ち、回を進めると、それまでの判断が一覧に戻るようにします | `reopen_llm_judgments`、`llm_judgment_round` |
| 2 | 生成が応答と一緒に識別子を返し、保存のときに、`core` がプロンプトの指紋と一緒に、会話ごとに記録します | `GeneratorId`、`llm_origin`、`extraction_origin` |
| 3 | 古いプロンプトか、受け入れる生成以外で抽出した会話を、少しずつ返します | `list_outdated_conversations` |

どの対処も、自動ではやり直しません。モデルやプロンプトを変えるたびに全部を作り直すと、LLMの費用が大きく、作り直しの間はその会話の知識が検索に出ないためです。

## 3. 判断の比べ直し（穴1）

### 3.1 判断の回

`entity`・`claim` の段階について、Scopeごとに「判断の回」（0から始まる整数）を持ちます。候補の組に書く比べ済みの印を、プロンプトの指紋そのものから、プロンプトの指紋と回から作る値に替えます。

```text
比べ済みの印 = FieldHasher("llm-judgment-mark").bytes(プロンプトの指紋).int(回)
```

回を1つ進めると、今の印が変わるので、それまでに比べた組がすべて「前の印で比べた組」になり、一覧に戻ります。プロンプトの指紋が変わったときと同じ扱いになるので、一覧の順（まだ比べていない組が先、前の印の組が後）、比べ直すまで前の判断が有効なこと、比べ直した組ごとに前の判断を閉じることは、今のままです。印は32バイトのBLOBのままなので、`NULL`・今の印より前・後の3つに分けて読む今の範囲の読取りも、そのまま使えます。

```sql
CREATE TABLE llm_judgment_round (
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    stage TEXT NOT NULL CHECK (stage IN ('entity', 'claim')),
    round INTEGER NOT NULL CHECK (round >= 1),
    PRIMARY KEY (scope_id, stage)
) STRICT, WITHOUT ROWID;
```

行がないときの回は0です。

### 3.2 操作

```rust
/// Makes every judgment of the stage in the Scope pending again.
/// The current judgments stay in effect until they are judged again.
///
/// # Errors
/// - [`Error::Invalid`] for `Stage::Plan` or `Stage::Contents`.
/// - [`Error::UnknownScope`] for an unknown Scope.
pub fn reopen_llm_judgments(&self, stage: Stage, scope_id: ScopeId, cancel: &Cancel) -> Result<()>
```

書込みは、`llm_judgment_round` の1行を足すか、回を1つ進めるだけです。候補の組の行は書き換えません。そのため、組が何十万あっても、書込みの時間は変わりません。

### 3.3 一覧・準備・保存の変更

- `entity`・`claim` の一覧・準備・保存で、`prompt::for_stage(stage).fingerprint()` を使っている所を、そのScopeの今の印に替えます（[entity.rs](../../crates/memnive-core/src/llm/entity.rs)、[claim.rs](../../crates/memnive-core/src/llm/claim.rs)）。印は、その操作のトランザクションの中で読みます。
- **札に印を入れます。** `claim` の札は、入力の指紋に印を入れます（[llm.rs](../../crates/memnive-core/src/llm.rs) の `input_hasher` は、判断の段階では、プロンプトの指紋の代わりに印を使います）。保存と `mark_llm_failed` は、今の印で入力を作り直して比べます。`entity` の札は、比べる内容と一緒に印を持ち、保存と `mark_llm_failed` が共通に使う `matches_ticket` で、今の印と比べます。準備の後に回が進んだら、その札は `Stale` になり、失敗の印も付きません。前のモデルで作った応答が、新しい回の判断として記録されないようにするためです。
- `claim_judgment` には、印ではなく、判断を作った生成の記録（[4.3](#43-記録の表)）を書きます（[10章](#10-後からの変更)で変えました）。印は「今の回で比べたか」を表すだけで、履歴には残しません。
- 列の名前は、意味に合わせて `compared_fingerprint` を `compared_mark`、`judged_fingerprint` を `judged_mark` に替えます。

Workerは、生成を切り替えてから回を進め、回を進めた後は前の生成で呼び出しません。回を進める前に準備した札は `Stale` になりますが、回を進めた後に準備して前の生成で呼んだ応答は、新しい回の判断として保存されるためです。

### 3.4 失敗の印

回を進めても、失敗の印は外しません。プロンプトが変わったときと同じです。モデルを替えて失敗した対象をもう一度試したいときは、Workerが `clear_llm_failures` も呼びます。2つを分けておくのは、印を外さずに判断だけをやり直したい場合があるためです。

### 3.5 採らなかった案

- **生成の識別子を印に入れて、自動でやり直す案。** 一覧のたびに、Workerが今の生成を渡します。Workerが失敗したときに別の生成へ切り替えると、組ごとに違う生成の判断が混ざり、どちらで一覧を取っても、もう一方の判断が一覧に戻り続けます。また、`list_llm_work` の引数が増えます。
- **組の印を書き換える案。** `UPDATE ... SET judged_fingerprint = NULL` のように、組の行を書き換えます。今のテストの補助（[judge.rs](../../crates/memnive-core/src/llm/judge.rs) の `age_judgments`）はこの形です。組が20万あるScopeでは、1つの書込みが長くなり、その間ほかの書込みが待ちます。回の方式なら、書くのは1行です。

## 4. 抽出に使った生成の記録（穴2）

### 4.1 生成の識別子

Vectorの接続先IDと同じ形で、生成にも32バイトの識別子を持たせます。識別子は、実際の呼出しに使った設定から作り、応答と一緒に返します。

```rust
/// Identifies the model and settings that produced a response.
pub struct GeneratorId([u8; 32]);

pub trait Generator: Send + Sync {
    fn input_limit_bytes(&self, stage: Stage) -> u32;
    /// The identifier of this stage's calls, for `list_outdated_conversations`.
    fn generator_id(&self, stage: Stage) -> GeneratorId;
    fn generate(&self, request: &LlmRequest, cancel: &Cancel) -> Result<Reply, ApiError>;
}

pub struct Reply {
    pub text: String,
    pub usage: TokenUsage,
    pub stop_reason: Option<String>,
    /// The identifier of the settings this call used.
    pub generator_id: GeneratorId,
}
```

`HttpGenerator` は、次のものから作ります。

| 入れるもの | 理由 |
| --- | --- |
| Provider・モデル | 応答を作るもの |
| その段階のeffort・`max_tokens` | 同じモデルでも、推論の量と出力の枠で応答が変わります |
| その段階の入力の上限 | `plan` では、入力の上限でMemoryの区切りが変わり、抽出の結果が変わります |
| 要求の組み立ての版（`core` の定数） | Anthropic向けにSchemaを変換するなど、送る内容を変える処理の変更を表します。要求の本文を固定するテスト（[generation.rs](../../crates/memnive-core/src/api/generation.rs) の `request_bodies_use_model_effort_or_test_override` など）が変わったら、版を上げます |

URLとAPIキーは入れません。同じモデルを別の経路（プロキシなど）で呼んでも、応答の質は変わらないので、作り直す理由にしないためです。Vectorの接続先IDがURLを入れるのは、別のサーバーが同じ名前で別のモデルを返すと、Vectorの空間が合わなくなるからで、生成にはこの事情がありません。

effortと入力の上限が段階ごとに違うので、識別子も段階ごとに違います。たとえば `claude-haiku-5-5` は、`plan` が `xhigh`、ほかが `medium` なので、`plan` とほかの段階で別の識別子になります。

Workerが自分で実装する生成（`codex_cli`・`agent_cli`・ローカルのLLM）は、Workerが、応答を変える設定（モデル・推論の強さ・サンプリングの設定・入力の上限など）から作ります。接続先によって別のモデルが動く経路では、接続先を表す秘密でない名前も入れます。秘密は入れません。指示文とSchemaは `core` が記録するので、入れません。

### 4.2 保存のときに渡す

```rust
pub fn save_llm_response(
    &self,
    ticket: &Ticket,
    response: &str,
    generator: GeneratorId,
    cancel: &Cancel,
) -> Result<SaveLlmOutcome>
```

Workerは、`Reply` の `text` と `generator_id` をそのまま渡します。準備のときではなく、保存のときに、応答と同じ値から渡すのは、1つの札で失敗した後に別の生成で試し直したときや、呼出しの途中で設定を切り替えたときにも、実際に応答を作った生成を記録するためです。ただし、入力の上限が違う生成では、札を使い回せません。要求は準備に使った上限（`LlmRequest::input_limit_bytes`）を持ち、生成は自分の上限と違えば `InputLimitMismatch` で拒みます（実装の後のレビューで足しました。上限が入力の区切りを決めるので、違う上限で区切った入力に、その生成の識別子を記録しないためです）。`entity` の段階でも受け取りますが、記録はしません（[4.4](#44-記録しないもの)）。

### 4.3 記録の表

プロンプトの指紋と生成の識別子の組を、1つの表に1回だけ書きます。抽出の記録は、会話ごとに、使った組を持ちます。

```sql
CREATE TABLE llm_origin (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    stage TEXT NOT NULL CHECK (stage IN ('plan', 'contents', 'entity', 'claim')),
    prompt_fingerprint BLOB NOT NULL CHECK (length(prompt_fingerprint) = 32),
    generator_id BLOB NOT NULL CHECK (length(generator_id) = 32),
    UNIQUE (stage, prompt_fingerprint, generator_id)
) STRICT;

CREATE TABLE extraction_origin (
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    group_id BLOB NOT NULL CHECK (length(group_id) = 16),
    origin_row_id INTEGER NOT NULL REFERENCES llm_origin(row_id),
    PRIMARY KEY (scope_id, group_id, origin_row_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX extraction_origin_by_origin ON extraction_origin(origin_row_id, scope_id, group_id);
```

- **書く時**: `plan`・`contents` の応答を保存して `Saved` か `Published` を返すたびに、その会話と、その段階・今のプロンプトの指紋・渡された識別子の組を、なければ足します。Claimが0件の `plan` の応答や、Topic・Entityが0件の `contents` の応答でも書きます。応答が空でも、その範囲を読んだ判断は、その生成のものだからです。忘却の後のSectionの作り直し（`contents`）でも書きます。
- **消す時**: `rebuild_conversation`・`rebuild_topic` は、その会話の行をすべて消してから、空の途中の状態を作ります。忘却でその会話のMemoryが1件も残らないときも消します。Scopeの削除では、専用のスレッドが小さな書込みに分けて消します。`clear_scope` では、途中の状態や失敗の印と同じく、最初の書込みで消します。名前のないScopeの記録は、どの操作からも読まれないためです。
- **忘却で一部だけ消えたとき**: 行は残します。消えた知識を作った生成の記録が残るので、作り直さなくてよい会話を古いと判定することはあっても、古い会話を見落とすことはありません。
- `claim_judgment` は、今の `prompt_fingerprint` の列を、判断を作った `claim` の応答の `origin_row_id` に置き換えます（[10章](#10-後からの変更)で変えました）。判断の履歴に、どの生成で判断したかを残すためです。
- `llm_origin` の行は消しません。持つのはハッシュだけで、会話の内容は入りません。行の数は、使ったプロンプトと生成の組の数だけです。

### 4.4 記録しないもの

- **Claim・Topic・Entityの行ごとの記録。** 古い会話を選ぶには、会話ごとの記録で足ります。行ごとに持っても、0件の応答は行を作らないので、それだけでは古い生成で抽出した会話を見落とします。
- **共通プロフィールへの所属と名前。** 公開のときに、LLMを呼ばずに作る行もあるためです。同一性判断のやり直しは、判断の回（[3章](#3-判断の比べ直し穴1)）で足ります。
- **Vector。** Vectorは接続先IDで区別しているので、今のままです。

### 4.5 採らなかった案

- **Claim・Topic・Entityの行に記録を持たせる案。** 行を消せば記録も消えるので、忘却で一部だけ消えたときもずれません。ただし、0件の応答で進んだ抽出は記録に残らず、古いモデルが何も取り出さなかった会話を一覧に出せません。また、Topic・EntityはSection順に並ぶので、会話IDの順に、決まった件数で読むのをやめる読み方ができません。
- **使用量の記録（`llm_usage`）を `call_id` で指す案。** 使用量の記録は、Workerが失敗も含めて書くもので、保存と順序や寿命が揃いません。また、`llm_usage` は生成のモデル名を持ちますが、effortを持ちません。

## 5. 古い会話の一覧と作り直し（穴3）

### 5.1 操作

```rust
/// The generators the caller accepts for each stage. `None` compares only
/// the prompt; a list includes every generator the caller may fall back to.
pub struct AcceptedGenerators<'a> {
    pub plan: Option<&'a [GeneratorId]>,
    pub contents: Option<&'a [GeneratorId]>,
}

/// Lists up to `limit` conversations of the Scope that were extracted with
/// an older prompt or with a generator the caller does not accept.
///
/// # Errors
/// - [`Error::Invalid`] if the limit is outside 1–100 or a list is empty.
/// - [`Error::UnknownScope`] for an unknown Scope.
pub fn list_outdated_conversations(
    &self,
    scope_id: ScopeId,
    accepted: &AcceptedGenerators<'_>,
    limit: u32,
    cancel: &Cancel,
) -> Result<Vec<GroupId>>
```

返した会話IDは、`rebuild_outdated_conversation` に渡して作り直します。この操作は、書込みの中で、その会話がまだ古いかを同じ条件で確かめ、古くなければ何もせず `None` を返します（実装の後のレビューで足しました。一覧を取ってから作り直すまでの間に、別の作り直しで新しくなった会話の知識を、また消さないためです）。空の一覧は、すべての会話を古いとする誤りになりやすいので、`Invalid` で拒みます。

Workerは、失敗したときに切り替える予備の生成も、受け入れる生成に入れます。入れないと、予備の生成で作り直した会話が、また古いと判定されて一覧に戻り、作り直しを繰り返します。

### 5.2 古いと判定する条件

`extraction_origin` に、次のどちらかの `llm_origin` の行を指す行がある会話を、古い会話として返します。

- 段階が `plan` か `contents` で、プロンプトの指紋がその段階の今の指紋と違う
- 段階が `plan` か `contents` で、その段階の受け入れる生成の一覧が指定され、その中に生成の識別子がない

進行中の抽出の会話も返します。`core` を入れ替える前に始まった抽出は、新旧のプロンプトの結果が混ざるので、作り直しの対象にするためです。`rebuild_conversation` は途中の状態も消すので、そのまま作り直せます。

### 5.3 読み方

1. `llm_origin` から、古いと判定する行を、行番号の順に選びます。行の数は、使ったプロンプトと生成の組の数なので、少数です。
2. 選んだ行ごとに、`extraction_origin_by_origin` を `(origin_row_id, scope_id)` の範囲で読みます。この範囲では、1つの会話が1行で、会話IDの順に並ぶので、並べ替えずに読めます。
3. 前の行ですでに返すと決めた会話は飛ばし、`limit` 件そろった所で読むのをやめます。読む行の数は、`limit` に古い組の数を掛けた数を超えません。

続きの位置は持ちません。作り直した会話は、その会話の記録が消えてから、受け入れる生成の記録だけを持つので、次の一覧には出ません。Memoryが残っていない会話も、作り直しで記録が消えます。一覧は、作り直すたびに縮みます。

### 5.4 Workerの手順

**生成を替えたとき（例: `gpt-6-luna` から `claude-haiku-5-5` へ）**

1. Scopeごとに、`list_outdated_conversations` に、新しい生成と予備の生成の識別子を渡し、古い会話を少しずつ取ります。
2. 取った会話を `rebuild_outdated_conversation` で作り直し、いつものLLMの実行（`plan` から）で処理します。作り直した会話の `plan`・`contents` が済むまで、次の会話を作り直さないようにすると、検索に出ない会話を少数に抑えられます。Memoryの保存時刻は前のままなので、Workerが `plan` の一覧の保存時刻を見て待つ時間（今は24時間）は、すでに過ぎています。
3. 作り直した会話のClaim・EntityのVectorを、`missing_vector_chunks` で取って保存し直します。保存のたびに、同じScope・同じ接続先のVectorと比べるので、Claim 2万件のScopeでは、Claim 100件の保存に約1.1秒かかります（[Vector](../memory-knowledge-graph-architecture.md#vector)）。
4. Scopeの会話をすべて作り直すまで、`entity`・`claim` の段階は止めます。作り直した会話のClaimと、まだ作り直していない会話のClaimの組を判断しても、相手が作り直しで消えると判断も消え、その呼出しが無駄になるためです。止めている間、作り直した会話のEntityは自分だけのプロフィールのままで、訂正・撤回の判断もありません。すべて作り直した後に、まとめて判断します。
5. すべての会話を作り直すなら、判断の回は進めません。どの組も、作り直したClaim・Entityの新しい組になるからです。会話を作り直さず、`entity`・`claim` の段階の生成だけを替えたときは、`reopen_llm_judgments` を呼びます。

**途中で止まったとき**

| 起きたこと | 会話の状態 | 再開のしかた |
| --- | --- | --- |
| `rebuild_conversation` の直後にWorkerが止まった | 前の知識は消え、空の途中の状態があり、`plan` の一覧に出ます | いつものLLMの実行で続けます。`rebuild_conversation` は送り直しません。送り直すと、途中まで作った知識をまた消します |
| 作り直した会話の `plan`・`contents` に失敗の印を付けた | 知識のないまま残り、`plan`・`contents` の一覧にも、古い会話の一覧にも出ません | Workerは、諦めた理由を記録に残して利用者に知らせ、`clear_llm_failures` で戻すか、入力の上限を大きくして試し直します。前の知識は戻りません |
| 予備の生成で作り直した | 予備の生成の記録を持ちます | 受け入れる生成に予備の生成を入れていれば、一覧に出ません |

失敗の印で知識を失う会話を減らすため、新しい生成でScopeを作り直す前に、いくつかの会話で試すことを勧めます。

**`core` を入れ替えて `plan`・`contents` のプロンプトが変わったとき**

受け入れる生成に `None` を渡し、プロンプトの指紋だけで古い会話を取ります。手順は上と同じです。作り直すかどうか、どの範囲で作り直すかは、Workerか利用者が決めます。

**effortや入力の上限だけが変わったとき（`core` の `GenerationModel` の設定の変更を含みます）**

`HttpGenerator` の識別子が変わるので、新しい識別子を渡せば、変わる前の会話が一覧に出ます。その変更では作り直さないと決めるなら、`None` を渡して、プロンプトの変更だけを見ます。

### 5.5 あわせて直すこと

Claimの候補の組を新しく書いたときに、その調査元の `claim` の失敗の印を外します。今は、Entityの候補の組を書いたときだけ比較元の `entity` の印を外し（[entity/candidates.rs](../../crates/memnive-core/src/llm/entity/candidates.rs)）、Claimの組では外しません（[vector/storage.rs](../../crates/memnive-core/src/vector/storage.rs)）。そのため、作り直しの途中で失敗の印が付いた調査元は、作り直した相手との新しい組ができても一覧に戻りません。比べる相手が増えたらもう一度試せるようにする考え方は、Entityと同じです。

### 5.6 採らなかった案

- **Scopeをまとめて作り直す操作（`rebuild_scope`）。** 1回の書込みで、Scopeの知識を全部消します。消す行の数だけ書込みが長くなり、その間ほかの書込みが待ちます。また、作り直し終えるまで、Scopeの知識が検索に出ません。
- **会話の一覧を返す操作だけを足す案。** 古いかどうかの判定がWorker任せになり、進み具合もWorkerが記録することになります。
- **Workerが作り直しの進み具合を自分で記録する案。** 作り直した会話は、空の途中の状態として `core` に残り、`plan` の一覧に出ます。進み具合は `core` のデータにあるので、Workerが別に記録する必要はありません。

## 6. 変更の一覧

| 種類 | 変更 |
| --- | --- |
| 表 | `llm_judgment_round`・`llm_origin`・`extraction_origin` を足します |
| 列 | `claim_judgment` の `prompt_fingerprint` を `origin_row_id` に置き換えます。`compared_fingerprint`・`judged_fingerprint` を `compared_mark`・`judged_mark` に名前を替えます |
| 索引 | `extraction_origin_by_origin` |
| 型 | `GeneratorId`、`AcceptedGenerators`、`Reply::generator_id` |
| trait | `Generator::generator_id` |
| 操作 | `reopen_llm_judgments`・`list_outdated_conversations` を足します。`save_llm_response` が `GeneratorId` を受け取ります。`rebuild_conversation`・`rebuild_topic`・`forget` が `extraction_origin` を消します |
| 判断 | Claimの候補の組を書いたときに、調査元の `claim` の失敗の印を外します |
| Scopeの削除 | 専用のスレッドが、Scopeの行を消す前に `llm_judgment_round` と `extraction_origin` の行を消します。`clear_scope` では、`extraction_origin` を最初の書込みで消し、`llm_judgment_round` は残します（Scopeは空のまま使い続けるためです） |

スキーマの版と移行は、まだ持ちません（[DBの設計](../database.md#dbを開く)）。この変更の後は、今のDBを `SchemaMismatch` で開けなくなります。今のDBのMemoryは、`export_memories` のJSONLで新しいDBに移し、知識は作り直します。

## 7. 文書の更新

- [知識グラフ構築時のLLM呼出し](../knowledge-graph-llm-execution.md): 「プロンプト・Schemaを変えたとき」を「プロンプト・生成を変えたとき」にし、判断の回・抽出の記録・古い会話の一覧を書きます。`save_llm_response` の引数と、札に印が入ることを書きます。
- [Memoryと知識グラフのアーキテクチャ](../memory-knowledge-graph-architecture.md): 「途中の状態と印」の表に `llm_judgment_round` と `extraction_origin` を足し、「作り直し」に古い会話の一覧を足します。失敗の印が外れる時に、Claimの候補の組を書いたときを足します。
- [Workerの責務](../worker-responsibilities.md): 「生成の接続先」に、識別子の作り方と、生成を替えたときの手順（5.4）を書きます。
- [EmbeddingとLLMのAPIの部品](../api-clients.md): `HttpGenerator` の識別子に入れるものと、URLを入れない理由、要求の組み立ての版を上げる時を書きます。
- [DBの設計](../database.md): `extraction_origin_by_origin` の読み方と、判断の回で組の行を書き換えない理由を書きます。

## 8. テスト

- **判断の回**: 回を進めると、比べ済みの組が、まだ比べていない組の後に一覧に戻ること。比べ直すまで前の判断と所属が有効なこと。別のScopeと別の段階には効かないこと。準備の後に回を進めた札で、保存が `Stale` になり、`mark_llm_failed` が `false` を返すこと（`entity`・`claim` の両方）。失敗の印が残ること。`plan`・`contents` を `Invalid` で拒むこと。Scopeの削除で行が消えること。
- **抽出の記録**: `plan`・`contents` の保存で、会話の記録が足されること。Claimが0件の `plan` の応答と、Topic・Entityが0件の `contents` の応答でも足されること。同じ組み合わせでは `llm_origin` の行が増えないこと。`Stale`・`Invalid` では足されないこと。忘却の後のSectionの作り直しで足されること。作り直しと、Memoryを全部消す忘却で消えること。`clear_scope` で名前のないScopeに移ること。`claim_judgment` が判断の生成の記録を指すこと。
- **生成の識別子**: `HttpGenerator` の識別子が、モデル・effort・`max_tokens`・入力の上限・要求の組み立ての版で変わり、URLとAPIキーでは変わらないこと。`Reply` の識別子が、その段階の `generator_id` と同じこと。
- **古い会話の一覧**: プロンプトの指紋が違う会話と、受け入れる生成にない生成の会話を返し、`None` のときは生成を比べないこと。予備の生成を受け入れる生成に入れると、その生成で作り直した会話を返さないこと。空の一覧を `Invalid` で拒むこと。古いモデルが何も取り出さなかった会話と、進行中の抽出の会話も返すこと。別のScopeの会話を返さないこと。`limit` で止まり、同じ会話を2回返さないこと。`rebuild_conversation` の後に、その会話が出なくなること。Memoryが残っていない会話も、作り直しの後に出なくなること。
- **失敗の印**: Claimの候補の組を書いたときに、調査元の `claim` の印が外れること。
- **大きいScope**: 会話2万件のScopeで、`list_outdated_conversations` の1回の時間が、`limit` と古い組の数で決まり、会話の数で増えないこと（`examples/perf.rs` に足します）。

## 9. 対象外と未決

- **作り直しの間、その会話の知識が検索に出ないこと。** 前の知識を残したまま新しい知識を作り、公開のときに入れ替える形は、別の会話のClaimとの判断や、忘却との関係を整理する必要があるので、この設計に入れません。5.4の手順で、作り直す会話の数を抑えます。この形なら、作り直した会話の `plan` が失敗しても前の知識が残るので、5.4の失敗の印の問題もなくなります。
- **プロンプトと要求の組み立て以外の `core` の変更。** Entityの名前の正規化や、応答の検証の規則が変わっても、プロンプトの指紋は変わりません。`llm_origin` に「抽出の規則の版」（`core` の定数で、規則を変えたときに手で上げます）を足せば、同じ一覧で拾えます。上げ忘れを防ぐ手段がないので、要るかどうかを決めてから足します。
- **生成の表示名。** `llm_origin` はハッシュだけを持つので、どのモデルで作ったかを表示するには、Workerが識別子と設定の対応を持ちます。`core` に表示名の表を持つかは、Dashboardで要るかどうかで決めます。
- **遅れて付いた失敗の印が、新しい候補の組を隠すこと。** `claim` の札の指紋は、入力に入れた候補だけを持ちます。準備の後に、入力に収まらない候補の組が足されると、前の札はまだ今のデータと合うので、その札で後から `mark_llm_failed` を呼ぶと、組を書いたときに外れた印がまた付き、新しい組が一覧に出なくなります。`entity` の札も、札に持つ組だけを今のデータと比べるので、同じことが起きえます。この変更の前は、Claimの組を書いても印は外れなかったので、前より悪くはなりません。[遅れて付く失敗の印](late-failure-marks.md)で、札に組の要約を持たせ、失敗の印のときだけ比べる形で直しました。
- **Vector。** モデルを替えたときの作り直しは、今の接続先IDの仕組みで足ります。Providerがモデル名を変えずに中身を更新したときに気付けないことは、`core` からは見分けられないので、対象外です。

## 10. 後からの変更

実装の後の見直しで、次のことを決めました。

- **受け入れる生成は、段階ごとのままにしました。** 公開の型を減らすために、`plan` と `contents` の受け入れる生成を1つの一覧にする案を考えました。ところが、`Generator::generator_id` は段階ごとに違う識別子を返すとは決まっていません。生成Aの2つの段階の識別子が同じで、`plan` だけを生成Bに替えると、`contents` のために一覧にAを残す必要があり、Aで作った古い `plan` の記録も受け入れてしまいます（Codexのレビューの指摘）。今のモデルの表では、どのモデルも段階ごとに設定が違うので起きませんが、設定が同じモデルや、Workerが書く生成では起きるので、段階ごとの `AcceptedGenerators` を残しました。
- **`claim_judgment` から `origin_row_id` を消しました。** 書くだけで、読むところがありませんでした。判断をやり直すかどうかは判断の回（3章）で決まり、判断の記録を読んで決めることはありません。`entity` の判断も記録していなかったので、2つの段階でそろいます。`llm_origin` は抽出の段階（`plan`・`contents`）だけを持ちます。スキーマが変わるので、これより前のDBは `SchemaMismatch` で開けません。
