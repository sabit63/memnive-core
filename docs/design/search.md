# 検索・読取り設計

この文書は、`core` の検索・読取り操作（`find`・`search`・`has_knowledge`・`related`・`profiles`・`profile_history`・`recent_conversations`・`conversation_context`・`list_conversations`・`get`・`get_knowledge`・`export_memories`）、構成ごとの検索対象、RRF 順位付けと原文の片単位並べ替え、記録時点の扱い、および Vector や LLM を使わないときの挙動を説明します。検索・読取り処理を変更または利用する開発者向けです。

- **関連文書**: データモデルと記録時点の単調性は [アーキテクチャとデータモデル](architecture.md)、Vector 構築・LLM 段階は [知識グラフ構築パイプラインとAPI部品](knowledge-pipeline.md)、字句索引の詳細規則と読取り接続は [DBの設計](database.md)、ランキング評価と Embedding 閾値選定は [検索・Embedding 評価ガイド](../evaluation/search-and-embedding.md) を参照してください。

## 目次

- [読取りの操作](#読取りの操作)
- [構成と検索対象](#構成と検索対象)
  - [VectorやLLMを使わない場合](#vectorやllmを使わない場合)
- [探す（`find`）](#探すfind)
  - [cursor と続きの要求](#cursor-と続きの要求)
- [思い出す（`search`）](#思い出すsearch)
  - [候補の集め方](#候補の集め方)
  - [並べ方](#並べ方)
  - [原文の並べ替え](#原文の並べ替え)
  - [意味の下限](#意味の下限)
  - [原文の関連度による絞り込み](#原文の関連度による絞り込み)
  - [検索語の Vector の使い回し](#検索語の-vector-の使い回し)
  - [知識の条件](#知識の条件)
  - [結果](#結果)
- [たどる（`related`）](#たどるrelated)
  - [`related` の cursor](#related-の-cursor)
  - [`related` の計測値](#related-の計測値)
- [共通プロフィール（`profiles`・`profile_history`）](#共通プロフィールprofilesprofile_history)
  - [共通プロフィールの一覧（`profiles`）](#共通プロフィールの一覧profiles)
  - [共通プロフィールの履歴（`profile_history`）](#共通プロフィールの履歴profile_history)
  - [プロフィールの計測値](#プロフィールの計測値)
- [会話・取得・書き出し](#会話取得書き出し)
- [記録時点と読取りの実行](#記録時点と読取りの実行)
  - [記録時点](#記録時点)
  - [読取りの実行](#読取りの実行)
- [実装の入口](#実装の入口)

---

## 読取りの操作

記録の読取りでは、呼び出し側が指定した Scope だけを読みます。例外として `Core::dedupe_scopes` は生の重複判定キーを全有効 Scope で照合します。呼び出し側でアクセス権を確認してください。知らない Scope ID（削除中の Scope を含む）は `UnknownScope` で拒みます（続きの要求では消された Scope を `find`・`related`・`profiles` は空、`profile_history` は `None` として扱います）。

`find`・`related`・`profiles`・`profile_history`・`recent_conversations` の cursor は共通で最大 1,024 バイトです。`recent_conversations` は続きでも Scope の存在を確認します。

| 操作 | 答える問い | 返すもの |
| --- | --- | --- |
| `find` | どんな記録があり、この語はどこに出てくるか | 選んだ種類の記録を新しい順に抜粋付きで返す（語・期間・Source タグ絞り込み、cursor 付き） |
| `search` | この話題について何が分かっているか | 字句・意味・関係・時間を合わせた近い順の上位。`conversations` 指定時は該当会話の原文のみ候補。続きなし・候補数付き |
| `search_relevant_memories` | この話題に特徴的な語や意味が一致する原文はどれか | `search` の順位を保ち、条件を満たす原文の上位と絞り込み後の候補数を返す |
| `has_knowledge` | この Scope に検索できる知識があるか | 指定 Scope のいずれかに選んだ種類の知識が記録時点で 1 件でも見えれば `true` |
| `related` | この記録から関係を 1 歩たどると何があるか | 起点から 1 歩先の記録を新しい順に漏れなく（検索語なし、cursor 付き） |
| `profiles` | どんな共通プロフィールがあるか | 所属 Entity 数・名前・履歴用 Entity を、語絞り込み・最終所属追加順で返す（cursor 付き） |
| `profile_history` | このプロフィールのグラフはどう変わったか | 名前の版・所属 Entity・関連 Claim・Topic をグラフ出現期間付きで返す（cursor 付き） |
| `recent_conversations` | 最近どんな会話があったか | 最終発言の新しい順に Scope ID・会話 ID・件数・最初と最後の発言の属性と抜粋を返す（cursor 付き） |
| `conversation_context` | この原文の前後で何を話したか | 起点と同じ Scope・会話の前後の原文を発言順・全文で返す |
| `list_conversations` | Scope にどの会話があり、抽出はどこまで済んだか | 最初の Memory 時刻順に会話 ID・初回入力 ID・最初と最後の時刻・件数・抽出状態・古い判定を返す（`ConversationPosition` 付き） |
| `get` | この原文の全文は | 1 件の Memory の全文と属性 |
| `get_knowledge` | この Claim・Topic・Entity の中身は | 指定記録時点で見える 1 件の知識 |
| `export_memories` | Scope の原文をすべて | Memory を `row_id` 順に全属性・全文でページ返し（`ExportPosition` 付き） |

- **`has_knowledge`**: 知識のみの `search`・`find` が 0 件のとき、同じ Scope・種類と結果の `known_at` を渡して知識自体の有無を確かめます。`kinds` の Memory は読み飛ばし、知識種類または Scope が空なら `false` です。Topic・Entity はその時点までに公開済み、Claim は公開済みかつ同 Scope にその時点までに保存された根拠 Memory が 1 件以上あるものが対象（`position: withdrawn` も含む）で、種類ごとに最大 1 回の `EXISTS` で判定します。
- **検索時に生成 LLM は呼びません。** 生成 LLM は事前に知識を作って検索対象を増やすだけです。意味検索は `search` へ `Embedder` を渡し、入力・接続先検証後に検索語を分割せず 1 回送ります（通信中は読取り接続を占有しません）。
- **Environment での絞り込み**: `find`・`search`・`recent_conversations` は任意の `environment_ids` を受け取り、その Environment の記録だけを返します。省くと全 Environment が対象です。空の一覧は `Invalid` で、知らない ID は何にも一致しません。`search` は入口の Topic・Entity には当てず、最終の候補（関係たどりで加える Claim を含む）に当てます。`related_to`・`applies_to` のように ID で指した記録と、`get`・`get_knowledge`・`related`・`profile_history`・`conversation_context` の起点は絞りません。`profiles` も絞りません（共通プロフィールは Environment をまたいでまとまるため）。
- **Environment の返却**: 返す記録はすべて Environment ID を持ちます（Memory は属性、Claim・Topic・Entity は各記録、`profiles` は代表 Entity のもの）。自分の環境かどうかの印は呼び出し側が付けます。
- **ステートレスなページング**: `core` は読取り結果を保存しません。続き位置は呼び出し側が持ち回ります（`find`・`related`・`profiles`・`profile_history`・`recent_conversations` は文字列 cursor、`export_memories`・`list_conversations` は位置構造体、`conversation_context` はなし）。

---

## 構成と検索対象

`core` には Vector や LLM のオン／オフ設定はなく、呼び出し側が保存した分だけ検索対象が増えます（LLM 段階を進める場合の Vector 保存前提は [知識グラフ構築パイプラインとAPI部品](knowledge-pipeline.md#パイプラインの全体像と3段階一覧) を参照）。

| 呼び出し側がしていること | 新しい Memory から作られるもの | `search` で見つかるもの |
| --- | --- | --- |
| `save` のみ | 原文と全文索引 | 原文の字句検索（知識条件を付けると原文は未確認） |
| ＋ `run_vector_step` | 上記 ＋ 原文の Vector | 原文の字句・意味検索 |
| ＋ LLM 3 段階 ＋ Claim・Entity の `run_vector_step` | 上記 ＋ Claim・Topic・Entity・知識 Vector（Topic なし）・共通プロフィール・知識索引 | 原文と知識の字句・意味検索、関係たどり候補、保存済み値による条件判定 |

```mermaid
flowchart TB
    M["Memory原文"] --> F["memory_fts（原文の字句索引）"]
    M --> V["memory_vector（run_vector_step）"]
    M --> L["LLM段階<br/>plan・contents"]
    L --> K["Claim・Topic・Entity"]
    K --> KF["knowledge_fts（知識の字句索引）"]
    K --> KV["claim_vector・entity_vector・entity_alias_vector"]
    K --> C["候補の組"]
    KV -->|Entity 主名・説明の Vector| C
    C --> J["LLM段階<br/>entity"]
    J --> G["共通プロフィールへの所属"]
    G --> KF
    F --> FI["find"]
    KF -->|別名・共通プロフィール名を除く| FI
    F --> S["search"]
    V --> S
    KF --> S
    KV --> S
    G --> S
    M --> R["related"]
    K --> R
    G --> R
```

- **同一性判断と Vector**: Entity の公開時に、Vector がなくても正規化名の一致による候補組を書き込みます。ただし `entity` の貸出しは、指定した Vector 接続先について、その Scope の公開済み Entity の呼称・説明にそれぞれ Vector または失敗印が揃うまで待ちます。判定対象がある待機中の Scope は `llm_work_status` の `waiting_for_vectors` で確認できます。
- **字句検索の照合方針**: 原文は `memory_fts`、知識（Claim 本文・Topic 見出し・Entity 主名・別名・説明・共通プロフィール名）は `knowledge_fts` を使います。一致は常に語の単位（UAX #29・IPADIC・NFKC_Casefold・ストップワード除外後の完全一致）です。`.`・`_`・`:` でつながる識別子（`words.rs`・`github.com` 等、数字間 `3.14`・`192.168.0.1`・`v1.2` は除く）は**索引側のみ**部分語も登録し、検索語は全体のまま照合します（検索語を割ると `rs`・`com` で大量ヒットするため）。それ以外の部分一致（`猫` で `子猫`）はありません。詳細な抽出・正規化規則は [DBの設計の字句索引](database.md#字句索引) を参照してください。
- **Vector と解釈の役割**: Vector の近さは候補を広げるだけで、Entity の同一性（共通プロフィール所属）や主張の真偽は確定しません。Claim の新旧関係は記録期間・適用期間・位置付け・根拠の発言日時から読む側が判断します。Claim の `at` は根拠 Memory の最新発言日時（なければ保存時刻）なので、後から同じ主張に触れた発言があると新しくなります（個別の発言日時は根拠 Memory を `get` で確認）。

### VectorやLLMを使わない場合

| 条件 | `search` の挙動 |
| --- | --- |
| `Embedder` を省いた、または検索語が空白のみ | Embedding を呼ばず `semantic` は `NotRequested`（空文字列は `Invalid`） |
| 渡した接続先が未登録（保存も失敗印もなし） | 検索語を送り成功すれば `Used`（検索では接続先登録しない。同接続先の保存済み Vector がなければ意味候補は空） |
| `query_vector_cache` が真で同接続先・同検索語がメモリにある | Embedding を呼ばず `semantic` は `Cached` |
| 渡した接続先の次元・最大字数が登録と不一致 | 呼出し前に `VectorTargetMismatch`（失敗印のみの登録でも拒否） |
| 下限が不正、または接続先の次元・最大字数が 0 | 呼出し前に `Invalid` |
| Embedding が失敗 | `Failed(error)` と字句一致ベースの結果を返す（本数≠1・次元不一致・非有限値・ノルム 0 は `InvalidResponse`） |
| Embedding が取消し、または通信中に取消し | 検索全体を `Cancelled` で打ち切る |
| LLM 段階を進めない | 新規知識は増えない（保存済み知識はそのまま検索可能） |

- `NotRequested`・`Failed` でも字句一致から関係をたどります。`Used`／`Cached` は検索語 Vector が得られたことを表し、下限到達 0 件でもそのまま返ります。
- `related`・`profiles`・`profile_history` は Vector も LLM も呼びません（同一性判断未実施時は公開済み Entity ごとに単独プロフィールが返ります）。

---

## 探す（`find`）

`find` は、語・期間・Source タグをすべて省くと選んだ種類の見える記録を新しい順にページ返し、条件指定時はすべてを満たす記録に絞ります（[find.rs](../../crates/memnive-core/src/find.rs)）。

- **語**: 抽出語をすべて含む記録（AND）。抽出後に語が 0 件なら一致なし、空文字列・NUL は `Invalid`。
- **期間**: 並べる順に使う時刻（下表）の半開区間 `[from, to)`。`from >= to` は拒否。
- **Source タグ（`source_tag`）**: 1〜500 字の完全一致（NUL 拒否、省略時は不問）。`search` と共通の判定表を使います。
- **対象（`FindTargets`）**: 原文・Claim 本文・Topic 見出し・Entity 呼称＋説明から選択（既定は原文のみ、知識代表済みも対象）。Entity は呼称と説明を合わせて全語一致で 1 件。別名と共通プロフィール名・説明は対象外。
- **Environment（`environment_ids`）**: 指定した Environment の記録に絞ります。続きの要求では同じ集合を渡します（順序と重複は不問、集合が変わると `InvalidCursor`）。
- **件数**: 1〜100（既定 20、ページごとに変更可）。

| 種類 | Source タグ一致条件（`find`・`search` 共通） | 並べる順に使う時刻 | 見える記録（`find`） |
| --- | --- | --- | --- |
| 原文（Memory） | その Memory のタグが一致 | 発言日時（なければ保存時刻） | 記録時点までに保存済み |
| Claim | 同 Scope で記録時点までに保存された根拠 Memory の 1 件以上が一致 | 同 Scope で記録時点までに保存された根拠 Memory の最新発言日時（なければ保存時刻） | 記録時点までに公開済み |
| Topic | 記録時点までに公開された所属 Claim の 1 件以上が上条件に該当 | 公開時刻 | 記録時点までに公開済み |
| Entity | 記録時点までに公開された関連 Claim の 1 件以上が上条件に該当（適用対象かは不問） | 公開時刻 | 記録時点までに公開済み |

並び順は **時刻降順 → 種類順（原文・Claim・Topic・Entity）→ `row_id` 降順**（採点なし）。抜粋は最初の一致語基準（語なしは先頭）の最大 1,000 字（Entity は呼称と説明を改行連結）。

### cursor と続きの要求

cursor は DB 非保存の文字列です（[find/cursor.rs](../../crates/memnive-core/src/find/cursor.rs)）。渡された記録時点（省略含む）・切り詰め後 `known_at`・その時点までに保存された原文の最大 `row_id`・末尾結果の時刻／種類／`row_id`・復元 ID・条件ハッシュを持ちます。

- `find` と `profiles` は続き要求でも cursor 照合前に検索語を検証し、空・NUL は `Invalid` を返します。
- 条件ハッシュは Scope 集合（順・重複不問）・Environment 集合（順・重複不問、省略と指定は別）・生の検索語文字列・期間・Source タグ・対象・渡された記録時点から作ります。続き要求には初回と同じ入力（`known_at` も切り詰め前の値または省略のまま）を渡します。

| 続き要求の状態 | 結果 |
| --- | --- |
| 渡した記録時点が初回と異なる | `KnownAtMismatch` |
| 条件が異なる・cursor 破損 | `InvalidCursor` |
| 1 ページ目以降に `restore` で復元した | `CursorExpired`（最初からやり直し） |
| 1 ページ目以降に削除された Scope がある | その Scope を空として残りの続きを返す |

並び順は行自身で決まるため途中削除があっても継続でき、件数打ち切りなく全件へ到達します。

---

## 思い出す（`search`）

`search` は検索語が必須（空・NUL 拒否）、件数 1〜100（既定 20）です（[search.rs](../../crates/memnive-core/src/search.rs)）。

- **`conversations`**: Scope と会話 ID の組を 1〜100 件渡すと該当会話の原文のみを候補にします（`scope_ids` 外は不一致、次発言伝播も同条件、会話 ID なし原文・Claim・Topic・Entity は除外）。
- **`source_tag`**: 関係たどり後に `find` と同じ条件で絞り込みます。
- **ページングなし・候補数（`candidates`）**: 上位件数のみ返し、条件（`include_unknown` 含む）適用後・件数カット前の総候補数を常に返します（続きを網羅したい場合は `find`・`related` を使用）。
- **全件採点と計測値**: 採点前の上限カットを行わないため `candidates` と順位が正確です。合成データ（`examples/perf.rs`、Memory 8,000 件）で頻出語の字句検索約 0.067 秒、希少語 2 語約 0.0004 秒。原文並べ替え（上位 60 件＋次発言）は実会話 DB（Memory 1,354 件・bge-m3・リリースビルド、16 問差分）で 1 問あたり約 +0.07 秒でした。実データで遅いと判明した段階で上限を導入します（[判断記録](../decisions/over-engineering.md#4-検索findテキスト処理)）。

### 候補の集め方

| 経路 | 対象（[search/candidates.rs](../../crates/memnive-core/src/search/candidates.rs)） |
| --- | --- |
| 字句で直接 | 検索語のいずれかを含む記録（OR）。原文は `memory_fts`、Claim 本文・Topic 見出し・Entity 主名・別名・説明は `knowledge_fts`。開いている共通プロフィール名に一致すると記録時点で所属する Entity が候補 |
| 意味で直接 | 検索語 Embedding 成功時、同接続先 Vector を持つ原文・Claim・Entity。片ごとの `(cos + 1) / 2` の最大値が下限（既定 `0.78`）以上 |
| 関係をたどって | `SearchScope::kinds` に Claim を含むとき、直接ヒットした Topic・Entity を入口に関連 Claim を追加。Entity は主名・別名・共通プロフィール名のいずれかに一致した入口なら記録時点で同じプロフィールの全メンバーの Claim まで展開し、説明文だけに一致した入口ならその Entity の Claim のみ追加 |

別名の字句一致と Vector 一致は、親の Entity に集約します。別名ごとに独立して照合し、意味スコアは主名・別名・説明の全片の最大値です。別名の意味スコアが下限に達した場合も、主名と同じくプロフィール全体へ展開します。複数の別名で同じ Claim に到達しても関係順位の加点は 1 回です。別名は `EntityView`・`ProfileView` には含めません。

Topic・Entity は `SearchScope::kinds` に含まれなくても Claim が含まれれば入口として探索します（既定の出力種類は原文と Claim）。候補から除外されるのは次の 6 つです。

1. **可視性・Scope 外**: 記録時点で見えない記録（原文は `saved_at > known_at`、知識は未公開）および読取り Scope 外。
2. **記録時間開始より前（`known_since`）**: `(known_since, 切り詰め後 known_at]` に可視になった記録（原文 `saved_at > known_since`、知識 `known_from > known_since`）のみ残す。入口の Topic・Entity にはかけず、たどった先の Claim に適用（`known_since < 0` や明示 `known_at` 超過は `Invalid`、切り詰め後 `known_at` 以上は空結果）。
3. **知識で代表済みの原文**: 記録時点で見える Claim の根拠になっている原文（`include_represented: true` で含める）。Claim 0 件抽出や記録時点後抽出の原文は残ります。
4. **期間（`period`）外**: 原文は発言日時（なければ保存時刻）、Claim は同 Scope・記録時点以前に保存された根拠 Memory の最新発言日時（なければ保存時刻）、Topic・Entity は公開時刻で判定（入口の Topic・Entity にはかけない）。
5. **知識の条件で除外**: [知識の条件](#知識の条件) で不一致と確定した記録。
6. **Environment（`environment_ids`）外**: 指定した Environment に属さない記録。入口の Topic・Entity にはかけない（別の Environment の Entity を入口に、同じ共通プロフィールの Claim へ届くため）。

- **字句スコア（IDF 重み付き被覆率）**: 本文を文（改行、`。`、直後が空白か文末の `.`）で区切り、最大重み文の検索語重み割合（`0..=1`）を使います（[text/lexical.rs](../../crates/memnive-core/src/text/lexical.rs)）。2 語以上では `ln((N_matched + 1) / (df(t) + 1)) + 1`（`N_matched`＝字句一致した固有記録数、`df(t)`＝走査種類全体での `Key` 単位出現数、Entity は主名・全別名・説明・プロフィール名を `Key` 単位で 1 文書として数え最高文値を採用）、1 語クエリの重みは常に 1 です。字句一致候補は下限未満でも計測した `similarity` を返します（意味順位は付かない）。

### 並べ方

確かな候補と未確認の候補（`include_unknown: false` で除外）を別グループに分け（確かな候補の後へ未確認を配置）、各グループ内で新しさ以外の有効チャネルの寄与 `重み / (60 + 順位)` を大きい順に加算し、基礎点 `base_rrf` を求めます（[search/rank.rs](../../crates/memnive-core/src/search/rank.rs)）。値のないチャネルは加算しません。

| # | チャネル | 重み | 順位付け規則 |
| --- | --- | ---: | --- |
| 1 | 字句で直接 | 1.0（弱い字句一致は字句スコア） | IDF 重み付き被覆率の降順（同点は競技順位） |
| 2 | 意味で直接 | 1.0 | 類似度（下限以上のみ）の降順（競技順位） |
| 3 | 関係をたどって | 1.0（弱い入口しかない場合は入口の字句スコアの最大値） | 入口 Topic・Entity をチャネル 1・2 の RRF で並べ、各 Claim へ最良入口順位を割当て後、グループごとに 1 から振り直し（原文は対象外） |
| 4 | 期間の重なり | 1.0 | `validity: Period` 指定時、適用期間が決まる Claim に対し `Overlap` は `(重なり長, 密着度 重なり長 / 適用期間長)`、`Covers` は密着度で降順（無期限は密着度 0、不明・逆順や Claim 以外は対象外） |
| 5 | [新しさ](#新しさ)（`SearchRanking::recency`・任意） | 3.0（係数、主題語証拠を欠く弱い一致は 0） | 経過時間に応じて基礎点に加点 |
| 6 | 時間近接（`SearchRanking::near_time`・任意） | 0.5 | 指定 UTC Unix ミリ秒への距離昇順（絞り込みなし）。原文は `abs(at - target)`、Claim は適用期間と発生期間の半開区間 `[start, end)`（包含 0、`target < start` は `start - target`、`target >= end` は `target - end + 1`、片側 `Unknown` でも外側確定なら計算）の小さい方を主キー、距離 0 時の発生期間距離を副キー（Topic・Entity・境界不明は対象外） |

最終スコアが同点なら、時刻（`at`）の降順、種類順（原文・Claim・Topic・Entity）で並べます。時刻も種類も同じ場合、Claim は公開時刻（`known_from`）の降順、さらに公開時刻も同じなら `row_id` の昇順（保存順、同一チャンク内では抽出順）で並べます。原文・Topic・Entity は `row_id` の降順です。

- **弱い字句一致と主題語証拠**: 字句候補収集時の走査母集団（Scope・可視性・原文/Claim の Environment・原文の期間/会話/代表済み除外を適用済み、後段の `source_tag`・`known_since`・知識条件・Claim の期間適用前）で 1 件以上現れた検索語（観測語）が 2 語以上あるとき、文書の全出現語の観測語 IDF 和が観測語全体の 50% 未満で、かつ最大 IDF の 85% 以上の語を含まない記録を「弱い字句一致」とします（1 語クエリ・観測語 1 語以下・僅差の IDF では発動しません）。弱い字句一致では字句チャネルの実効重みをその記録の字句スコアへ縮小し、意味一致のない弱い字句一致の入口だけから到達した Claim は、関係チャネルの実効重みを入口の字句スコアの最大値へ縮小します。入口の最良順位と最大スコアは別々に求めます。強い入口が 1 つでもあれば関係の重みは縮小しません。強い字句一致も強い関係入口も持たない弱い一致（意味一致ありかつ字句一致なしの記録は保護。ただし直接の弱い字句一致がある場合は意味一致があっても加点しない）には `recency` 加点を適用しません。

#### 新しさ

`recency` を指定したときだけ、選んだ軸の経過時間（ミリ秒）から半減期 24 時間の双曲線減衰を計算します。

```text
decay = 1 / (1 + elapsed_ms / 86_400_000)
contribution = base_rrf × 3.0 × decay
fused = base_rrf + contribution
```

経過 0 時間で基礎点の 4 倍、24 時間で 2.5 倍、30 日で約 1.10 倍になります。指定なし・軸の対象外・未来時刻・主題語証拠を欠く弱い一致の候補は加点 0 です（説明出力からも `Recency` を除きます）。適用期間が不明という理由で Claim を減点することはありません。説明出力の `Recency` は経過時間の昇順で同値を同順位とする密順位を `rank` に、減衰係数を `raw_score` に、実際の加点を `contribution` に示します。密順位は得点に使いません。

- `At` は `validity: At(t)` のときは `t`、それ以外は `known_at` を基準に `at` からの経過を測ります。
- `Recorded` は `known_at` を基準に保存・公開からの経過を測ります。
- `ValidFrom` と `Expiry` は Claim 専用です。基準は `At(t)` では `t`、`Period` では `to - 1`、指定なしでは `known_at` です。開始が基準より後の期間や逆順・空の期間は対象外です。`ValidFrom` は確定した開始からの経過を測ります。`Expiry` は未終了・無期限を 0、終了済みを `基準時刻 - 終了時刻 + 1` ミリ秒とし、終了不明は対象外です。

### 原文の並べ替え

長い会話原文で一部だけが一致する場合の精度を高めるため、確かな候補・未確認の候補のグループごとに原文（Memory）同士の順だけを決め直します（Claim・Topic・Entity の位置と順は変えません。[search/rerank.rs](../../crates/memnive-core/src/search/rerank.rs)）。

1. **一段目**: 上の計算で全候補を並べ、原文が占めたスロット位置を記憶します。
2. **プール**: 一段目の上位 60 件の原文を採点対象にします。
3. **片の採点**: 各原文を保存済み `memory_vector` の片（`start_char`〜`end_char`）へ分け（検索語 Vector なしまたは同接続先 Vector なし時は本文全体を 1 片）、各片で以下を計算し最大片の値を原文スコアにします。
   - **意味**: 片と検索語の類似度（下限未満も使用、Vector なしは 0）。
   - **BM25**: 片を 1 文書として `k1 = 1.2`・`b = 0.75`、`idf(t) = ln(1 + (N - df(t) + 0.5) / (df(t) + 0.5))` と平均長を全プール片から計算（索引と同じ正規化語＋識別子部分語）。
   - **近接**: 片内の全検索語を含む最短語窓（ストップワード除外位置）で `(窓内語 idf 和 / 全検索語 idf 和) × (出現語種数 / 窓語数)`。重複除去前の検索語に隣接する異なる語組があれば片内隣接割合との平均。
   - **標準化と合成**: 平均 `μ` と標準偏差 `s` は、意味では Vector のある片だけ、BM25 ではスコア 0 を含む全プール片で求めます。各値を `clamp(0.5 + (x - μ) / (6s), 0, 1)` に変換し、母集団が 2 片未満または `s <= 1e-12` なら 0.5 とします。Vector のない片の意味と検索語に一致しない片の BM25 は変換せず 0 とします。片スコアは **`意味 + BM25 + 0.5 × 近接 + 0.5 × 意味 × BM25`** です。
4. **会話の次発言への伝播**: プールの各原文から、同 Scope・同会話で直後の可視原文 1 件だけを調べます。条件に合わなければそこで止め、さらに先へは伝播しません。合う場合はその原文に `0.5 × 値 × min(1, 字数 / 80)` を加算します（値が 0 なら探索せず、未採点なら採点してから加算。質問直後の回答を拾うため）。新規追加された次発言は伝播元の弱い字句一致フラグを引き継ぎ、既存候補が弱い字句一致であっても強い伝播元から伝播した場合は弱いフラグを解除します。
5. **原文同士の順**: スコア降順の `Rerank`（重み 2）と指定時の時間近接（重み 0.5）を原文内で順位付けし、RRF で基礎点を求めます。未採点の原文には採点済みの後に一段目の順で `Rerank` 順位を付けます。新しさを指定した場合は一段目と同じ門番・減衰式で加点し、同点は一段目と同じ規則で決めます。
6. **スロット戻し**: 1 で原文が占めた位置へ 5 の順で戻し、4 で増えた超過分はグループ末尾へ追加します（追加原文は `lexical = 0`、`similarity = None`）。

`search_explain`・`SearchEvalOptions`・`RerankParams` を外部から使うには `--features testing` が必要です。既定のパラメータは `RerankParams::DEFAULT` で、`SearchEvalOptions::rerank` で変更／無効化、`search_explain` でチャネル寄与を確認できます（[手元の DB で Memory の順位を測る](../evaluation/search-and-embedding.md#2-手元の-db-で-memory-の順位を測るsearch_db)）。

### 意味の下限

`SearchInput::min_similarity` は要求ごとに指定し、省略時は公開定数 `DEFAULT_SIMILARITY`（**`0.78`**、`(cos + 1) / 2` で cosine 約 0.56）です（`Embedder` 省略時も有限な `0..=1` に限定）。類似度そのものを使うのはこの下限と原文並べ替えの片採点だけです。

- **`search` で下限が決める 3 点**: (1) Vector のみ一致の記録・Entity 入口を候補に入れるか（字句一致は下限未満でも残る）、(2) 意味順位を付けるか、(3) `candidates` 件数。
- **呼び出し側でのモデル別設定**: cosine 分布はモデルごとに異なるため、Worker が接続先ごとに `min_similarity` を設定・管理して渡します（利用者入力へそのまま露出させず呼び出し側で管理します。`0.78` はモデル別検証値ではないため）。また、読取り Scope の 1 つでも Embedding を許可していれば Worker が `Embedder` を渡し（停止・再試行待ち中は省略）、`Failed(error)` 時は字句結果を返しつつ再試行間隔と診断を記録します。
- Entity 保存時の候補下限（既定 `0.80`）とは独立です（[Entity 候補下限のモデル別参考値](../evaluation/search-and-embedding.md#entity-候補下限のモデル別参考値)）。`find` は網羅性と記録時点不変性を保つため Vector と下限を持ちません。

### 原文の関連度による絞り込み

頻出語だけの一致を除きたい場合は、`Core::search_relevant_memories` に `SearchInput` と `LexicalFilter { min_coverage, max_prevalence }` を渡します。`scope.kinds` は原文（`RecordKind::Memory`）のみを指定します。`scope.kinds` が空または他の種類を含む場合や、どちらかのしきい値が非有限または `0..=1` の範囲外の場合は `Invalid` です。

1. **母数**: `known_at` 時点の読取り Scope 全体の原文数を `N`、そのうち検索語 `t` が 1 回以上現れる原文数を `df(t)` とします。`N` にはどの語にも一致しない原文も含めます。期間・Environment・会話・代表済み原文・`source_tag`・`known_since` の条件は候補だけに適用します。この集計は被覆率の判定専用で、順位付け用の IDF は通常検索と同じ候補から計算します。
2. **特徴的な語**: 一致した原文自身を除く出現率 `p(t) = (df(t) - 1) / (N - 1)` が `max_prevalence` 以下の語を数えます。`N <= 10` なら出現率を問わず数えます。
3. **文ごとの被覆率**: 重複を除いた検索語全体の集合を `Q`、同じ 1 文に一致した特徴的な検索語の種類数を `selective_matches` とし、`selective_coverage = selective_matches / |Q|` を求めます。分母には頻出語・未出語を含めます。全語が未出なら被覆率は 0 とします。IDF で重み付けせず、字句スコアが最高の文以外も判定します。

`Core::search` と同じ候補全体で順位付け・原文の並べ替え・次発言への伝播を済ませ、次のいずれかを満たす原文を残します。

- いずれかの 1 文で `selective_coverage >= min_coverage`。
- 原文の直接の類似度が `score >= effective_min_similarity` を満たす（[意味の下限](#意味の下限) は `min_similarity`、省略時は `DEFAULT_SIMILARITY`）。

`min_coverage = 0` なら伝播だけで加わった原文も含めて全候補を残します。残った原文の順序と `SearchHit.lexical` は変えず、絞り込み後の件数を `candidates` とし、最後に `limit` を適用します。`Core::search` にはこの絞り込みを適用しません。

### 検索語の Vector の使い回し

`SearchInput::query_vector_cache: true`（既定 `false`）で検索語 Vector を `Core` メモリ上にキャッシュします（[search/query_cache.rs](../../crates/memnive-core/src/search/query_cache.rs)）。

- **キー・対象・上限**: 接続先（ID・次元・最大字数）と検索語の完全一致。登録済み接続先の検証通過 Vector のみ格納（未登録・失敗・不正応答は対象外）。`Core` 全体で **4 MiB** の LRU（Vector バイト数＋UTF-8 長＋固定分の和、単体超過は非格納）。
- **命中と Worker の扱い**: 命中時は `Embedder` を呼ばず `semantic = Cached` となります。API を呼んでいないため、Worker は `Cached` を接続先成功として記録せず再試行待機・停止も解除しません。
- **消去と競合**: `delete_vectors` は該当接続先のみ、`forget`・`delete_scope`・`clear_scope`・`Core::clear_query_vectors`・クローズ時は全項目を消去します（`false` 検索では消えず、設定無効化時や明示消去時は Worker が `clear_query_vectors` を呼ぶ）。検索開始後に消去が走った場合は取得 Vector を格納しません（検索自体は成功）。DB に書かないため `last_write_at` は進みません。

### 知識の条件

`SearchConditions` は保存済み値で判定します（[search/conditions.rs](../../crates/memnive-core/src/search/conditions.rs)）。

| 条件 | 判定 |
| --- | --- |
| 適用時点・期間（`validity`） | Claim 適用期間で判定（`At` または `Period` の `Overlap`/`Covers`、半開区間）。開始≧終わりは先に未確認、既知境界で外確定なら除外、不明境界が必要なら未確認（`unbounded` は不明ではない） |
| 発生期間（`occurred_period`） | 両端解決時のみ判定（包含＝一致、完全外＝除外、一部重なり・未解決・なし＝未確認） |
| 位置付け（`position`） | 7 値から 1 つ一致。位置付けなしは未確認 |
| 適用対象（`applies_to`） | 指定 Entity または記録時点で同共通プロフィール所属 Entity が適用対象にあれば一致、適用対象なしは未確認、別 Entity のみなら除外 |
| 関係（`related_to`） | 指定記録から 1 歩先だけを残す（候補は増やさない、下表） |

- 複数条件は 1 つでも不一致なら除外、除外がなく 1 つでも未確認なら未確認。期間系の `from >= to` は `Invalid`。原文・Topic・Entity は Claim 専用の 4 条件のいずれかを指定すると未確認になります。
- `related_to`・`applies_to` へ記録時点不可視または読取り Scope 外の記録を渡すと結果は空です。

| `related_to` / `related` の起点 | 1 歩先（同 Scope・記録時点可視のみ） |
| --- | --- |
| 原文 | その原文を根拠に持つ Claim |
| Claim | 根拠の原文、所属 Topic、関係する Entity |
| Topic | 所属 Claim、所属 Claim を共有する Entity |
| Entity | 関係する Claim、関係する Claim を共有する Topic、同じ共通プロフィールに所属する他 Entity |

※`related_to` は絞り込みのみのため、Claim から根拠原文を返すには原文が検索語一致かつ `include_represented: true` である必要があります。検索語なしで 1 歩先を全取得するには `related` を使います。

### 結果

`SearchOutput` はヒット一覧・`candidates`・切り詰め後 `known_at`・`semantic` を返し、`SearchHit` は Scope ID・同点時刻・記録・`lexical`・`similarity`（計測時のみ）・未確認フラグを持ちます。

| 種類 | 記録の中身 |
| --- | --- |
| 原文 | 属性（入力 ID・Environment ID・会話 ID・話者・発言日時・保存時刻とタイムゾーン・Source タグ）と抜粋（最大 1,000 字。並べ替え最高片の窓、検索語なしは片先頭、未採点は字句一致または最類似片先頭） |
| Claim | 本文・位置付け・適用期間・発生時刻・根拠区間（記録時点可視のみ）・公開時刻、所属 Topic、関係 Entity 呼称 |
| Topic | 見出し・分類・記録時点可視の所属 Claim ID（行番号順）・公開時刻（本文は `get_knowledge`） |
| Entity | 呼称・説明・公開時刻・記録時点の共通プロフィール（名前・作成 Entity の説明・メンバー） |

抜粋（`Excerpt`）は本文・開始／終了位置（Unicode スカラー値）・全体字数・前後省略フラグを持ちます。

```rust
let output = core.search(
    &SearchInput {
        scope_ids: vec![scope],
        query: "本番ログの保持期間".into(),
        min_similarity: None,
        conditions: SearchConditions {
            position: Some(Position::Planned),
            validity: Some(SearchValidity::Period {
                range: SearchTimeRange { from, to },
                mode: ValidPeriodMode::Overlap,
            }),
            include_unknown: false,
            ..SearchConditions::default()
        },
        ranking: SearchRanking {
            recency: Some(RecencyAxis::ValidFrom),
            near_time: None,
        },
        known_at: Some(known_at),
        ..SearchInput::default()
    },
    Some(&embedder),
    &cancel,
)?;
```

---

## たどる（`related`）

`related` は検索語なしで 1 記録から関係を 1 歩たどった全記録を一覧します（[related.rs](../../crates/memnive-core/src/related.rs)）。

- 入力は単一 Scope ID・起点（`SearchRef`）・`kinds`（省略時は全種類、空一覧拒否）・`known_at`・`limit`（1〜100 既定 20）・cursor。
- 1 歩先 SQL は `search` の `related_to` と共通（[search/relations.rs](../../crates/memnive-core/src/search/relations.rs) `neighbors_sql`）で、知識で代表済みの原文も返します。他 Scope・不存在・不可視起点は空ページ、不明 Scope は `UnknownScope`。
- ヒット形式（`FindHit`）・抜粋（先頭最大 1,000 字）・並び順は `find` と同一です。

```rust
let page = core.related(
    &RelatedInput {
        kinds: Some(vec![RecordKind::Topic]),
        cursor: previous.next_cursor,
        ..RelatedInput::new(scope, SearchRef::Entity(entity))
    },
    &cancel,
)?;
```

### `related` の cursor

`find` と同じ構造の文字列 cursor です（[related/cursor.rs](../../crates/memnive-core/src/related/cursor.rs)）。条件ハッシュは Scope ID・起点・種類集合・渡された `known_at`。`KnownAtMismatch`・`InvalidCursor`（`find` の cursor 流用含む）・`CursorExpired`（復元後）、および Scope 削除・起点忘却後の空ページも同じ規則です。記録時点の単調性と関係の非追記性により、重複・漏れなく全件へ到達します。

### `related` の計測値

各ページで 1 歩先を SQL 内で時刻順ソートするため、全ページ走査時間は 1 歩先数の二乗に比例します（合成データ `examples/perf.rs`、Memory 40,000 件での大規模プロフィール起点）。

| プロフィール Entity 数 | 1 ページ目（100 件） | 最終ページ（100 件） | 全ページ（100 件ずつ） | 全ページ（20 件ずつ） |
| --- | --- | --- | --- | --- |
| 4,000 | 約 2 ms | 約 1.5 ms | 約 0.08 秒（41 ページ） | 約 0.36 秒（201 ページ） |
| 20,000 | 約 11 ms | 約 8 ms | 約 2.1 秒（201 ページ） | 約 9.9 秒（1,001 ページ） |

- `kinds` から Entity を除けばプロフィール成員は並べず（同 Entity → Topic は約 0.01 ms）、通常の 1 ページは約 0.02〜0.04 ms です。実データで全ページ走査が問題になった時点で索引順へ切り替えます（[判断記録](../decisions/over-engineering.md#4-検索findテキスト処理)）。

---

## 共通プロフィール（`profiles`・`profile_history`）

### 共通プロフィールの一覧（`profiles`）

指定 Scope 内で記録時点に所属があるプロフィールを 1 件ずつ返します（[profiles.rs](../../crates/memnive-core/src/profiles.rs)）。

- `words` 指定時は、1 Entity の呼称・説明またはその時点のプロフィール名に全語が含まれるものに絞り、別名は照合しません（`find` 共通規則。空・NUL は `Invalid`、抽出後 0 語は空ページ）。
- 各ヒットはメンバー数・名前（忘却時は `None`）・履歴を開くための代表 Entity を持ち、最新所属開始時刻→Entity 行番号降順で並びます（語一致時は一致メンバー先頭、名前のみ一致・語省略時は並び決定 Entity）。

```rust
let page = core.profiles(&ProfilesInput { scope_ids, ..Default::default() }, &cancel)?;
if let Some(hit) = page.hits.first() {
    let input = ProfileHistoryInput {
        known_at: Some(page.known_at),
        ..ProfileHistoryInput::new(hit.scope_id, hit.entity)
    };
    let history = core.profile_history(&input, &cancel)?;
}
```

### 共通プロフィールの履歴（`profile_history`）

指定 Entity が記録時点で所属するプロフィールの履歴を返します（不可視なら `None`。[profile_history.rs](../../crates/memnive-core/src/profile_history.rs)）。読取れるのは `known_at` までに始まった期間で、それ以降の終了は `known_to: None` です。`present` は半開区間で、重複・隣接区間を統合し空区間を除きます。

| 記録 | ページ範囲と期間 |
| --- | --- |
| 名前 | 忘却済み版を除く全版の `period` を毎ページ古い順で返す |
| Entity | 過去退出 Entity を含む。`present` は中心プロフィール所属期間。最終加入時刻→行番号降順 |
| Claim | ページ内関連 Entity の所属期間を合成し Claim 公開前を除外。本文・根拠・時間境界は `get_knowledge` 共通。`others` は記録時点で別プロフィールにいる関連 Entity とプロフィール名 |
| Topic | ページ内所属 Claim 期間から Topic 公開前を除外して合成。重なりが残る Claim ID を返す |

- `profiles`・`profile_history` とも `limit` 1〜100（既定 20）。履歴は Entity 単位で、次 Entity 追加により異なる Claim が 2,000 件を超える場合は手前で切ります（先頭 Entity 単独超過時は全関連 Claim を返却）。ページ結合時は Claim・Topic を ID でまとめ期間の和・Claim ID 和集合を取ります。
- cursor は初回と同条件・元の `known_at` を渡し（`limit` 変更可）、`KnownAtMismatch`・`InvalidCursor`・`CursorExpired` も `find` 共通です。忘却で並び決定 Entity が消えると再出現、名前一致版が消えると除外、履歴起点消去は `None` となります（ページ間削除時に全体を揃える場合は先頭から読み直します）。

### プロフィールの計測値

`cargo run --release --features testing --example perf -- profile-reads` の合成データ（単独は 5 回中央値、全ページは 1 回合計、DB 作成除外）。

| 一覧プロフィール数（各 1 Entity） | 語なし・20 件 | 全件一致 1 語・20 件 |
| ---: | ---: | ---: |
| 4,000 | 11.38 ms | 15.02 ms |
| 40,000 | 134.03 ms | 170.72 ms |

| 履歴 Entity 数 | ページ件数 | 先頭 | 最後 | 全ページ |
| ---: | ---: | ---: | ---: | ---: |
| 4,000 | 20 | 3.79 ms | 3.02 ms | 683 ms |
| 4,000 | 100 | 4.23 ms | 3.27 ms | 153 ms |
| 20,000 | 20 | 20.12 ms | 15.91 ms | 18.34 秒 |
| 20,000 | 100 | 21.29 ms | 16.34 ms | 3.75 秒 |

（全員 1 Claim・1 Topic 共有時。4,000 Entity で直近 20 Entity が各 5 回入退出・名前 21 版・200 Claim の先頭 20 件は 3.23 ms。）

---

## 会話・取得・書き出し

- **`recent_conversations`**（[conversations.rs](../../crates/memnive-core/src/conversations.rs)）: 記録時点までに保存された会話 ID 付き原文を対象に、Scope と会話 ID の組ごとに、最終発言時刻（発言日時がなければ保存時刻）の降順（同時刻は `row_id` 降順）で 1〜100 件ずつ（既定 10）返します。最初・最後の発言の抜粋は先頭最大 **150 字** です。次ページでは `next_cursor` を `cursor` に渡します。最終ページの `next_cursor` は `None` です。
  - ページ間に会話の最終発言が忘却されると、その会話の新しい最終発言が後続ページに再出現することがあります（欠落はしません）。呼び出し側で `(scope_id, conversation_id)` による重複排除を行います。
  - [cursor](../../crates/memnive-core/src/conversations/cursor.rs) は `conversations:` に続く JSON で、初回の要求時点（`requested_at`、省略時は `null`）、確定した `known_at`、末尾の発言時刻と行 ID（`last.at`・`last.row`）、復元 ID（小文字 16 進 32 桁）、条件ハッシュを持ちます。保存時刻は書込みごとに進むため、`saved_at <= known_at` だけで後発の保存を除外できます。発言時刻は未来でも構いません。
  - 続きでは初回の `known_at` 指定（省略を含む）を繰り返すか、返された確定値を渡します。`find`・`profiles` 等の cursor は確定値への置換を認めず初回と同一指定だけを許しますが、ここではどちらも使えます。未来の指定を切り詰めた場合も、途中で確定値を渡した後も、初回の要求値を保持します。負値は `Invalid`、初回明示後の省略や初回要求値・返却確定値以外の時点は `KnownAtMismatch` です。
  - 条件ハッシュの対象は Scope と Environment の ID 集合だけです。順序・重複・`limit` の変更は許容し、Environment の省略と指定は区別します。条件の変更や不正な cursor は `InvalidCursor`、復元後は `CursorExpired` です。全ページで各 Scope の存在を確認し、削除済みなら物理削除待ちでも `UnknownScope` を返します。
  - 各 Scope で `memory_input_by_conversation` 索引から会話 ID 付き原文の有無だけを確認し、なければ時刻順の走査を省きます。記録時点・Environment・ページ境界は候補の取得時に適用します。
- **`conversation_context`** は記録時点までに保存された同 Scope・同会話（発言日時または保存時刻昇順→`row_id` 昇順）から起点の前後各 0〜50 件を全文で返します（`anchor` は 0 始まり）。会話 ID なし原文は起点のみ、不可視起点は `None` です。`conversation_contexts` は同じ読取りを一つのスナップショットで行い、入力順に返します。
  - 前後それぞれで `memory_input_by_conversation` 索引を使い、まず同時刻の `row_id` 範囲を `row_id` 順だけで読み、残りを別時刻から時刻・`row_id` 順で読みます。同時刻に発言が集中しても、起点までの再走査と一時ソートを避けられます。前方（`before`）は降順で両範囲を連結してから反転します。
  - `more_before`・`more_after` の判定には指定件数より 1 件多く探します。指定が 0 件でも 1 件、同時刻だけで指定件数に達した場合も別時刻であと 1 件確認します。
- **`list_conversations`**（[llm/conversations.rs](../../crates/memnive-core/src/llm/conversations.rs)）: Scope に Memory が 1 件以上ある会話（会話 ID なしは入力 ID 単位）を初回 Memory の発言日時（なければ保存時刻）昇順→`row_id` 昇順で 1〜100 件ずつ返します（次ページは `ConversationPosition`、ページ間の忘却・追加で先頭が変わると重複・欠落あり）。各会話には初回入力 ID・Environment ID・最初と最後の時刻・件数・抽出状態（`plan`・`contents`・組 `contents` に失敗印があれば `Failed`〔両段階時は `plan`〕、未抽出・途中状態・`section_rebuild` があれば `Pending`、なければ 0 Claim 含め `Done`）・古いかどうか（`list_outdated_conversations` 同条件、記録なしは古くない）が付きます。

| 操作 | 動き |
| --- | --- |
| `get` | Scope ID と入力 ID 一致行の全文と属性を返す（他 Scope・不存在は `None`、長文も全文） |
| `get_knowledge` | Scope ID・種類・ID・記録時点で可視な 1 件を返す（他 Scope・不存在・不可視は `None`。[knowledge.rs](../../crates/memnive-core/src/knowledge.rs)） |
| `export_memories` | Scope の Memory を `row_id` 順に全属性・会話 ID・全文で 1〜100 件返す（`ExportPosition` は前ページ末尾 `row_id` のみ、知識・Vector は非返却） |

`get_knowledge` の返却内容:

| 種類 | 中身 |
| --- | --- |
| Claim | 本文・位置付け・適用期間・発生時刻・根拠区間（引用順）・公開時刻 |
| Topic | 見出し・分類・公開時刻・記録時点可視の所属 Claim（ID と本文、行番号順。結合が Topic 本文） |
| Entity | 呼称・説明・公開時刻・記録時点可視の関連 Claim（ID と適用対象フラグ、行番号順）・記録時点の共通プロフィール |

Claim 時間境界の `basis` は返却根拠配列の 0 始まりインデックスです。記録時点で基準 Memory が見えない場合その境界は `Unknown` になります（`search` の時間条件・順位と `profile_history` も共通）。

---

## 記録時点と読取りの実行

### 記録時点

記録時点（`known_at`）は「どの記録が見えるか」を決める軸で、発言日時や適用期間とは独立です。単調性の保証は [アーキテクチャの記録時点の履歴と単調性](architecture.md#記録時点の履歴と単調性) にあります。

- **既定と切り詰め**: 省略時は `core_state.last_write_at`、それより未来の値も `last_write_at` へ切り詰めます（負値は拒否）。`find`・`search`・`related`・`profiles`・`profile_history`・`recent_conversations`・`conversation_context` は切り詰め後 `known_at` を返します。
- **可視性**（[knowledge/visibility.rs](../../crates/memnive-core/src/knowledge/visibility.rs)）:
  - **知識**: `known_from <= known_at` の Claim・Topic・Entity と、`known_from <= known_at` かつ（`known_to IS NULL` または `known_to > known_at`）の共通プロフィール所属・名前。
  - **原文**: `saved_at <= known_at`。`search`・`find`・`related`・`recent_conversations`・`conversation_context` で共通です。`row_id` は再利用されず（`AUTOINCREMENT`）、保存時刻は書込みごとに進むので、`find` はこれを 1 ページ目で求めた「その時点までに保存された最大 `row_id`」以下として判定し、時刻順の索引だけで読みます。
- **記録区間（`known_since`）**: `search` で指定すると `(known_since, 切り詰め後 known_at]` に新たに可視になった記録のみ残します（負値・明示 `known_at` 超は拒否、切り詰め後 `known_at` 以上は空結果）。
- **削除と Vector**: 忘却・作り直しで消した記録は過去の記録時点でも戻りません。Vector は記録時点の対象外のため、後から Vector が増えると同一 `known_at` でも意味順位は変わります。

### 読取りの実行

`core` は読取り専用接続 2 本で読取りを並行実行し、1 回の試行を 1 つの WAL スナップショット内で行います（物理接続・耐久性・WAL 切り詰め再試行は [DBの設計](database.md#接続と耐久性)）。

- **取消し**: 全操作が `Cancel` を受け取り、候補走査中と SQLite 一定手数ごとに確認して `Cancelled` を返します。
- **削除後の読み直し（`delete_seq`）**: 前景の削除書込みは `COMMIT` の前後で削除回数を進めます。
  - 読取り試行成功後に回数が試行前と異なれば（`COMMIT` 進行中含む）削除後の状態で読み直します。読取り自体のエラーは読み直さず返します。
  - **読み直しより取消しが優先**: 削除をはさんで読み直しが必要になった時点で取消しの旗が立っていれば、読み直さずに即座に `Cancelled` を返します。
  - 専用スレッド（Sweeper）による隠し Scope の消去は不可視行のみのため読み直しを起こしません。
  - 対象は `find`・`search`・`has_knowledge`・`related`・`profiles`・`profile_history`・`recent_conversations`・`conversation_context`・`get`・`get_knowledge`・`export_memories`、および Vector 不足一覧や LLM 入力取得です。
  - 確認前に確定した削除は必ず反映され、確認直後の削除は反映されません（返却済み結果を持ち越さないのは呼び出し側の責務）。

---

## 実装の入口

| 確認したい箇所 | 主な実装 |
| --- | --- |
| `find` | [find.rs](../../crates/memnive-core/src/find.rs)、[find/query.rs](../../crates/memnive-core/src/find/query.rs)、[find/cursor.rs](../../crates/memnive-core/src/find/cursor.rs) |
| `search` の候補・順位・並べ替え | [search.rs](../../crates/memnive-core/src/search.rs)、[search/candidates.rs](../../crates/memnive-core/src/search/candidates.rs)、[search/rank.rs](../../crates/memnive-core/src/search/rank.rs)、[search/rerank.rs](../../crates/memnive-core/src/search/rerank.rs)、[search/relations.rs](../../crates/memnive-core/src/search/relations.rs) |
| 検索語 Vector キャッシュ・条件・結果 | [search/query_cache.rs](../../crates/memnive-core/src/search/query_cache.rs)、[search/conditions.rs](../../crates/memnive-core/src/search/conditions.rs)、[search/hits.rs](../../crates/memnive-core/src/search/hits.rs) |
| `related` | [related.rs](../../crates/memnive-core/src/related.rs)、[related/cursor.rs](../../crates/memnive-core/src/related/cursor.rs) |
| `profiles`・`profile_history` | [profiles.rs](../../crates/memnive-core/src/profiles.rs)、[profiles/cursor.rs](../../crates/memnive-core/src/profiles/cursor.rs)、[profile_history.rs](../../crates/memnive-core/src/profile_history.rs)、[profile_history/period.rs](../../crates/memnive-core/src/profile_history/period.rs)、[profile_history/graph.rs](../../crates/memnive-core/src/profile_history/graph.rs) |
| 会話・取得・可視性 | [conversations.rs](../../crates/memnive-core/src/conversations.rs)、[llm/conversations.rs](../../crates/memnive-core/src/llm/conversations.rs)、[memory.rs](../../crates/memnive-core/src/memory.rs)、[knowledge.rs](../../crates/memnive-core/src/knowledge.rs)、[knowledge/read.rs](../../crates/memnive-core/src/knowledge/read.rs)、[knowledge/visibility.rs](../../crates/memnive-core/src/knowledge/visibility.rs) |
| 字句照合・抜粋・読取り実行 | [text/lexical.rs](../../crates/memnive-core/src/text/lexical.rs)、[db.rs](../../crates/memnive-core/src/db.rs) |
