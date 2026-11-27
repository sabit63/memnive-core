# 判定の段階の Vector の前提を `core` で確かめる（設計案）

- **作成日**: 2026-11-26
- **ステータス**: 設計案（承認済み・実装中）。7 章の 4 つの判断は 2026-11-26 に利用者が承認し、判断 2・3 は同日 11.1 のとおり変更しました。区切れない記録の扱いは 2026-11-27 に 11.2 のとおり変更しました
- **関連文書**:
  - [Workerの責務](../design/worker-responsibilities.md)（「LLMの実行」「Vectorの実行」）
  - [知識グラフ構築時のLLM呼出し](../design/llm-execution.md)（「呼出しの流れ」）
  - [Memoryと知識グラフのアーキテクチャ](../design/memory-and-knowledge-graph.md)（「Vector」）

## 目次

- [1. 背景](#1-背景)
- [2. 方針](#2-方針)
- [3. 確かめたこと](#3-確かめたこと)
- [4. 公開 API](#4-公開-api)
- [5. `core` の中の変更](#5-core-の中の変更)
- [6. Workerの手順](#6-workerの手順)
- [7. 決めたこと](#7-決めたこと)
- [8. 採らなかった案](#8-採らなかった案)
- [9. 変更の一覧](#9-変更の一覧)
- [10. テスト](#10-テスト)
- [11. 後からの変更](#11-後からの変更)

---

## 1. 背景

同一性判断（`entity`）と訂正・撤回の調査（`claim`）は、その Scope の Claim・Entity の名前・Entity の説明の Vector が揃ってから動かす決まりです。名前の候補だけで先に判断すると、後から Vector が候補の組を足したときに判断がやり直しになり、Entity の所属が後から変わるためです。

今はこの決まりを Worker が守っています。

1. `missing_vector_chunks` を 3 種類の対象について呼び、何も返らなくなるまで待ちます。
2. 確かめてから `list_llm_work` を呼ぶまでの間に、同じ Scope で `contents` の応答を保存しません。

この決まりは知識グラフの正しさを守る不変条件ですが、`core` の外にあります。そのため次の問題があります。

- 確かめる読取りと一覧の読取りが別で、間に書込みが入れます。2 の決まりは、Worker の生成が 1 本のスレッドで段階を順に回す構造で結果として守られているだけで、明示的な排他はありません。
- `core` を Worker 以外（CLI・examples・別の呼び出し側）から使うと、同じ決まりを書き直す必要があります。
- Worker は確かめるためだけに `missing_vector_chunks` で本文を読み、片に分けています。

## 2. 方針

判定の段階の一覧に Vector の接続先を必ず渡し、`core` が一覧と同じ読取りの中で前提を確かめます。

- `core` は「今の接続先」を持たないままです。`missing_vector_chunks`・`save_vectors` と同じく、接続先は操作のたびに呼び出し側が渡します。
- 接続先を渡すことが「Vector を使う」という意思表示になるので、「まだない」と「これからも保存しない」の区別がつきます。Vector を使わない呼び出し側は、判定の段階を一覧できません。
- 前提が満たされず外した Scope は、戻り値で知らせます。

## 3. 確かめたこと

- `claim_candidate`・`entity_candidate` は `target_id` を持ちません。候補の組は `save_vectors` が保存のときに、同じ接続先の近い記録から書きます（[vector/storage.rs](../../crates/memnive-core/src/vector/storage.rs) の `write_candidate_pairs`）。
- Worker の状態表示（memnive の `worker/dispatcher/work.rs`）は、判定の段階の未処理の件数を `list_llm_work` から数えています。`core` が Scope を外すだけでは「判定するものがない」と「Vector を待っている」を区別できなくなります。
- memnive は `core` を git の rev で固定しています。`core` を先に変え、後から rev を上げられます。
- `core` の Entity のテストの多くは、Vector なしで名前の候補だけを使って判定を回しています。

## 4. 公開 API

```rust
/// What `list_llm_work` lists.
#[derive(Clone, Copy, Debug)]
pub enum LlmWorkQuery<'a> {
    /// Claim extraction.
    Plan,
    /// Topic and Entity creation.
    Contents,
    /// Entity identity judgment, only in Scopes ready for the target.
    Entity(&'a VectorTarget),
    /// Correction and withdrawal review, only in Scopes ready for the target.
    Claim(&'a VectorTarget),
}

impl LlmWorkQuery<'_> {
    /// The stage this query lists.
    pub const fn stage(&self) -> Stage;
}

/// What `list_llm_work` returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmWorkList {
    /// The work, at most `limit` units.
    pub work: Vec<LlmWork>,
    /// The given Scopes left out because a published Claim, Entity name or
    /// Entity description has neither a Vector for the target nor a failure
    /// mark. Sorted and without duplicates. Always empty for `Plan` and
    /// `Contents`.
    pub waiting_for_vectors: Vec<ScopeId>,
}

impl Core {
    pub fn list_llm_work(
        &self,
        query: LlmWorkQuery<'_>,
        scope_ids: &[ScopeId],
        limit: u32,
        cancel: &Cancel,
    ) -> Result<LlmWorkList>;
}
```

- **準備の段階**: 1 つの Scope について、Claim・Entity の名前・Entity の説明のどれかに、Vector も失敗の印もない対象（`missing_vector_chunks` が返す対象と同じ条件）が 1 つでもあれば、その Scope は待ちです。Memory の Vector は条件に入りません。
- **一覧との関係**: 待ちの Scope からは仕事を返しません。待ちの Scope は `limit` に数えません。`work` が `limit` に達しても、渡されたすべての Scope の準備を確かめて `waiting_for_vectors` を埋めます。
- **同じ読取り**: 準備の確認と一覧は 1 回の読取りの中で行います。
- **エラー**: `limit` の範囲外は今と同じく `Invalid` です。接続先の次元か最大字数が 0 なら `Invalid`、登録と違う値なら `VectorTargetMismatch` です。未登録の接続先は「Vector がまだ 1 つもない」として扱います。
- **`prepare_llm_input`・`save_llm_response`・`mark_llm_failed`** は変えません。接続先を受け取りません（7 章の判断 3）。

## 5. `core` の中の変更

- `vector` モジュールに、Scope の準備を確かめる `pub(crate)` の関数を足します。中身は `SubjectStorage` の新しい SQL（`missing_sql` と同じ `eligible`・Vector・失敗の印の条件を `EXISTS` で 1 行だけ調べるもの）を、Claim・Entity の名前・Entity の説明について引くことです。どの対象を数えるかの条件は `vector` モジュールだけが持ちます。
- `llm.rs` の `list_llm_work` は、`LlmWorkQuery` の段階で分岐します。`Entity`・`Claim` では Scope ごとに準備を確かめ、待ちの Scope を `entity::list`・`claim::list` に渡しません。
- `LlmWork`・`TargetKey` は変えません。

## 6. Workerの手順

- 生成の段階を回すとき、`entity`・`claim` には Vector の接続先を渡した `LlmWorkQuery` を使います。接続先がない、または Scope に Vector が許されていないときは、今と同じく判定の段階を動かさず `EMBEDDING_REQUIRED` を知らせます。これは設定の話なので Worker に残ります。
- `vector_ready` と、`missing_vector_chunks` を 3 回呼ぶ確認を消します。「確かめてから一覧を取るまで `contents` を保存しない」という決まりも要らなくなります。
- 状態表示では、`waiting_for_vectors` に入った Scope の判定の段階を「Vector 待ち」として示します（新しい状態コード。名前は memnive 側で決めます）。

## 7. 決めたこと

2026-11-26 に利用者が 4 つとも承認しました。

1. **形**: 1 つの `list_llm_work` に `LlmWorkQuery` を渡します（8 章の案と比べた理由はそこにあります）。
2. **待ちを返す**: `waiting_for_vectors` を戻り値に入れます。入れないと、状態表示のために Worker が「どの対象が揃えば足りるか」を書き直すことになり、今の漏れが戻ります。判定の対象がまだない Scope も待ちになりますが、Claim の候補の組は Vector の保存で作られるので、これが正しい意味です。
3. **確かめるのは一覧のときだけ**: 一覧を取ってから保存するまでの間に公開された Claim・Entity は、「後から来た記録」と同じ扱いにします。後から来た記録は今も、Vector が保存されて組が足されたときに一覧へ戻ります。準備と保存には接続先を渡しません。
4. **テストの準備は失敗の印**: 名前の候補だけを試すテストでは、判定の対象に `mark_vector_failed` で印を付けて準備を満たします。ダミーの Vector を保存すると候補の組ができて入力が変わるためです。`testing` 機能の `TestDb` にこの補助を足します。

## 8. 採らなかった案

- **今のまま文書で守る**: 1 章の問題が残ります。
- **判定専用の関数に分ける**（`list_judgment_work(JudgmentStage, &VectorTarget, …)`）: 型で縛るには `ExtractionStage`・`JudgmentStage` を `Stage` と並べて持ち、変換が散らばります。縛らなければ `list_llm_work(Stage::Entity)` を実行時に拒むことになり、同じことをする道が 2 つ残ります。`Stage::ALL` を回す呼び出し側（Worker・状態表示・`live`・`perf`）も関数ごとに分岐が要ります。
- **有効な接続先を DB に持つ**: 「`core` は今の接続先を持たない」原則を崩し、接続先の切替えや削除に状態が付きます。
- **準備のときにも確かめる**: 判断 3 のとおり、一覧の後に来た記録は普段の「後から来た記録」と区別できないので、確かめても防げるものが増えません。

## 9. 変更の一覧

`core`:

- `src/llm.rs`: `LlmWorkQuery`・`LlmWorkList` を足し、`list_llm_work` の引数と戻り値を変えます。
- `src/vector.rs`・`src/vector/storage.rs`: Scope の準備を確かめる関数と SQL を足します。
- `src/lib.rs`: 新しい型を公開します。
- `src/testing.rs`: 判定の対象に失敗の印を付ける補助を足します。
- 呼び出し側: `src/llm/*` のテスト・`src/delete/tests.rs`・`tests/flow.rs`・`examples/perf.rs`・`examples/live.rs`・`examples/hot_entity.rs`。

文書:

- `docs/design/llm-execution.md`（呼出しの流れ）、`docs/design/worker-responsibilities.md`（LLMの実行・Vectorの実行）、`docs/design/memory-and-knowledge-graph.md`（Vector）、`docs/design/over-engineering.md`（`list_llm_work(Stage::Plan)` の表記）。

memnive（`core` の rev を上げた後）:

- `worker/work/generation.rs`・`worker/dispatcher/work.rs` とそのテスト。

## 10. テスト

- 公開済みの Claim・Entity の名前・Entity の説明のどれか 1 つに Vector がないと、`Entity`・`Claim` の一覧は空で、その Scope が `waiting_for_vectors` に入ります。Vector を保存すると一覧に出て、待ちから外れます。
- 失敗の印を付けた対象は、揃ったものとして数えます。
- Memory の Vector がなくても待ちになりません。公開前の Entity も数えません。
- 複数の Scope を渡すと、待ちの Scope をすべて返し、揃った Scope の仕事を返します。`limit` に達しても待ちの Scope をすべて返します。
- `Plan`・`Contents` の `waiting_for_vectors` は常に空です。
- 登録と違う接続先は `VectorTargetMismatch`、次元か最大字数が 0 なら `Invalid` です。未登録の接続先で対象のない Scope は待ちになりません。

## 11. 後からの変更

### 11.1 準備でも確かめる・待ちの意味を狭める（2026-11-26、利用者が承認）

最初の実装を Codex の敵対的レビューにかけ、判断 2・3 の前提が崩れる指摘を受けました。利用者が 2 つとも変更を承認しました。4 章と 7 章は承認前の内容を残し、変更をこの節に書きます。

- **判断 3 の変更（準備でも確かめる）**: 一覧を取った後に `contents` が同じ名前の Entity を公開すると、取得済みの比較元に名前の組が足され、準備はその時点の候補を読むので、Vector のない Entity が入力に入ります。`ready_matches` は判断待ちの候補を待ちますが、Vector のない Entity は比較元としての組をまだ持たないので待ちになりません。後でその Entity が Vector の保存で別のプロフィールへ移ると、比較元の所属が後からずれます。普段の「後から来た記録」なら比較元はその Vector を待つので、判断 3 の「同じ扱い」は成り立ちません。
  - **変更**: `LlmInputRequest` の `stage: Stage` を `query: LlmWorkQuery` に置き換えます。`prepare_llm_input` は `Entity`・`Claim` で一覧と同じ確認を行い、Scope が待ちなら `None` を返します（呼び出し側は一覧を取り直します）。準備から保存までの間に足された組は、その札の判定に入らず未判定のまま残るので、次の一覧で（Scope の Vector が揃ってから）判定されます。`entity` の札は記録した比較だけを確かめ、足された組では `Stale` になりません（`tickets_allow_other_members_to_join_and_new_pairs_do_not_shift_ids`）。
  - **型**: 構造体に参照を持たせないため、`LlmWorkQuery` は `VectorTarget` を値で持ちます（`Entity(VectorTarget)`・`Claim(VectorTarget)`。`VectorTarget` は `Copy`）。
- **判断 2 の変更（待ちの意味を狭める）**: すべての Scope の準備を毎回確かめると、判定の対象がない一覧でも Claim・Entity をすべて調べます。Codex の計測では 10 万 Claim・2 万 Entity で約 114 ms でした。Worker は 200 ms ごとに一覧を取り、前の Worker は対象があるときだけ確かめていたので、何もしていないときの負荷が大きく増えます。
  - **変更**: 準備を確かめるのは、判定の対象がある Scope だけにします。`waiting_for_vectors` は「判定の対象があるのに、Vector が揃っていないので外した Scope」です。件数に達した後の Scope も、対象があるかを 1 件だけ調べ、あれば準備を確かめて待ちを返します。
  - **失うもの**: 対象がまだないまま Vector の保存を待っている Scope は待ちに出ません。状態表示は Vector の未計算の件数を別に出すので、利用者には残りが見えます。
- **採らなかった指摘**: 準備の後に `delete_vectors` や失敗の印の解除をしても札が失効しない、という指摘は採りません。準備のときに揃っていた入力での判断は正しいままで、組の失敗の印が接続先によらず残るのは元の設計（[候補の組と固定する理由](../design/memory-and-knowledge-graph.md#候補の組と固定する理由)）です。

### 11.2 区切れない記録をなくす（2026-11-27、利用者が承認）

`missing_vector_chunks` は、書記素 1 つが接続先の最大の字数を超える記録に失敗の印を付けていました（a27db3f）。一覧が書込みを持つため、接続先の削除と競合しない仕組み（`seen_registered` と読み直し）と、呼び出し側での直列化が要り、Worker は `core` が付けた印に気づけませんでした。利用者が次の変更を承認しました。

- **変更**: 区切りの最後に文字（Unicode scalar）の境目を足します。片の先頭の書記素 1 つだけで上限を超えるときだけ使い、割れるのはその書記素だけです。最大の字数は 1 以上なので、どの本文も区切れます。`missing_vector_chunks` は読むだけに戻し、`VectorRejection::ChunkDoesNotFit` を消します。区切りは Claim 抽出と共有しているので、抽出でも書記素 1 つで入力の上限を超える `plan` の札は、文字で割って送ります。
- **変えないもの**: これまで区切れた本文の区切り方は同じです。文字の境目は、書記素の境目が見つからないときだけ使うためです。保存済みの Vector と片の範囲はそのまま使えます。
- **前に付けた印**: 印は理由を持たないので残ります。外すときは、その接続先の失敗の印をまとめて外します（Worker の `admin.work.retry`）。ほかの理由の印も外れ、その記録は Embedding をもう一度呼んで同じ理由でまた印が付きます。区切れなかった記録は、最大の字数がとても小さい設定か、結合記号を何百も重ねた本文に限られるためです。Claim 抽出で、書記素 1 つが入力の上限を超えて `plan` に付いた印も同じように残ります。こちらは Scope と段階ごとに外します（`clear_llm_failures(Stage::Plan, …)`、Worker では `admin.work.retry` の `llm`・`plan`）。その Scope のほかの `plan` の印も外れます。
- **受け入れる欠点**: 割れた書記素の片（結合記号だけの片など）にも Vector が付きます。近さは片どうしの最大値で測るので、記録の検索の精度はほぼ変わりません。このような書記素を持つ Claim では、結合記号だけの片どうしが高い近さになり、候補の枠をその片で埋めることがあります。変更の前はその Claim に Vector がなく候補が 1 つもなかったので、前より悪くはなりません（Codex の敵対的レビューの指摘。結合記号だけの片を近さの比較から外す案は採りませんでした）。
