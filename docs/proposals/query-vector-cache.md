# 検索語の Vector を Core のメモリに持つ（設計案）

- **作成日**: 2026-11-30
- **ステータス**: Core 側は実装済み（2026-11-30）。Worker 側（`memnive` リポジトリ）は未実装
- **関連文書**:
  - [検索構造](../design/search.md)
  - [Workerの責務](../design/worker-responsibilities.md)
  - [EmbeddingとLLMのAPIの部品](../design/api-clients.md)
  - [過剰実装と判断した指摘一覧](../design/over-engineering.md)

## 目次

- [1. 目的と方針](#1-目的と方針)
- [2. 仕様](#2-仕様)
- [3. 実行の流れ](#3-実行の流れ)
- [4. 公開 API の変更](#4-公開-api-の変更)
- [5. 採らなかった案](#5-採らなかった案)
- [6. 変更の一覧](#6-変更の一覧)
- [7. テスト](#7-テスト)
- [8. 決めること](#8-決めること)

---

## 1. 目的と方針

同じセッションの中で同じ検索語を繰り返したときに、Embedding API を呼び直さないようにします。対象は次の場面です。

- 同じ MCP セッションで、同じ検索語をもう一度検索する。
- Dashboard で、検索語を変えずに絞り込みだけを変えて検索し直す。

キャッシュは `Core` の値がメモリに持ちます。DB にもファイルにも書きません。`Core` を閉じると消えます。

- **Core に置く理由**: 検索語の Vector は `Core::search` が作ります（[search.rs](../../crates/memnive-core/src/search.rs#L647)）。呼出し、応答の検査、失敗の扱いを Core が持つので、キャッシュも同じ場所に置きます。Worker は Vector に触れません。
- **メモリで足りる理由**: Worker は起動時に DB を開き、止まるまで同じ `Core` を使います。例外は復元などで DB を開き直すとき（`memnive` リポジトリの `worker/dispatcher/backups.rs`）で、そのときキャッシュは消えます。それ以外は、セッションの間キャッシュが残ります。Worker の再起動をまたぐ繰り返しは対象にしません。
- **測っていないこと**: 検索語の Embedding の所要時間と、同じ検索語が繰り返される割合は測っていません。[過剰実装の線引き](../design/over-engineering.md#判断の前提共通の線引き)の 4 は、計測で確かめてから最適化するとしています。この案は計測より先に入れる判断です。

---

## 2. 仕様

| 項目 | 仕様 |
| --- | --- |
| **保存先** | `Core` のメモリ。スキーマは変えません |
| **一致条件** | 接続先（`VectorTarget` の ID・次元・最大の字数）と、`input.query` の完全一致 |
| **有効と無効** | 検索ごとに `SearchInput::query_vector_cache` で選びます。省略すると無効です |
| **上限** | `Core` 全体で、キャッシュに入っている項目の大きさの合計が 4 MiB 以下。定数です。入れる前に、最後に使ってから一番長い項目から、収まるまで捨てます |
| **項目の大きさ** | Vector のバイト数（次元 × 4）＋ 検索語の UTF-8 のバイト数 ＋ 項目の固定分（`size_of`） |
| **大きすぎる項目** | 1 件で上限を超える項目は入れません。ほかの項目は捨てず、検索は今までどおり進みます |
| **対象の接続先** | 登録済みの接続先だけ引き、入れます |
| **入れる Vector** | `QueryVector::is_valid` を通った Vector だけ |
| **失敗の扱い** | `ApiError` と不正な応答は入れません |
| **`delete_vectors`** | その接続先の項目を消します |
| **呼び出し側からの消去** | `Core::clear_query_vectors` がすべての項目を消します（[4. 公開 API の変更](#4-公開-api-の変更)） |
| **忘却・Scope の削除** | `forget`・`delete_scope`・`clear_scope` が確定した後に、すべての項目を消します |
| **結果の区別** | `SemanticSearch::Cached` を足し、API を呼んだ `Used` と分けます |
| **記録時点** | 関係しません。書込みをしないので `last_write_at` は進みません |

`delete_vectors` で消すのは、接続先の ID の意味が変わり得るのがこの時点だけだからです。Core は ID を解釈せず、確かめるのは ID に対する次元と最大の字数だけです。同じ ID の Vector どうしが比べられることは、呼び出し側が守る約束です。`delete_vectors` の後は、呼び出し側が同じ ID を別のモデルに使えます。

### 忘却で全部を消す理由

- **全部を消す理由**: 項目は Scope を持たず、どの検索語が忘却した内容を指すかは分かりません。忘却した内容を名指しした検索語を残さないために、全部を消します。代償は、その後の検索が検索語ごとに 1 回ずつ `Embedder` を呼び直すことです。
- **Core が自動で消す理由**: 呼び出し側が消し忘れないためです。Worker が忘却と Scope の削除を呼ぶ場所は 4 か所あります。Core の操作は 3 つです。
- **確定のたびに消します。** 消した記録が 0 件でも消します。条件を足すほどの差がありません。

### 上限を合計のバイト数にする理由

1 件の大きさは次元と検索語の長さで変わります。件数だけを抑えても、メモリの量は決まりません。

- `HttpEmbedder` は次元を 1〜8192 に限りますが、`VectorTarget` の制約は「0 より大きい」だけです。自分で実装した `Embedder` の次元には、型（`u32`）のほかに上限がありません。
- 検索語の長さには上限がありません。

合計のバイト数で抑えれば、件数・次元・検索語の長さを 1 つの規則で抑えられます。入る件数は、検索語が短いとき、1536 次元で約 670 件、8192 次元で約 127 件です。4 MiB は判断で決めた値で、同じ検索語が繰り返される割合を測って決めた値ではありません。

- **固定分を数える理由**: 数えないと、次元が小さいときに件数が増え、数えていないメモリが大半になります。
- **確保する量を数えた量に近づけます。** Vector は `Box<[f32]>`、検索語は `Box<str>` で持ち、余分な容量を持ちません。
- **4 MiB は項目の大きさの合計で、確保量そのものではありません。** アロケータの丸めと、項目を並べる入れ物の空きは数えません。通信の応答と、実行中の検索が持つ Vector も数えません。
- **入れる前に捨てます。** 入れてから捨てると、上限に近い項目を入れるときに新旧の両方を持つためです。1 件で上限を超える項目は、複製する前に除きます。
- **未登録の接続先を対象にしない理由**: 保存済みの Vector がないので意味の候補が出ません。入れても枠を使うだけです。登録の有無は事前の読取りで分かります。

---

## 3. 実行の流れ

`embed_query` を次のように変えます。入力の検証と事前の読取り（Scope の確認、`target_registered`）は今のままで、キャッシュより先に行います。

1. `query_vector_cache` が真なら、事前の読取りより前に、消去の回数を覚えます。
2. 事前の読取りを行います。Scope が不明なら `UnknownScope`、接続先が登録と違えば `VectorTargetMismatch` を返します。
3. `query_vector_cache` が偽か、接続先が未登録なら、キャッシュを使いません。今までどおり `embedder.embed` を呼び、その結果を返します。手順 4 から 6 は、有効で登録済みのときの手順です。
4. キャッシュを引きます。当たれば、その項目を一番新しい位置に移し、`SemanticSearch::Cached` と Vector を返します。`Embedder` は呼びません。
5. 当たらなければ、ロックを放し、ロックの外で `embedder.embed` を呼びます。取消し、失敗、不正な応答の扱いは今のままです。
6. 成功し、手順 1 で覚えた消去の回数が今の値と同じなら、キャッシュに入れます。`SemanticSearch::Used` を返します。

- **通信中はロックを持ちません。** 同じ検索語が同時に来たら、それぞれが通信し、後の応答が上書きします。
- **消去との競合は消去の回数で防ぎます。** `delete_vectors` は書込みが確定した後に、その接続先の項目を消し、消去の回数を 1 進めます。`forget`・`delete_scope`・`clear_scope`・`clear_query_vectors` はすべての項目を消し、同じ回数を 1 進めます。手順 1 より後にどれかがあれば、手順 6 は入れません。
- **回数を事前の読取りより前に覚える理由**: 後で覚えると、事前の読取りと手順 4 の間に `delete_scope` や `forget` が終わったとき、消去の後の回数を覚えてしまいます。その検索は通信の後に検索語を入れ、消したはずの検索語が残ります。
- **失敗した操作では消しません。** `UnknownScope`、取消し、書込みの失敗で終わった操作は、項目も回数も変えません。
- **Scope の削除で消す時点は、前景の書込みが確定したときです。** `delete_scope` は名前を隠したとき、`clear_scope` は中身を隠し Scope に移したときです。中身を消すスレッドは待ちません。
- **`delete_vectors` の直後のヒットは、接続先が未登録のままなら害がありません。** 確定してから項目を消すまでの間に当たっても、本検索が `target_registered` を確かめ直し、未登録なら検索語の Vector を使いません（[candidates.rs](../../crates/memnive-core/src/search/candidates.rs#L158)）。

### この案で直さない競合

検索が検索語の Vector を手に入れてから本検索を始めるまでの間に、`delete_vectors` と、同じ ID・次元・最大の字数での再登録が両方終わると、本検索は前のモデルの検索語と新しいモデルの Vector を比べます。本検索は登録の有無しか確かめないためです。

- **今の実装にもある競合です。** 通信で得た Vector でも同じことが起きます。通信の間のほうが、ヒットの後より長く空きます。
- **Worker からは起きません。** Worker は要求を 1 本のスレッドで順に処理するので、検索の途中で接続先の選び直しは走りません。
- **直しません。** 記録だけを残します（2026-11-30 にユーザーが判断。[過剰実装と判断した指摘一覧](../design/over-engineering.md#4-検索findテキスト処理)）。直すときは、事前の読取りで `core_state.vector_deletions` を覚え、本検索の読取りで違っていたら検索語の Vector を使わない形が考えられます。

キャッシュは `Database` に `Mutex` で持ちます（[db.rs](../../crates/memnive-core/src/db.rs#L48)）。線形に探します。件数は 1536 次元で約 670 件です。次元が小さいほど増えますが、項目の固定分を数えるので数万件で止まります。新しい依存は足しません。

---

## 4. 公開 API の変更

```rust
/// How the search obtained semantic candidates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SemanticSearch {
    /// No embedder was supplied or the query contained only whitespace.
    NotRequested,
    /// The embedder produced the query Vector, even if no stored Vector matched.
    Used,
    /// A query Vector from an earlier search was reused without calling the embedder.
    Cached,
    /// Embedding failed. The search continued with lexical matches.
    Failed(ApiError),
}
```

上限は定数で、入力にしません。

### 有効と無効を選ぶ入力

```rust
pub struct SearchInput {
    // ... 既存のフィールド ...
    /// Whether to reuse and store query Vectors in memory. Defaults to `false`.
    pub query_vector_cache: bool,
}
```

- **偽のとき、キャッシュを引かず、入れません。** `Cached` は返りません。入っている項目はそのまま残ります。
- **設定は Core に持たせません。** `min_similarity` と同じく、呼び出し側が検索ごとに渡します。
- **省略すると無効です。** `SearchInput::default()` を使う既存の呼出し、テスト、`perf` の動きは変わりません。`search_eval` はフィールドをすべて書いているので、`false` を足します。計測と評価は、今までどおり毎回 `Embedder` を呼びます。
- **無効にしてもメモリは放しません。** 放すには `clear_query_vectors` を呼びます。

### キャッシュを消す操作

```rust
impl Core {
    /// Drops every cached query Vector. The next search for each query
    /// calls the embedder again.
    ///
    /// Touches only memory: it reads and writes no database state.
    pub fn clear_query_vectors(&self);
}
```

- **すべての接続先の項目を消し、メモリを放します。** 項目を並べる入れ物も空のものに替えます。次の検索は `Embedder` を呼びます。
- **DB を読み書きせず、通信もしません。** 失敗しないので `Result` を返しません。待つのはキャッシュのロックだけで、ロックの中では回数を進めて項目を切り離すだけです。メモリはロックの外で放します。待ちが短いので `Cancel` も受け取りません。`last_write_at` は進みません。
- **検索と同時に呼べます。** 通信の途中で呼ぶと、その応答はキャッシュに入りません。検索そのものは成功します。
- **接続先ごとに消す操作は足しません。** 接続先を変えたときは `delete_vectors` が消します。

Core が知り得ない理由で消したいときに、呼び出し側が使います。利用者が検索語をメモリから消したいときと、Worker が設定を無効に変えたときです。忘却と Scope の削除では Core が自動で消すので、呼ぶ必要はありません。接続先のモデルを入れ替えたときは、保存済みの Vector も合わなくなるので、この操作ではなく `delete_vectors` を使います。

### Worker が合わせること

Worker は次の 3 つを足します。キャッシュを使うかどうかの設定、`QueryEmbedding::record`（`memnive` リポジトリの `crates/memnive/src/worker/work/vector.rs`）の `Cached` の分岐、`clear_query_vectors` を呼ぶ管理用の操作です。

- 設定の値を `SearchInput::query_vector_cache` に渡します。`memory.search` は `SearchInput` のフィールドをすべて書いているので、フィールドを足すとコンパイルが通らなくなり、渡し忘れません。
- 設定を無効に変えたときは、`clear_query_vectors` を呼んでメモリを放します。

- `Cached` では `work.success` を呼びません。`work.success` は Provider の最後の成功を記録し、背景の Vector 処理の試し直し待ち、検索語の試し直し待ち、認証の失敗による停止を解除します。API を呼んでいないので、どれも変えません。
- `searchRoute.semantic` は `available` のままにします。
- 検索語の試し直し待ちの間、Worker は `Embedder` を渡しません。そのとき `search` は `NotRequested` になり、キャッシュを引きません。今と同じ動きです。
- 管理用の操作は `clear_query_vectors` を呼ぶだけです。操作の名前、契約、CLI と Dashboard の入口は Worker 側で決めます。
- 忘却と Scope の削除の後に、Worker から `clear_query_vectors` を呼ぶ必要はありません。

---

## 5. 採らなかった案

### SQLite の表に保存する

`query_vector_cache` 表を足す案です。再起動をまたいで残る点だけがメモリの案より優れます。目的はセッション内の繰り返しなので、採りません。代償は次のとおりです。

- 検索語が DB とバックアップに残ります。秘密を含む記録を検索語で探してから `forget` すると、検索語として残ります。忘却は墓標を残さない設計です。
- 検索が書込みになります。LRU の更新 1 回は中央値 0.12 ms でした（SQLite 3.54.0、WAL、`synchronous=FULL`、100 行×1536 次元、競合なし、2,000 回、macOS）。書込み自体は軽いのですが、ヒットのたびに 1 本しかない書込み接続の空きを待ちます。
- 表を 1 つ足すと、今ある DB は `SchemaMismatch` で開けなくなります。
- [過剰実装の線引き](../design/over-engineering.md#判断の前提共通の線引き)は、状態表を実測で割に合うときだけ足すとしています。

再起動をまたぐ繰り返しが実際に多いと分かったら、この案を見直します。

### Worker が `Embedder` を包んで持つ

Worker が `Embedder` の実装でキャッシュを持つ案です。Core を変えずに済みますが、採りません。

- Vector の作成を Core に移した変更（#13）に逆らいます。Worker が Vector を持ち、次元・有限・非ゼロの検査を Worker にも書くことになります。
- Core はヒットでも `Used` を返すので、Worker は API を呼んだかどうかを別の印で持つ必要があります。

---

## 6. 変更の一覧

### 実装

- [search.rs](../../crates/memnive-core/src/search.rs): `SearchInput::query_vector_cache`、`SemanticSearch::Cached`、`embed_query` の手順 1 と 3 から 6、`Core::clear_query_vectors`
- [search/query_cache.rs](../../crates/memnive-core/src/search/query_cache.rs): キャッシュの型
- [db.rs](../../crates/memnive-core/src/db.rs)・[db/open.rs](../../crates/memnive-core/src/db/open.rs): `Database` にキャッシュを足す
- [vector.rs](../../crates/memnive-core/src/vector.rs): `delete_vectors` が確定した後に項目を消す
- [delete.rs](../../crates/memnive-core/src/delete.rs)・[delete/scopes.rs](../../crates/memnive-core/src/delete/scopes.rs): `forget`・`delete_scope`・`clear_scope` が確定した後に全部を消す
- [testing/search_eval.rs](../../crates/memnive-core/src/testing/search_eval.rs): `SearchInput` に `query_vector_cache: false` を足す
- [search/tests.rs](../../crates/memnive-core/src/search/tests.rs)・[search/query_cache.rs](../../crates/memnive-core/src/search/query_cache.rs): テストの追加。上限と追い出し、消した項目の大きさを合計から引くことは、キャッシュの型を直接試します。ほかは `Core::search` を通します
- `memnive` リポジトリ: キャッシュを使うかどうかの設定、`memory.search` の `SearchInput` へのフィールドの追加、`record` の `Cached` の分岐、管理用の操作とその契約、`memnive-core` の版の更新

`memnive` リポジトリの項目だけが残っています。ほかは実装済みです。

### 実装後に更新する設計文書

4 つとも更新済みです。

- [検索構造](../design/search.md): 検索語の Embedding の結果の表に `Cached` を足し、`query_vector_cache` と `clear_query_vectors` を説明する
- [Workerの責務](../design/worker-responsibilities.md#読取りの入口): キャッシュを使うかどうかを Worker の設定で持つこと、`Cached` では Provider の成功を記録しないこと、管理用の操作から `clear_query_vectors` を呼ぶこと
- [EmbeddingとLLMのAPIの部品](../design/api-clients.md#embedding): 検索時、キャッシュに当たれば `Embedder` を呼ばないこと
- [Memoryと知識グラフのアーキテクチャ](../design/memory-and-knowledge-graph.md): `delete_vectors`・`forget`・`delete_scope`・`clear_scope` が検索語のキャッシュも消すこと

---

## 7. テスト

1 から 15 は `query_vector_cache: true` で行います。

1. 同じ接続先と同じ検索語で 2 回検索すると、2 回目は `Embedder` を呼ばず、`Cached` と 1 回目と同じ結果を返す。
2. 検索語が 1 文字でも違うとき、または接続先が違うときは `Embedder` を呼ぶ。
3. `ApiError`、本数が 1 本でない応答、次元が違う・有限でない・すべて 0 の応答は入れず、次の検索で `Embedder` を呼ぶ。
4. 合計が上限を超えるとき、最後に使ってから一番長い項目から消える。途中でヒットした項目は残る。
5. 合計が上限ちょうどの項目は入る。1 バイトでも超える項目と、Vector だけで上限を超える項目は入らず、検索は成功し、それまでに入れた項目は `Cached` のまま。
6. 未登録の接続先では、同じ検索語を繰り返しても `Embedder` を呼び、`Used` を返す。
7. `delete_vectors(target_id)` の後に同じ接続先を登録し直すと、入れてあった検索語で `Embedder` を呼ぶ。ほかの接続先の検索語は `Cached` のまま。
8. `embedder.embed` の途中で `delete_vectors` が走り、同じ接続先を登録し直すと、その応答は入っておらず、次の検索で `Embedder` を呼ぶ。
9. `forget`・`delete_scope`・`clear_scope` のそれぞれの後は、入れてあった検索語で `Embedder` を呼ぶ。消した記録が 0 件でも同じ。
10. `embedder.embed` の途中で `forget`・`delete_scope`・`clear_scope` のどれかが走ると、その応答は入らない。別の Scope で同じ検索語を検索すると `Embedder` を呼ぶ。
11. `UnknownScope`、Global Scope の削除の拒否、取消しで終わった操作の後は、入れてあった検索語が `Cached` のまま。
12. `clear_query_vectors` の後は、入れてあった検索語で `Embedder` を呼び、`Used` を返す。
13. `embedder.embed` の途中で `clear_query_vectors` が走ると、その検索は成功し、応答は入らず、次の検索で `Embedder` を呼ぶ。
14. 同じ検索語の検索が同時に 2 つ走っても、どちらも成功し、その後の検索は `Cached` を返す。
15. `Cached` と `clear_query_vectors` の前後で `last_write_at` が変わらない。
16. `query_vector_cache: false` では、同じ検索語を繰り返しても `Embedder` を呼び、`Used` を返す。その検索語は入らず、次の有効な検索でも `Embedder` を呼ぶ。
17. 有効な検索で入れた項目は、無効な検索を挟んでも残り、次の有効な検索で `Cached` を返す。

7 と 8 で登録し直すのは、未登録のままだと手順 3 でキャッシュを使わず、項目を消していなくてもテストが通るためです。

Worker 側では次を確かめます。

- `Cached` で Provider の最後の成功が変わらない。背景の Vector 処理の試し直し待ちも解除されず、次に API を呼んで成功したときに解除される。
- 管理用の操作の後に、同じ検索語で `Embedder` を呼ぶ。
- 設定を有効、無効、有効の順に変えると、無効の間は毎回 `Embedder` を呼び、有効に戻した最初の検索でも `Embedder` を呼ぶ。

Worker の `work.rs` のテストは `SearchInput::default()` を使うので、キャッシュは無効のままです。`dispatcher/unit5_tests.rs` は `memory.search` を通るので、Worker の設定の既定を有効にすると影響を受けます。同じ検索語を繰り返して呼出しの回数を確かめているテストは、見直します。

---

## 8. 決めること

| 項目 | 推奨 | 理由 |
| --- | --- | --- |
| 管理用の操作の名前と入口 | Worker 側の設計で決める | 契約、CLI、Dashboard のどこに出すかは `memnive` リポジトリの範囲です |
| Worker の設定の名前と既定値 | 既定は有効 | 目的がセッション内の繰り返しを速くすることなので、設定を触らなくても効くようにします。省ける呼出しの数は測っていないので、測ってから有効にする選び方もあります。名前と置き場所は Worker 側の設計で決めます |
