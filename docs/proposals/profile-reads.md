# 共通プロフィールの一覧と履歴を読む（`profiles`・`profile_history`、設計案）

- **作成日**: 2026-11-28
- **ステータス**: 実装済み（現行仕様と実測値は[検索構造](../design/search.md#共通プロフィールの一覧profiles)）
- **関連文書**:
  - [検索構造](../design/search.md)（「読取りの操作」「記録時点」「読取りの実行」）
  - [Memoryと知識グラフのアーキテクチャ](../design/memory-and-knowledge-graph.md)（「用語と保存単位」「判断と共通プロフィール」「忘却」）
  - [DBの設計](../design/database.md)
  - [Workerの責務](../design/worker-responsibilities.md)（「読取りの入口」）

この文書は、`core` に足す 2 つの読取りの操作の仕様です。`core` の読取りを実装する開発者と、この操作を呼ぶ側（Worker）の開発者に向けて書いています。

## 目次

- [1. 目的と範囲](#1-目的と範囲)
- [2. 今の読取りで足りないこと](#2-今の読取りで足りないこと)
- [3. 用語](#3-用語)
- [4. `profiles`](#4-profiles)
  - [4.1 型](#41-型)
  - [4.2 返す単位](#42-返す単位)
  - [4.3 語による絞り込み](#43-語による絞り込み)
  - [4.4 ヒットの項目](#44-ヒットの項目)
  - [4.5 並びと件数](#45-並びと件数)
  - [4.6 `profiles` の cursor](#46-profiles-の-cursor)
- [5. `profile_history`](#5-profile_history)
  - [5.1 型](#51-型)
  - [5.2 中心のプロフィール](#52-中心のプロフィール)
  - [5.3 返す記録と `present`](#53-返す記録と-present)
  - [5.4 期間の決まり](#54-期間の決まり)
  - [5.5 記録ごとの決まり](#55-記録ごとの決まり)
  - [5.6 上限と続き](#56-上限と続き)
  - [5.7 `profile_history` の cursor](#57-profile_history-の-cursor)
  - [5.8 例](#58-例)
- [6. 2 つの操作に共通の決まり](#6-2-つの操作に共通の決まり)
- [7. 設計の判断](#7-設計の判断)
- [8. 実装の入口](#8-実装の入口)
- [9. テスト](#9-テスト)
- [10. 計測](#10-計測)
- [11. 文書の更新](#11-文書の更新)
- [12. 決まっていないこと](#12-決まっていないこと)

---

## 1. 目的と範囲

足す操作は次の 2 つです。

| 操作 | 答える問い | 返すもの |
| --- | --- | --- |
| `profiles` | どんな共通プロフィールがあるか | 共通プロフィールごとに 1 件を、最後に Entity が加わった時刻の新しい順に。語で絞れます。cursor で続きを辿れます |
| `profile_history` | このプロフィールのグラフは、記録時点とともにどう変わってきたか | 1 つの共通プロフィールに所属した Entity と、そこから届く Claim・Topic・訂正と撤回の判断。記録ごとに、グラフにいた期間が付きます。cursor で古い Entity を辿れます |

最初の呼び出し側は、Worker の管理画面（Dashboard）です。管理画面は、1 つの共通プロフィールのグラフを表示し、記録時点をスライダーで動かします。`profile_history` を 1 回読めば、呼び出し側は、読んだ範囲のどの記録時点のグラフも手元で作れます。

範囲の外は次のとおりです。

- 書込みは足しません。表と索引も変えません（[6 章](#6-2-つの操作に共通の決まり)）。
- Worker の操作の名前、入力と出力の JSON、画面の設計は `memnive` のリポジトリの設計案（`docs/proposals/graph-profile-history.md`）が扱います。
- 共通プロフィールの公開の ID は作りません（[7 章](#7-設計の判断)）。

## 2. 今の読取りで足りないこと

追加前の 6 つの読取りは、どれも 1 つの記録時点の状態を返す操作でした。共通プロフィールを単位にした読取りもありませんでした。

| 要ること | 今の操作での扱い |
| --- | --- |
| 共通プロフィールを一覧する | できません。`find` は Entity を 1 件ずつ返し、共通プロフィールの名前を照合しません |
| 1 つのプロフィールのグラフを読む | `get_knowledge` と `related` を Entity と Claim の数だけ呼びます。呼出しごとに別のトランザクションなので、間に書込みが入ると、組み合わせた結果が 1 つの状態になりません |
| 過去にプロフィールを出た Entity を知る | できません。どの操作も、記録時点で開いている所属だけを返します |
| 記録がいつからいつまで見えたかを知る | できません。所属・名前・判断の `known_to` を返す操作がありません |

時点を変えるたびに読み直す形では、スライダーを 1 段動かすたびに上の呼出しを繰り返します。そこで、履歴を 1 回で読む操作を足します。

## 3. 用語

| 用語 | 意味 |
| --- | --- |
| プロフィールのグラフ | ある記録時点で、1 つの共通プロフィールに所属している Entity と、その Entity に関連する Claim、その Claim が所属する Topic、その Claim に付いた訂正と撤回の判断 |
| 記録期間 | 所属・名前・判断の行が持つ `known_from` と `known_to` の間。開始を含み、終わりを含みません（[knowledge/visibility.rs](../../crates/memnive-core/src/knowledge/visibility.rs) の `open_at` と同じです） |
| `present` | 記録が、読んでいるプロフィールのグラフにいた期間の一覧 |
| 所属の始まり | Entity が、そのプロフィールへの所属の行を持った時刻（`entity_profile_member` の `known_from`） |

Entity どうしを直接結ぶ記録はありません。同じ対象の Entity は、同じ共通プロフィールへの所属でだけつながります。プロフィールどうしも結びません。そのため、グラフの単位は 1 つのプロフィールです。

## 4. `profiles`

### 4.1 型

```rust
/// The input of `profiles`.
#[derive(Clone, Debug, Default)]
pub struct ProfilesInput {
    /// The Scopes to read.
    pub scope_ids: Vec<ScopeId>,
    /// Words that one member Entity, or the profile's name, must all
    /// contain. Every profile when absent.
    pub words: Option<String>,
    /// The record time; the time of the last write when absent. Pass the
    /// same option on continuation, even when it was clamped.
    pub known_at: Option<i64>,
    /// The most profiles (1 to 100; 20 when absent).
    pub limit: Option<u32>,
    /// The cursor of the previous page.
    pub cursor: Option<String>,
}

/// One shared profile, with an Entity to read its history from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileHit {
    /// The Scope of the profile.
    pub scope_id: ScopeId,
    /// A member Entity. Pass it to `profile_history`.
    pub entity: EntityId,
    /// The name of that Entity.
    pub entity_name: String,
    /// The profile's name at the record time, if it still exists.
    pub name: Option<String>,
    /// How many Entities belonged to the profile at the record time.
    pub entities: u32,
    /// When an Entity last joined the profile, in UTC Unix milliseconds.
    pub at: i64,
}

/// One page of `profiles`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfilesOutput {
    /// The profiles, the one an Entity joined last first.
    pub hits: Vec<ProfileHit>,
    /// The record time that was used.
    pub known_at: i64,
    /// The cursor of the next page, if there is one.
    pub next_cursor: Option<String>,
}

impl Core {
    pub fn profiles(&self, input: &ProfilesInput, cancel: &Cancel) -> Result<ProfilesOutput>;
}
```

### 4.2 返す単位

読取り Scope にある共通プロフィールのうち、記録時点で開いている所属を 1 つ以上持つものを、1 件ずつ返します。

- Entity は、公開した後のどの記録時点でも、ちょうど 1 つのプロフィールに所属しています。そのため、記録時点で見える Entity は、どれもちょうど 1 件のヒットに数えられます。
- メンバーが 1 つだけのプロフィールも 1 件です。公開した直後の Entity は、この形で返ります。
- 記録時点で開いている所属が 1 つもないプロフィール（メンバーがすべて出ていったもの）は返しません。

### 4.3 語による絞り込み

`words` を渡すと、次のどちらかに当たるプロフィールだけを返します。

- 記録時点で所属している Entity のうち 1 つが、呼称と説明を合わせた文に、語をすべて含む。
- 記録時点で開いているプロフィールの名前が、語をすべて含む。

語の抽出と照合は `find` と同じです（[探す（`find`）](../design/search.md#探すfind)）。

- 抽出すると語が 1 つも残らないときは、空のページを返します。
- 空の文字列と NUL を含む文字列は `Invalid` で拒みます。
- 語は 1 つの Entity か 1 つの名前の中でそろう必要があります。2 つのメンバーに分かれた語は一致にしません。

`words` を省くと、[4.2 節](#42-返す単位)のプロフィールをすべて返します。

### 4.4 ヒットの項目

| 項目 | 中身 |
| --- | --- |
| `scope_id` | プロフィールの Scope |
| `entity` | 語に一致したメンバーのうち、所属の始まりが一番新しい Entity。語を省いたときと、名前だけが一致したときは、並びの Entity です |
| `entity_name` | `entity` の呼称 |
| `name` | 記録時点で開いているプロフィールの名前。その時点の名前の版が忘却で消えていれば `None` です |
| `entities` | 記録時点で所属している Entity の数 |
| `at` | 並びの Entity の所属の始まり |

**並びの Entity** は、記録時点で所属しているメンバーのうち、所属の始まりが一番新しい Entity です。所属の始まりが同じメンバーが複数あるときは、行番号の大きい Entity です。語を渡しても、並びの Entity はメンバー全体から決めます。

`entity` は、語に一致したメンバーの中から同じ比べ方で選びます。そのため、`entity` は並びの Entity と違うことがあります。

`at` は Entity を公開した時刻ではありません。古い Entity が同一性判断で今日このプロフィールへ移れば、`at` は今日の時刻です。`profile_history` の Entity の並び（[5.6 節](#56-上限と続き)）と同じく、所属の始まりを使います。

`at` は、記録時点で所属しているメンバーだけから決めます。`profile_history` の並びは出ていった Entity も含むので、`profile_history` の先頭の Entity の時刻は、`at` より新しいことがあります。

### 4.5 並びと件数

- 並びは、`at` の新しい順、次に並びの Entity の行番号の大きい順です。語を渡しても並びは変わりません。
- 件数は 1〜100 で、既定は 20 です。ページごとに変えられます。範囲の外は `Invalid` で拒みます。
- Scope ID の一覧が空なら、空のページを返します。
- 検査の順は `find` と同じです。件数、cursor と条件、語の文字列、最初のページの Scope と記録時点の順に確かめます。その後で、抽出して語が残らないときの空のページを返します。たとえば、件数が範囲の外で Scope ID の一覧も空なら、`Invalid` です。

### 4.6 `profiles` の cursor

cursor の扱いは `find` にそろえます。cursor は DB に保存せず、文字列にして返します。

cursor が持つのは、渡された記録時点（省略したかどうかを含みます）、切り詰めた後の記録時点、最後に返したヒットの並びの値、復元の ID、条件のハッシュです。並びの値は、`at` と、並びの Entity の行番号です。`ProfileHit` の `entity` の行番号ではありません。並べるとき、cursor に入れるとき、続きの位置と比べるときの 3 か所で、同じ値を使います。条件のハッシュは、読取り Scope ID（並びの順と重なりを問いません）・語（抽出の前の入力の文字列）・渡された記録時点から作ります。

続きの要求には、最初と同じ入力を渡します。記録時点は最初に渡した値をそのまま渡し、結果の `known_at` に置き換えません。

| 続きの要求の状態 | 結果 |
| --- | --- |
| 渡した記録時点が最初と違う | `KnownAtMismatch` |
| 条件が最初と違う、cursor が壊れている、ほかの操作の cursor を渡した | `InvalidCursor` |
| 最初のページの後に `restore` で復元した | `CursorExpired`。最初からやり直します |
| 最初のページの後に消された Scope がある | その Scope を空として扱い、残りの Scope の続きを返します |

続きを辿ると、最初のページの記録時点で見え、読み終えるまで消えず、条件に一致し続けたプロフィールのすべてに届きます。理由は 2 つです。

- 固定した記録時点以下の時刻で、後から所属が記録されることはありません（[記録時点](../design/search.md#記録時点)の単調性）。
- 忘却でメンバーが消えても、まだ返していないプロフィールの並びの値は、古い側にしか動きません。

ページの間に忘却や作り直しが入ると、次のことが起きます。

- **一致しなくなる**: 名前だけで一致していたプロフィールは、名前を作った Entity が忘却されると、その名前の版が消えて一致しなくなります。プロフィールが残っていても、続きには入りません。
- **2 度返る**: 返した後に並びの Entity が消えると、プロフィールの並びの値が古くなり、続きのページにもう一度入ります。2 度目の `entity` は、1 度目と同じこともあります。

重なりのない一覧が要る呼び出し側は、最初から読み直します。

## 5. `profile_history`

### 5.1 型

```rust
/// The input of `profile_history`.
#[derive(Clone, Debug)]
pub struct ProfileHistoryInput {
    /// The Scope of the Entity. Its profile and their records are in it too.
    pub scope_id: ScopeId,
    /// An Entity of the profile to read.
    pub entity: EntityId,
    /// The record time; the time of the last write when absent. Pass the
    /// same option on continuation, even when it was clamped.
    pub known_at: Option<i64>,
    /// The most Entities (1 to 100; 20 when absent).
    pub limit: Option<u32>,
    /// The cursor of the previous page.
    pub cursor: Option<String>,
}

impl ProfileHistoryInput {
    /// The first page for an Entity, at the latest record time.
    pub const fn new(scope_id: ScopeId, entity: EntityId) -> Self;
}

/// A span of record time. It includes `known_from` and excludes `known_to`.
/// `known_to` is absent while the span is open at the read's `known_at`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordPeriod {
    pub known_from: i64,
    pub known_to: Option<i64>,
}

/// One page of the graph of one shared profile over record time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileHistory {
    /// The record time that was used.
    pub known_at: i64,
    /// Every name version of the profile, oldest first.
    pub names: Vec<ProfileNameHistory>,
    /// The Entities, the one that joined last first.
    pub entities: Vec<EntityHistory>,
    /// The Claims related to those Entities.
    pub claims: Vec<ClaimHistory>,
    /// The Topics that hold those Claims.
    pub topics: Vec<TopicHistory>,
    /// The corrections and withdrawals that touch those Claims.
    pub judgments: Vec<JudgmentHistory>,
    /// The cursor of the page of Entities that joined earlier, if any.
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileNameHistory {
    pub name: String,
    pub period: RecordPeriod,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntityHistory {
    pub id: EntityId,
    pub name: String,
    pub description: Option<String>,
    /// When the Entity was published, in UTC Unix milliseconds.
    pub known_from: i64,
    /// The related Claims. The page returns every one of them.
    pub claims: Vec<EntityClaim>,
    /// When the Entity belonged to this profile.
    pub present: Vec<RecordPeriod>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimHistory {
    pub claim: ClaimView,
    /// The related Entities that belong to another profile at the read's
    /// `known_at`.
    pub others: Vec<OtherEntity>,
    pub present: Vec<RecordPeriod>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtherEntity {
    pub id: EntityId,
    pub name: String,
    /// The name of its profile at the read's `known_at`, if it still exists.
    pub profile_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopicHistory {
    pub id: TopicId,
    pub title: String,
    pub category: TopicCategory,
    /// When the Topic was published, in UTC Unix milliseconds.
    pub known_from: i64,
    /// The member Claims that the page returns.
    pub claims: Vec<ClaimId>,
    pub present: Vec<RecordPeriod>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JudgmentHistory {
    /// The Claim that corrects or withdraws.
    pub source: ClaimId,
    /// The Claim that is corrected or withdrawn.
    pub candidate: ClaimId,
    /// `Corrects` or `Withdraws`.
    pub decision: ClaimDecision,
    pub present: Vec<RecordPeriod>,
}

impl Core {
    pub fn profile_history(
        &self,
        input: &ProfileHistoryInput,
        cancel: &Cancel,
    ) -> Result<Option<ProfileHistory>>;
}
```

`EntityClaim`・`ClaimView`・`TopicCategory`・`ClaimDecision` は今ある型です。

### 5.2 中心のプロフィール

読むプロフィールは、`entity` が記録時点（`known_at`）で所属しているプロフィールです。

- `entity` は中心を決めるためだけに使います。同じプロフィールのどのメンバーを渡しても、同じ記録が返ります。
- ほかの Scope の Entity・存在しない Entity・記録時点で見えない Entity を渡すと、`None` を返します（`get_knowledge` と同じ扱いです）。
- `entity` が過去に別のプロフィールにいた場合も、読むのは記録時点のプロフィールだけです。過去のプロフィールは、そこに今いる Entity を渡して読みます。
- 記録時点でメンバーが 1 つもいないプロフィールは読めません。渡せる Entity がないためです。メンバーがすべて出ていったプロフィールは、最後の Entity が出る前の記録時点を渡して読みます。その結果に、最後の退出は入りません。

### 5.3 返す記録と `present`

| 記録 | 入るもの | `present` |
| --- | --- | --- |
| 名前 | 中心のプロフィールの名前の版すべて | 版の記録期間（`period`） |
| Entity | 中心のプロフィールへの所属の行を持つ Entity。閉じた行だけの Entity も入ります | このプロフィールへの所属の記録期間。出て戻った Entity は 2 つ持ちます |
| Claim | ページが返す Entity のどれかに関連する Claim | 関連する Entity（ページが返すもの）の `present` を合わせ、Claim を公開した時刻より前を切ったもの |
| Topic | ページが返す Claim が 1 つ以上所属する Topic | 所属する Claim（ページが返すもの）の `present` を合わせ、Topic を公開した時刻より前を切ったもの |
| 判断 | 調査元か候補がページの返す Claim である、`corrects` と `withdraws` の判断 | 判断の行の記録期間と、ページが返す側の Claim の `present` の重なり。両方を返すときは、2 つの `present` を合わせたものとの重なりです |

呼び出し側は、次の 1 つの規則で、記録時点 `t`（`t` は結果の `known_at` 以下）のグラフを作れます。

> 記録は、`present` のどれかの期間が `known_from <= t` で、`known_to` がないか `t < known_to` のとき、`t` のグラフにいます。

名前は `period` を同じ規則で読みます。どの期間にも当たらない時点では、プロフィールに名前がありません。

### 5.4 期間の決まり

- **記録時点より後は返しません。** `known_at` より後に公開した記録、後に始まった期間は返しません。`known_at` より後に閉じた期間は、開いた期間として返します（`known_to` は `None`）。そのため、結果の `known_at`（切り詰めた後の値）が同じなら、後から所属や判断が閉じても結果は変わりません。忘却・作り直し・復元が入ったときは変わります。最後の記録より後の時刻を渡すと、切り詰めた後の値が書込みのたびに進むので、同じ入力でも結果が変わります。
- **長さのない期間は返しません。** `known_to` が `known_from` と同じ行は、どの記録時点でも開いていないためです。
- **期間をまとめます。** 1 つの記録の `present` は、重なる期間と、終わりと始まりが同じ時刻の期間を 1 つにまとめ、古い順に並べます。
- **`present` が空の記録は返しません。**

### 5.5 記録ごとの決まり

- **名前**: 古い順（`known_from` の小さい順）です。どのページにも入れます。忘却した Entity が作った名前の版は消えているので、名前のない期間が残ることがあります。
- **Entity の `claims`**: `known_at` までに公開した関連 Claim のうち、ページが返すものです。Claim の行番号順です。ページが返さないのは、`present` が空の Claim だけです。Entity が中心のプロフィールを出た後に公開された Claim がこれに当たります。そのため、`claims` の ID は、どれも同じページの `claims` にあります。
- **Claim**: 行番号順です。`claim` の中身は `get_knowledge` の Claim と同じです。
- **`others`**: Claim に関連する Entity のうち、`known_at` で中心のプロフィールに所属していないものです。Entity の行番号順です。
  - 所属しているかどうかは、所属の行から決めます。ページが返す Entity かどうかでは決めません。別のページで返るメンバーは `others` に入りません。
  - `profile_name` は、その Entity が `known_at` で所属するプロフィールの、`known_at` で開いている名前です。読取りの時点の値で、過去の時点の名前ではありません。
  - 過去に中心のプロフィールにいて今は別のプロフィールにいる Entity は、`entities` と `others` の両方に入ります。
- **Topic**: 行番号順です。`claims` は、所属する Claim のうち、ページが返し、`present` に Topic を公開した時刻以降の部分があるものだけです。Claim の行番号順です。Topic の本文は `get_knowledge` で読みます。
- **判断**:
  - `outside` と `indeterminate` は返しません。2 つの Claim の関係を表さないためです。
  - 同じ調査元・候補・判断の値を持つ行は 1 件にまとめ、`present` を合わせます。判断をやり直して値が変わった組は、値ごとに別の 1 件です。
  - 相手の Claim がページの返す Claim にない判断も返します。相手は ID だけです。相手が同じ Scope にないか、`known_at` までに公開されていない判断は返しません。
  - 並びは、調査元の行番号、候補の行番号、判断の値（`corrects`、`withdraws`）の順です。

### 5.6 上限と続き

- **Entity の並び**: 中心のプロフィールへの最後の所属の始まりが新しい順、次に行番号の大きい順です。出て戻った Entity は、戻った時刻で並びます。
- **件数**: `limit` は返す Entity の数で、1〜100、既定は 20 です。ページごとに変えられます。範囲の外は `Invalid` で拒みます。
- **Claim の上限**: 1 ページの Claim は 2,000 件までです。数えるのは、ページが返す異なる Claim の数です。Entity を並びの順に足していき、足すと 2,000 件を超える Entity の手前でページを切ります。ただし、ページの最初の Entity は、Claim が 2,000 件を超えても返します。1 つの Entity の関連 Claim を途中で切ることはありません。
- **続き**: 返さなかった Entity があれば、`next_cursor` を返します。続きのページは、それより前に加わった Entity と、その Claim・Topic・判断です。
- **ページの中だけで決めます**: Claim・Topic・判断の範囲と `present` は、そのページが返す Entity だけから決めます。
- **ページをまたぐ記録**: 同じ Claim・Topic・判断が 2 つのページに入ることがあります。同じ Claim に関連する 2 つの Entity が別のページに分かれたときと、判断の両端の Claim が別のページに分かれたときです。呼び出し側は、次のように合わせます。
  - 同じ記録かどうかは、Claim と Topic は ID で、判断は調査元・候補・判断の値の組で決めます。
  - 同じ記録の `present` を合わせます（[5.4 節](#54-期間の決まり)のまとめ方です）。
  - Topic の `claims` は、集合として合わせます。行番号順の保証は 1 つのページの中だけです。
  - ページの間に削除が入らなければ、合わせた結果は、[5.3 節](#53-返す記録と-present)の規則をすべての Entity に当てたものと同じです。
- **検査の順**: `related` と同じです。取消し、件数、cursor と条件、最初のページの Scope と記録時点、`entity` の解決の順に確かめます。

1 ページ目だけを読んだ呼び出し側が作れるのは、新しく加わった Entity から数えて最大 `limit` 件分のグラフです。それより前に加わった Entity は、続きを読むまでグラフに現れません。

### 5.7 `profile_history` の cursor

cursor の扱いは `related` にそろえます。cursor が持つのは、渡された記録時点（省略したかどうかを含みます）、切り詰めた後の記録時点、最後に返した Entity の最後の所属の始まりと行番号、復元の ID、条件のハッシュです。条件のハッシュは、Scope ID・`entity`・渡された記録時点から作ります。

続きの要求には、最初と同じ `scope_id`・`entity`・`known_at` を渡します。

| 続きの要求の状態 | 結果 |
| --- | --- |
| 渡した記録時点が最初と違う | `KnownAtMismatch` |
| 条件が最初と違う、cursor が壊れている、ほかの操作の cursor を渡した | `InvalidCursor` |
| 最初のページの後に `restore` で復元した | `CursorExpired`。最初からやり直します |
| 最初のページの後に Scope が消された、`entity` が忘却や作り直しで消された | `None` |

続きを辿ると、最初のページの記録時点で見え、読み終えるまで消えなかった Entity のすべてに届き、同じ Entity を 2 度返しません。

- 固定した記録時点以下の時刻で、後から所属の行が始まることはありません。
- 所属の行の始まりは、後から書き換えません。閉じるときに変わるのは `known_to` だけです。
- 忘却した Entity は、所属の行ごと消えます。続きから消えるだけで、続きの位置は行そのもので決まります。

ページの間に忘却や作り直しが入ると、読み終えたページに残る記録・名前・`others` は、後のページと同じ状態のものではありません。1 つの状態が要る呼び出し側は、最初から読み直します。

### 5.8 例

1 つの Scope で、次の順に記録したとします。数字は記録の時刻です。

| 時刻 | 記録 |
| --- | --- |
| 100 | Entity `E1` と Claim `C1`（`E1` に関連）、Topic `T1`（`C1` が所属）を公開。`E1` は自分だけのプロフィール `P` に所属 |
| 200 | Entity `E2` と Claim `C2`（`E2` に関連）、Topic `T2`（`C2` が所属）を公開。`E2` は自分だけのプロフィールに所属 |
| 250 | 同一性判断で `E2` が `P` へ移る |
| 300 | `C2` が `C1` を訂正する判断（調査元 `C2`、候補 `C1`、`corrects`） |
| 400 | Entity `E3` と Claim `C3`（`E3` に関連）を公開 |
| 450 | 同一性判断で `E3` が `P` へ移る |
| 480 | 別の対象の Entity `E4` を公開。`E4` は自分だけのプロフィール `Q` に所属 |
| 500 | 判断のやり直しで `E2` が `P` を出て、`Q` へ移る |

`entity` に `E1` を渡し、`known_at` を省くと、記録時点は最後の記録の 500 です。次の記録が返ります。`[a, b)` は `known_from` が `a`、`known_to` が `b` の期間、`[a, )` は開いた期間です。

| 記録 | `present` | 補足 |
| --- | --- | --- |
| Entity `E3` | `[450, )` | 並びの先頭。最後の所属の始まりが一番新しいためです |
| Entity `E2` | `[250, 500)` | `P` を出たので閉じています |
| Entity `E1` | `[100, )` | |
| Claim `C3` | `[450, )` | 公開は 400 ですが、`P` のグラフに入ったのは 450 です |
| Claim `C2` | `[250, 500)` | `others` に `E2` が入ります。`profile_name` は `Q` の名前です |
| Claim `C1` | `[100, )` | |
| Topic `T2` | `[250, 500)` | |
| Topic `T1` | `[100, )` | |
| 判断 `C2`→`C1` | `[300, )` | 行の期間 `[300, )` と、`C2` と `C1` の `present` を合わせた `[100, )` との重なりです |

- 記録時点 500 のグラフには、判断 `C2`→`C1` と `C1` がいて、`C2` はいません。`C2` の期間は 500 を含まないためです。判断の片方の端がグラフの外にある時点です。
- `known_at` に 260 を渡すと、`E3`・`C3`・判断は返りません。`E2` と `C2` と `T2` の `present` は `[250, )` です。500 の移動は 260 より後なので、期間は開いたまま返ります。
- `entity` に `E2` を渡して `known_at` を省くと、中心は `Q` です。Entity は `E2`（`[500, )`）、`E4`（`[480, )`）の順に返ります。`C2` と `T2` の `present` は `[500, )` で、`E1` と `E3` は返りません。判断 `C2`→`C1` は `[500, )` で返り、`C1` は ID だけです。

## 6. 2 つの操作に共通の決まり

- **Scope**: 知らない Scope ID（消している途中の Scope を含みます）は `UnknownScope` で拒みます。続きの要求だけは、[4.6 節](#46-profiles-の-cursor)と [5.7 節](#57-profile_history-の-cursor)の表のとおりに扱います。
- **記録時点**: 省略すると最後の記録の時刻にします。それより後の時刻は最後の記録の時刻に切り詰めます。負の値は `Invalid` で拒みます。切り詰めた後の値を、結果の `known_at` に付けて返します（[記録時点](../design/search.md#記録時点)）。`profiles` のヒットから `profile_history` を読むときは、`profiles` の結果の `known_at` を渡します。一覧と同じ状態のプロフィールを読むためです。
- **実行**: 読取りの 1 回の試行は 1 つの読取りトランザクションで行います。1 回の `profile_history` が返す記録は、すべて同じ状態から読んだものです。削除の後の読み直しの対象にします（[読取りの実行](../design/search.md#読取りの実行)）。
- **取消し**: 取消しの旗を受け取り、行を回す途中で確かめます。立っていれば `Cancelled` を返します。
- **忘却と作り直し**: 消した記録は、過去の記録時点でも返りません。所属の行も消えるので、忘却した Entity はプロフィールの履歴に残りません。
- **壊れた DB**: `profile_history` は、`entity` か `others` の Entity に、記録時点で開いている所属がないとき、`Corrupt` を返します（`get_knowledge` と同じです）。`profiles` は所属の行から読むので、所属のない Entity を見つけません。そのための走査は足しません。
- **Vector と LLM**: どちらも使いません。同一性判断を進めていない DB では、どのプロフィールもメンバーが 1 つです。
- **表と索引**: 変えません。今ある索引（`entity_profile_member_by_profile`・`entity_profile_name_by_profile`・`entity_claim` の主キー・`topic_member_by_claim`・`claim_judgment_by_source`・`claim_judgment_by_candidate`）と、プロフィールの名前を含む `knowledge_fts` で読みます。スキーマが変わらないので、今の DB をそのまま開けます。ただし、どちらの並びも索引の順では読めません。ページごとに集めて並べます（[10 章](#10-計測)）。
- **保存しないもの**: 読取りの結果と cursor は DB に保存しません。

## 7. 設計の判断

| 論点 | 決めたこと | 理由 |
| --- | --- | --- |
| 時点ごとに読むか、履歴を読むか | 履歴を 1 回で読みます | 記録時点を動かすたびに読むと、時点の数だけ読取りが要ります。Claim・Topic・Entity は公開の後に書き換えないので、記録に期間を付ければ、どの時点の状態も 1 回の結果から作れます |
| 履歴を組み立てるのは誰か | `core` です | 所属・名前・判断の閉じた行を読めるのは `core` だけです。今の操作を呼び出し側が組み合わせる形では、閉じた行が取れず、呼出しの間に書込みが入ります |
| 変化の列を返すか、期間を返すか | 記録ごとに期間（`present`）を返します | 変化の列（加わった・出た・訂正した）を返すと、呼び出し側が先頭から順に当てて状態を作ります。期間なら、[5.3 節](#53-返す記録と-present)の 1 つの規則で、どの時点も直接作れます。ページを足したときも、同じ ID の期間を合わせるだけです |
| Claim と Topic の期間を誰が計算するか | `core` です | Entity の所属から Claim と Topic の期間を導く規則を `core` に 1 つだけ置きます。呼び出し側ごとに規則が分かれません |
| 共通プロフィールの公開の ID | 作りません | プロフィールは検索の候補を広げる材料です。プロフィールの行は Entity の移動で新しく作られ、忘却で消えます。メンバーの Entity を渡せば、記録時点のプロフィールが 1 つに決まります |
| `find` に対象を足すか | 足さず、`profiles` を作ります | 返す単位（プロフィールごとに 1 件）と項目（メンバーの数）が `find` のヒットと違います。`find` は記録を 1 件ずつ漏れなく返す操作のままにします |
| 一覧の並びの時刻 | 記録時点のメンバーに、最後に Entity が加わった時刻です | `profile_history` の Entity の並びと同じく、所属の始まりを使います。プロフィールのグラフが最後に増えた記録時刻だからです。履歴は出ていった Entity も含めて並べるので、一覧の `at` と履歴の先頭の時刻は違うことがあります |
| 大きいプロフィール | 新しく加わった Entity から、ページで読みます | 1 つの対象が会話ごとに Entity になるので、プロフィールは数千件以上になりえます（[`related` の計測値](../design/search.md#related-の計測値)）。呼び出し側は最近の変化から表示し、古い履歴は求められたときに読みます |

## 8. 実装の入口

| 確認したい箇所 | 置き場所 |
| --- | --- |
| `profiles` | `src/profiles.rs`、`src/profiles/cursor.rs`、`src/profiles/tests.rs` |
| `profile_history` | `src/profile_history.rs`、共通の `src/profiles/cursor.rs`、`src/profile_history/tests.rs` |
| 公開 | `src/lib.rs` に `pub use profiles::*;` と `pub use profile_history::*;` |

使う部品は今あるものです。

- 記録時点の解決は `db::known_at`、Scope の確認は `db::require_scope`、読取りの実行は `Core::read` です。
- 可視性の述語は [knowledge/visibility.rs](../../crates/memnive-core/src/knowledge/visibility.rs) の `published_at` と `open_at` です。履歴は閉じた行も読みます。「`known_at` までに始まった行」の条件は `published_at` と同じ式（`known_from <= :known_at`）なので、述語は足しません。
- Claim の中身は [knowledge/read.rs](../../crates/memnive-core/src/knowledge/read.rs) の読取りを使い、`get_knowledge` と同じ値を返します。
- `ClaimDecision` は通常の構成でも公開し、呼び出し側が `JudgmentHistory` の `decision` を値ごとに扱えます（[lib.rs](../../crates/memnive-core/src/lib.rs)）。
- 語の抽出と照合の式は、`find` が使う `words` と `match_expression` です。
- cursor の符号化、復元の ID、条件のハッシュ（`FieldHasher`）は `find` と `related` の部品を使います。cursor の先頭には操作ごとの印（`profiles:`・`profile_history:`）を付けます。
- 件数は `DEFAULT_LIMIT` と `LIMIT_RANGE` を使います。Claim の上限 2,000 は `profile_history` の定数にします。

期間の計算（まとめる・切る・重なりを取る）は、SQL から分けた関数にします。DB なしで試せるようにするためです。

## 9. テスト

公開の操作を通して確かめます。記録は [testing.rs](../../crates/memnive-core/src/testing.rs) の部品（`entity`・`claim`・`topic`・`join_profile`・`rename_profile`・`claim_judgment`・`close_claim_judgment`）で作ります。

`profiles`:

- メンバーが 1 つのプロフィールと複数のプロフィールが、それぞれ 1 件で返る。`entities` がメンバーの数と合う。
- 並びが `at` の新しい順で、古い Entity が後から加わったプロフィールが先頭に来る。
- 語が Entity の呼称・説明に一致する場合と、プロフィールの名前だけに一致する場合に返り、どちらにも一致しないプロフィールは返らない。2 つのメンバーに分かれた語は一致しない。
- 記録時点を過去にすると、その時点の所属・名前・メンバーの数で返る。
- 続きを辿ると、すべてのプロフィールに 1 度ずつ届く。件数をページごとに変えても同じ。語に一致したメンバーが並びの Entity と違うプロフィールを入れ、件数 1 で辿っても同じ。
- 返した後に並びの Entity を忘却すると、そのプロフィールが続きにもう一度入る。名前だけで一致していたプロフィールは、名前を作った Entity を忘却すると続きに入らない。
- [4.6 節](#46-profiles-の-cursor)の表の 4 つの状態。
- ほかの Scope のプロフィールが混ざらない。知らない Scope を拒む。

`profile_history`:

- [5.8 節](#58-例)の例と同じ順に記録し、表と同じ形の記録と `present` が返る。過去の `known_at` を渡した結果、`entity` を `E2` にした結果も確かめる。テストの部品は Entity・Claim・Topic を別々の書込みで作るので、時刻は書込みごとに `last_write_at()` で取り、期待する期間はその時刻から計算する。
- 同じプロフィールのどのメンバーを渡しても、同じ結果が返る。
- 出て戻った Entity が期間を 2 つ持ち、戻った時刻で並ぶ。
- 名前を替えると版が 2 つ返り、期間がつながる。
- 判断を閉じると期間が閉じる。同じ組を同じ値で判断し直すと 1 件にまとまる。`outside` と `indeterminate` は返らない。相手がページの外の判断が返る。
- 長さのない期間が返らない。
- `limit` と Claim の上限でページが切れ、続きを辿るとすべての Entity に 1 度ずつ届く。ページをまたぐ Claim・Topic・判断を [5.6 節](#56-上限と続き)のとおりに合わせると、1 ページで読んだ結果と同じになる。判断の両端が別のページにある場合と、同じ組が `corrects` の後に `withdraws` になった場合を入れる。
- 忘却で消えた Entity と、その Entity が作った名前の版が返らない。忘却の後に DB に残った Claim と判断は、関連する Entity が中心のプロフィールに残っているときだけ返る。
- 見えない Entity・ほかの Scope の Entity に `None` を返す。[5.7 節](#57-profile_history-の-cursor)の表の 4 つの状態。
- 返した後に所属や判断を閉じても、同じ `known_at` の結果が変わらない。

期間の関数は、DB を使わない単体のテストで確かめます。

## 10. 計測

`examples/perf.rs` で次の条件を計測しました。結果は[検索構造の計測値](../design/search.md#プロフィールの計測値)に記載しています。

| 測るもの | 条件 |
| --- | --- |
| `profile_history` の 1 ページ目 | 1 つのプロフィールに Entity が 4,000 件と 20,000 件。`limit` は 20 と 100 |
| `profile_history` の最後のページと全ページ | 同じ条件 |
| `profile_history` の 1 ページ目（履歴が長い場合） | Entity が出て戻る回数、名前の版の数、異なる Claim の数を増やした場合 |
| `profiles` の 1 ページ目 | プロフィールが 4,000 件と 40,000 件の Scope。語なしと、語 1 つ |

どちらの並びも、今の索引の順では読めません。ページごとに次の量を読みます。

- `profile_history` は、中心のプロフィールの所属の行（閉じた行を含みます）をすべて読み、Entity ごとに最後の所属の始まりを求めて並べます。続けて、返す Entity の Claim の中身・根拠・時間の境界・Topic・判断・`others` を読み、名前の版をすべて読みます。
- `profiles` は、読取り Scope の開いた所属をすべて読み、プロフィールごとに並びの Entity を求めて並べます。

`related` の計測値（20,000 件のプロフィールで 1 ページ約 11 ミリ秒）は、すべての Entity が 1 つの Claim と 1 つの Topic を共有する合成データの値です。履歴では Claim の中身や各記録の期間も返します。全ページを読む時間は、`related` と同じく、ページの数と所属の行の数の積で増えます。

遅いと分かったら、そのときに、続きの位置から索引で読み始められる形に変えます。先に索引や集計の表は足しません。

## 11. 文書の更新

実装に合わせて、次の文書に仕様と計測値を反映しました。

| 文書 | 足すこと |
| --- | --- |
| [検索構造](../design/search.md) | 「読取りの操作」の表に 2 行。`profiles` と `profile_history` の節。「読取りの実行」の読み直しの対象。計測値。「実装の入口」の行 |
| [Workerの責務](../design/worker-responsibilities.md) | 「読取りの入口」に、2 つの操作の Scope の解決 |
| [ドキュメント一覧](../README.md) | `search.md` の「扱う内容」と、設計案の表のステータス |

## 12. 決まっていないこと

- **`profiles` の重なり**: 続きの途中の忘却で、同じプロフィールが 2 度返ることがあります（[4.6 節](#46-profiles-の-cursor)）。プロフィールの ID を返さないので、呼び出し側は重なりを見分けられません。管理画面の一覧では問題にならない見込みですが、困る呼び出し側が出たら、並びをプロフィールの行番号の順に変えるかを決めます。
- **`OtherEntity` の適用対象の印**: `others` は ID・呼称・プロフィールの名前を返します。適用対象かどうか（`is_target`）が要る呼び出し側が出たら足します。
- **1 つの Entity の Claim が多い場合**: 1 つの Entity の関連 Claim は途中で切りません。Claim は会話の組ごとに作るので、数は組の大きさで決まります。実際のデータでの最大の数は測っていません。
- **メンバーがいなくなったプロフィール**: 最後の Entity が出た後の状態は読めません（[5.2 節](#52-中心のプロフィール)）。要る呼び出し側が出たら、読み方を決めます。
- **実データの計測**: [10 章](#10-計測)の計測は合成データを使っています。
