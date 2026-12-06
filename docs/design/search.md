# 検索構造

この文書は、`core` の検索を変更する開発者向けに、読取りの操作、構成ごとに見つかる範囲、`find`・`search`・`related` の内部処理、記録時点の扱い、Vector や LLM を使わないときの挙動を説明します。

- **関連文書**: 知識の保存モデルと構築の流れは [Memoryと知識グラフのアーキテクチャ](memory-and-knowledge-graph.md)、LLM の呼出しは [知識グラフ構築時のLLM呼出し](llm-execution.md)、呼び出し側の読取り入口と `min_similarity` 設定は [Workerの責務](worker-responsibilities.md#読取りの入口) を参照してください。

## 目次

- [読取りの操作](#読取りの操作)
- [構成と検索対象](#構成と検索対象)
- [探す（`find`）](#探すfind)
- [思い出す（`search`）](#思い出すsearch)
  - [候補の集め方](#候補の集め方)
  - [並べ方](#並べ方)
  - [原文の並べ替え](#原文の並べ替え)
  - [意味の下限](#意味の下限)
  - [検索語の Vector の使い回し](#検索語の-vector-の使い回し)
  - [知識の条件](#知識の条件)
  - [結果](#結果)
- [たどる（`related`）](#たどるrelated)
- [共通プロフィールの一覧（`profiles`）](#共通プロフィールの一覧profiles)
- [共通プロフィールの履歴（`profile_history`）](#共通プロフィールの履歴profile_history)
- [記録時点](#記録時点)
- [取得と書き出し](#取得と書き出し)
- [読取りの実行](#読取りの実行)
- [VectorやLLMを使わない場合](#vectorやllmを使わない場合)
- [実装の入口](#実装の入口)

---

## 読取りの操作

`core` の読取りの操作は次のとおりです。どれも呼び出し側が読取り Scope ID を渡し、`core` は渡された Scope だけを読みます。知らない Scope ID（消している途中の Scope を含みます）は `UnknownScope` で拒みます。続きの要求では、消された Scope を `find`・`related`・`profiles` は空として扱い、`profile_history` は `None` を返します。

| 操作 | 答える問い | 返すもの |
| --- | --- | --- |
| `find` | どんな記録があり、この語はどこに出てくるか | 選んだ種類の記録を、新しい順に、抜粋付きで返します。語・期間・Source タグで絞れます。cursor で続きを辿れます |
| `search` | この話題について何が分かっているか | 字句・意味・関係の近さを合わせた近い順の上位。Scope と会話 ID の組を渡すと、その会話の原文だけを候補にします。続きのページはなく、候補の数を返します |
| `has_knowledge` | この Scope に検索できる知識があるか | 指定した Scope のどれかに、選んだ種類の知識が記録時点で 1 件でも見えれば `true` |
| `related` | この記録から関係を 1 歩たどると何があるか | 起点の記録から関係を 1 歩たどった記録を、新しい順に、漏れなく。検索語は使いません。cursor で続きを辿れます |
| `profiles` | どんな共通プロフィールがあるか | 所属している Entity の数、名前、履歴を開くための Entity。語で絞り、最後に Entity が加わった順にページで読みます |
| `profile_history` | このプロフィールのグラフはどう変わったか | 名前の版、所属した Entity、その Claim・Topic を、グラフに現れる期間付きで返します |
| `recent_conversations` | 最近どんな会話があったか | 最後の発言が新しい順に、Scope ID・会話 ID・見える原文の件数と、最初と最後の発言の属性・抜粋を返します |
| `conversation_context` | この原文の前後で何を話したか | 起点と同じ Scope・会話の前後の原文を、発言順に全文で返します |
| `get` | この原文の全文は | 1 件の Memory の全文と属性 |
| `get_knowledge` | この Claim・Topic・Entity の中身は | 指定した記録時点で見える 1 件の知識 |
| `export_memories` | Scope の原文をすべて | Memory を `row_id` の順に、すべての属性と全文で。ページごと |
| `list_conversations` | Scope にどの会話があり、抽出はどこまで済んだか | 最初の Memory の時刻順に、会話の ID・最初の入力 ID・最初と最後の時刻・件数・抽出の状態・古いかどうかをページで返します。選んだ会話は `rebuild_conversations` でまとめて作り直せます（[会話セッションの一覧](llm-execution.md#会話セッションの一覧)） |

知識だけを対象にした `search`・`find` が 0 件のときは、同じ Scope・種類と結果の `known_at` を `has_knowledge` に渡すと、検索語や絞り込み条件にかかわらず知識があるかを確かめられます。`kinds` に含まれる Memory は読み飛ばし、知識の種類か Scope のどちらかが空なら `false` です。

Topic・Entity はその時点までに公開されたものが対象です。Claim は公開済みで、同じ Scope にその時点までに保存された根拠の Memory が 1 件以上あるものが対象です。この条件を満たす Claim は、`position` が `withdrawn` でも検索できます。選んだ知識の種類ごとに最大 1 回の `EXISTS` で調べ、最初の 1 件で終えます。

- `core` は検索の要求ごとに生成 LLM を呼びません。検索語の解釈・再順位付け・回答の生成の段階はなく、生成 LLM は事前に Claim・Topic・Entity を作って検索の対象を増やすだけです。意味の近さを調べるときは、呼び出し側が `search` に `Embedder` を渡します。`core` は入力と接続先を確かめ、検索語を区切らずにそのまま 1 回送ります。通信中は読取り接続を占めず、応答の後に検索の読取りを始めます。
- `core` は読取りの結果を保存しません。続きの位置は呼び出し側が持ち回ります。`find`・`related`・`profiles`・`profile_history` の cursor は文字列、`export_memories` と `list_conversations` は位置を表す値です。`recent_conversations` と `conversation_context` は cursor を返しません。

## 構成と検索対象

`core` には Vector や LLM を「オンにする」設定はありません。呼び出し側が Vector を保存し、LLM の段階を進めた分だけ、検索の対象が増えます（Vector や LLM を使わない場合の詳細は [VectorやLLMを使わない場合](#vectorやllmを使わない場合)）。

ただし、LLM の段階を進めるなら、公開した Claim と Entity の Vector も保存する前提です。LLM の段階だけを Vector なしで進める構成は想定しません（理由は表の下の箇条書き）。

| 呼び出し側がしていること | 新しい Memory から作られるもの | `search` で見つかるもの |
| --- | --- | --- |
| `save` だけ | 原文と全文索引 | 原文の字句検索。知識の条件を付けると原文は未確認になります |
| さらに `run_vector_step` | 上記に加えて、原文の Vector | 原文の字句・意味検索 |
| さらに LLM の 3 つの段階と、公開した Claim・Entity の `run_vector_step` | 上記に加えて、Claim・Topic・Entity とその Vector（Topic にはありません）、共通プロフィールへの所属と知識の索引 | 原文と知識の字句・意味検索、関係をたどった候補、保存済みの値による条件判定 |

原文は保存した直後から字句で検索できます。Vector と知識は、呼び出し側が作って保存した後に加わります。

- **LLM の段階を進めるなら、Claim・Entity の Vector も保存する前提です。** `core` は Vector がなくてもエラーにせず、知識の公開と字句検索はできます。しかし、同一性判断（`entity`）は Vector の候補を前提にしているので、Vector がないと次のようになります。
  - **同一性判断の候補が名前の一致だけになり、表記で結果が振れます。** Entity は公開のときに自分だけの共通プロフィールを持ち、Vector がなければ候補は名前の一致（公開のときの名前と、同一性判断でプロフィールに付けた名前）だけで作られます。一致を見る前の正規化は、連続する空白を 1 つにまとめて小文字にするだけです。全角と半角（`ＡＷＳ` と `AWS`）、空白の有無（`東京タワー` と `東京 タワー`）、記号（`Tokyo-Tower` と `Tokyo Tower`）、略称や言語の違い（`AWS` と `Amazon Web Services`）は、どれも候補になりません。`contents` の段階は Scope にすでにある Entity の名前を入力に持たず、原文の表記で名前を付けるので、同じ対象でも候補ができるかどうかが会話ごとに変わります。候補のない Entity は LLM を呼ばれず、自分だけのプロフィールのまま残ります。同一性判断でプロフィールに付いた名前には後の Entity も当たるので、どの会話を先に処理したかでも結果が変わります。
  - **Vector を後から保存すると、判断がやり直しになることがあります。** 古い記録との候補の組も作られて判断されます。名前の候補だけで先に判断した Entity に Vector が新しい候補の組を足すと、その Entity はもう一度判定され、所属が後から変わることがあります。判断済みの組と同じ組は足されません（[検証と保存（`entity`）](llm-execution.md#検証と保存entity)）。
- 接続先を渡しただけで、保存済みの全件が意味検索に加わるわけではありません。Vector のない記録は意味の候補になりません。

```mermaid
flowchart TB
    M["Memory原文"] --> F["memory_fts（原文の字句索引）"]
    M --> V["memory_vector（run_vector_step）"]
    M --> L["LLMの段階<br/>plan・contents"]
    L --> K["Claim・Topic・Entity"]
    K --> KF["knowledge_fts（知識の字句索引）"]
    K --> KV["claim_vector・entity_vector"]
    K --> C["候補の組"]
    KV -->|Entity の Vector| C
    C --> J["LLMの段階<br/>entity"]
    J --> G["共通プロフィールへの所属"]
    G --> KF
    F --> FI["find"]
    KF --> FI
    F --> S["search"]
    V --> S
    KF --> S
    KV --> S
    G --> S
    M --> R["related"]
    K --> R
    G --> R
```

字句の索引は、原文の `memory_fts` と知識の `knowledge_fts` の 2 つです。知識の索引には Claim の本文、Topic の見出し、Entity の呼称と説明、共通プロフィールの名前を入れます。どちらも語の抽出（Unicode の規則（UAX #29）による語の境界、日本語の並びの IPADIC による形態素解析（助詞・助動詞・記号と非自立の動詞・形容詞を除き、活用する語は原形にします）、NFKC_Casefold による正規化（全角と半角、大文字と小文字、ギリシャ文字のシグマをそろえます）、ストップワードと 1 文字のひらがなの除外、重なりの除去）を通した語を英小文字と数字だけの符号に直して入れるため、一致はいつも語の単位です（[text/index.rs](../../crates/memnive-core/src/text/index.rs)）。`/` と `-` は UAX #29 の規則で語を分けますが、`.`・`_`・`:` は文字に挟まれると語をつなぎます。そこで、索引に入れる側でだけ、つながった語の全体に加えて部分も語にします（`src/text/words.rs` は `src`・`text`・`words.rs`・`words`・`rs`、`https://github.com/org` は `https`・`github.com`・`github`・`com`・`org`）。前後がどちらも数字の所では切りません（`3.14`・`192.168.0.1`・`v1.2` はそのままです）。検索語は全体のままなので、`words` で `words.rs` が見つかり、`words.rs` で探すと `words.rs` を含む記録だけが見つかります。検索語まで部分に分けると、`rs` や `com` のような短い部分が `search` で大量の候補を作るためです。それ以外の語の途中の文字列は見つかりません（`猫` で `子猫` は見つかりません）。文字列そのままの検索は最初の版には入れていません。Topic には Vector はありません。

Vector の近さは検索の候補を増やすだけで、Entity の同一性や主張の正しさを確定しません。Entity の同一性は共通プロフィールへの所属で表します。Claim の新旧の関係は、記録期間・適用期間・位置付けと、根拠の発言日時を見て、読む側が判断します。Claim の検索結果の `at` は根拠の Memory のうち一番新しい発言日時（なければ保存時刻）なので、あとから同じ主張に触れた発言があると新しくなります。個々の発言の日時は、根拠の Memory を `get` で読んで確かめます。

## 探す（`find`）

`find` は、語・期間・Source タグをすべて省くと、選んだ種類の見える記録を新しい順にページで返します。条件を指定すると、そのすべてに合う記録に絞ります（[find.rs](../../crates/memnive-core/src/find.rs)）。

- **語**: 語の抽出を通した語をすべて含む記録を集めます（AND）。抽出すると語が 1 つも残らないとき（ストップワードだけのときなど）は一致なしを返します。空の文字列と NUL を含む文字列は拒みます。
- **期間**: 並べる順に使う時刻（下の表）で判定します。開始を含み、終わりを含みません。開始が終わり以降の期間は拒みます。
- **Source タグ**（`source_tag`）: タグの完全一致で絞ります（下の表）。値は 1〜500 字で、NUL を含む値は拒みます。省略するとタグを問いません。
- **対象**: `FindTargets` で、原文・Claim の本文・Topic の見出し・Entity の呼称と説明を選びます。既定は原文だけで、知識で代表されているかどうかを問いません。Claim の本文に残らなかった識別子や言い回しも同じ語で見つかります。Entity は呼称と説明を合わせて照合し、語がすべて含まれていれば 1 件として返します。共通プロフィールの名前と説明は `find` の対象ではありません。
- **件数**: 1〜100 で、既定は 20 です。ページごとに変えられます。

Source タグは `find` と `search` で同じように照合します。

| 種類 | Source タグが一致する条件 |
| --- | --- |
| Memory | その Memory のタグが一致します |
| Claim | 同じ Scope で記録時点までに保存された根拠の Memory のうち、1 件以上のタグが一致します |
| Topic | 記録時点までに公開された所属 Claim のうち、1 件以上が上の条件に当たります |
| Entity | 記録時点までに公開された関連 Claim のうち、1 件以上が上の条件に当たります。その Entity が Claim の対象かどうかは問いません |

| 種類 | 並べる順に使う時刻 | 見える記録 |
| --- | --- | --- |
| 原文 | 発言日時（なければ保存時刻） | `row_id` が最初のページの時点の最大値以下 |
| Claim | 同じ Scope で記録時点までに保存された根拠の Memory のうち一番新しい発言日時（なければ保存時刻） | 記録時点までに公開されたもの |
| Topic | 公開した時刻 | 記録時点までに公開されたもの |
| Entity | 公開した時刻 | 記録時点までに公開されたもの |

並べる順は、時刻の新しい順、種類の決まった順（原文・Claim・Topic・Entity）、`row_id` の大きい順です。採点はしません。抜粋は、最初に一致した語を基準にした連続した最大 1,000 字で、語がないときは先頭からです。Entity の抜粋は、呼称と説明を改行でつないだ文から取ります。

### cursor と続きの要求

cursor は DB に保存せず、文字列にして返します（[find/cursor.rs](../../crates/memnive-core/src/find/cursor.rs)）。cursor が持つのは、渡された記録時点（省略したかどうかを含みます）、最初のページの時点の最大の `row_id`、切り詰めた後の記録時点、最後に返した結果の時刻・種類・`row_id`、復元の ID、条件のハッシュです。

`find` と `profiles` は、続きの要求でも cursor 照合の前に検索語を検証します。検索語が空か NUL を含む場合は `Invalid` を返します。

条件のハッシュは、読取り Scope ID（並びの順と重なりを問いません）・語（抽出の前の入力の文字列）・期間・Source タグ・対象・渡された記録時点から作ります。続きの要求には最初と同じ入力を渡します。記録時点は最初に渡した値（省略したなら省略、切り詰められる値を渡したなら切り詰める前の値）をそのまま渡し、結果の `known_at` に置き換えません。

| 続きの要求の状態 | 結果 |
| --- | --- |
| 渡した記録時点が最初と違う | `KnownAtMismatch` |
| 条件が最初と違う、cursor が壊れている | `InvalidCursor` |
| 最初のページの後に `restore` で復元した | `CursorExpired`。最初からやり直します |
| 最初のページの後に消された Scope がある | その Scope を空として扱い、残りの Scope の続きを返します |

並べる値は行そのもので決まり、候補から外す規則もないので、消去があっても続けられます。消した行は続きから消え、続きを辿れば一致したすべての記録に届きます。件数の打ち切りもありません。

## 思い出す（`search`）

`search` は検索語が必須です（[search.rs](../../crates/memnive-core/src/search.rs)）。空の文字列と NUL を含む文字列は拒みます。件数は 1〜100 で、既定は 20 です。

`conversations` に Scope と会話 ID の組を 1〜100 件渡すと、どれかの組に一致する原文だけを候補にします。`scope_ids` に含まれない Scope の組は一致しません。直後の発言を候補に加えるときも同じ条件を使います。会話 ID のない原文と Claim・Topic・Entity は結果に含めません。省略すると会話を問いません。

`source_tag` を指定すると、関係をたどって候補を集めた後で、Source タグが一致する記録だけを返します。種類ごとの条件は [`find` の表](#探すfind) と同じです。

- **ページングと候補数**: 続きのページはなく、近い順の上位だけを返します。候補の数（`candidates`）は条件（`include_unknown` を含みます）で外した後・件数で切る前の数をいつも返すので、返った件数と比べれば先があるかが分かります。先を見たいときは条件を絞ります。語をすべて含む記録なら `find` で、ある記録から関係を 1 歩たどった記録なら `related` で漏れなく辿れますが、意味だけで候補になった記録の続きを取る操作はありません。
- **全件採点と計測値**: 採点の前に候補を絞る上限は持たず、一致した全件を採点します。そのため結果と候補の数は正確ですが、候補の走査・採点・整列に時間がかかります。合成データ（`examples/perf.rs`）で測ると、よくある語の字句検索は Memory 8,000 件の Scope で約 0.067 秒、希少語 2 語の検索は約 0.0004 秒でした。[原文の並べ替え](#原文の並べ替え)は、一段目の上位 60 件とその次の発言だけを、本文と片の Vector を読んで採点し直します。実際の会話の DB（Memory 1,354 件、bge-m3、リリースビルド）で 16 問の合計時間の差から求めると、1 問あたりの増分は約 0.07 秒でした。実際のデータで遅いと分かったら、そのときに上限を入れます。

### 候補の集め方

候補は、直接の一致と、関係をたどった入口から集めます（[search/candidates.rs](../../crates/memnive-core/src/search/candidates.rs)）。

| 経路 | 対象 |
| --- | --- |
| 字句で直接 | 検索語のどれかを含む記録（OR）。原文は `memory_fts`、Claim の本文・Topic の見出し・Entity の呼称と説明は `knowledge_fts`。共通プロフィールの名前に一致すると、記録時点でその名前が開いていて、そのプロフィールに所属している Entity が候補になります |
| 意味で直接 | 検索語の Embedding が成功したとき、同じ接続先の Vector を持つ原文・Claim・Entity。片ごとに cosine を `(cos+1)/2` で 0〜1 に直し、記録の片のうち一番高い値を使います。下限（既定 0.78）以上が候補です |
| 関係をたどって | 検索の種類に Claim が入っているとき、直接で見つかった Topic と Entity を入口にし、所属・関係する Claim を候補に足します。Entity の入口は、記録時点で同じ共通プロフィールに所属する Entity の Claim まで広げます |

Topic と Entity は、検索の種類に入っていなくても Claim が入っていれば入口として探します。結果に出すのは `SearchScope::kinds` で選んだ種類だけです（既定は原文と Claim）。

候補からは、次のものを外します。

- **可視性・Scope 外**: 記録時点で見えない記録（原文は保存時刻が記録時点より後のもの、知識はまだ公開されていないもの）と、読取り Scope の外の記録。
- **記録時間の開始より前（`known_since`）**: `known_since` を指定すると、`(known_since, 切り詰めた後の known_at]` の間に可視になった記録（原文は `saved_at > known_since`、知識は `known_from > known_since`）だけを残します。関係をたどる入口の Topic・Entity には下限をかけず、たどった先の Claim に下限をかけます。`known_since < 0` と明示指定した `known_at` より大きい値は `Invalid` で拒み、切り詰め後の `known_at` 以上（`known_since >= known_at`）は空結果を返します。
- **知識で代表されている原文**: 記録時点で見える Claim の根拠になっている原文（`include_represented: true` で含めます）。処理の量を抑えるためです。Claim の本文に残らなかった語は `find` で探します。抽出しても Claim が 1 件もできなかった原文と、記録時点の後に抽出された原文は、原文のまま候補に残ります。
- **期間（`period`）の外**: 原文は発言日時（なければ保存時刻）、Claim は根拠の Memory（同じ Scope で、記録時点までに保存されたもの）ごとの発言日時（なければ保存時刻）の一番新しい値、Topic と Entity は公開した時刻で判定します。関係をたどる入口の Topic・Entity はこの期間で絞る前に選ぶので、期間の外の Topic から期間の中の Claim に届きます。
- **知識の条件で除外された記録**: 知識の条件で外れると確かめられた記録（[知識の条件](#知識の条件)）。

字句の一致は、本文を文（改行、`。`、直後が空白か文末の `.`）で区切り、一番多くの重みを含む文の検索語重みの割合（`0..=1`）を値にします（[text/lexical.rs](../../crates/memnive-core/src/text/lexical.rs)）。検索語が 2 語以上のとき、各語の重みは `ln((N_matched + 1) / (df(t) + 1)) + 1`（`N_matched` は字句で一致した固有の記録数、`df(t)` は検索で走査した種類全体から `Key` 単位で数えた出現記録数）です。1 語クエリの重みは常に 1 です。Entity は呼称・説明・共通プロフィールの名前を `Key` 単位で 1 文書として `df` を数え、各文から最も高い値を使います。字句で一致した候補は、似ている度合いが下限より低くても測った値を `similarity` に入れて返します（意味の順位は付きません）。

### 並べ方

通常は、次の最大 6 つの順位（既定 4 チャネルは重み 1、オプトインの時間順位 2 チャネルは重み 0.5）を RRF（k=60）で寄与の大きい順に足した値の高い順に並べます（[search/rank.rs](../../crates/memnive-core/src/search/rank.rs)）。値を持たないチャネルの順位は足しません。原文どうしの順は、この並びの後で[原文の並べ替え](#原文の並べ替え)が決め直します。

1. **字句で直接**（重み 1）: 字句の一致（IDF 重み付き被覆率）の値の高い順。同点は同じ順位（競技順位）を付けます。
2. **意味で直接**（重み 1）: 似ている度合いの高い順（下限以上だけ）。同点は同じ順位（競技順位）を付けます。
3. **関係をたどって**（重み 1）: 入口の Topic・Entity を入口どうしで 1 と 2 の RRF で並べ、各 Claim に一番よい入口の順位を割り当てます。その後、確かな候補と未確認の候補のグループごとに、残った Claim が使う入口の順で 1 から順位を振り直します。同じ入口から来た Claim は同じ順位です。原文はこの順位を持ちません。
4. **期間の重なり**（重み 1）: 適用期間（`validity: Period`）を指定したとき、適用期間が決まる Claim に対して、`Overlap` は `(重なりの長さ, 密着度 |Q∩C| / |C|)`、`Covers` は密着度で比べ、高い順にグループごとに 1 から順位を振り直します（無期限は `|C|` 無限として密着度 0、同値は同順位、境界が不明・逆順の Claim や Claim 以外は順位なし）。
5. **新しさ（`SearchRanking::recency`、重み 0.5・任意）**: 指定した軸（`RecencyAxis` の `At`・`Recorded`・`ValidFrom`・`Expiry`）で、基準時刻（`Recorded` は `known_at`、`At` は `validity: At(t)` なら `t` それ以外は `known_at`、`ValidFrom`/`Expiry` は `At(t)` なら `t`・`Period` なら `to - 1`・`None` なら `known_at`）以前の時刻からの経過が短い順にグループごとに 1 から順位を振り直します（同値は同順位）。`ValidFrom` と `Expiry` は Claim だけを対象とし、適用開始が基準時刻より後と分かる Claim と、境界が逆順の Claim には加点しません。`ValidFrom` は開始時刻が解決済みのときに順位を付けます。`Expiry` は終了が基準時刻より後か無期限なら経過 0、終了済みなら最後の有効ミリ秒からの経過を使い、終了が不明なら加点しません。
6. **時間近接（`SearchRanking::near_time`、重み 0.5・任意）**: 指定した UTC Unix ミリ秒への距離が近い順にグループごとに 1 から順位を振り直します（絞り込みは行いません、同値は同順位）。原文は `|at - target|`、Claim は適用期間と発生期間の半開区間 `[start, end)`（包含は 0、`target < start` は `start - target`、`target >= end` は `target - end + 1`、片側 `Unknown` でも外側と確定できれば計算）の小さい方を主キー、距離 0 時の発生期間への距離を副キーにします。Topic・Entity と境界が決められない記録は順位なしです。

同じグループで RRF 値が等しいときは、時刻の新しい順（原文は発言日時か保存時刻、Claim は根拠の Memory のうち一番新しい日時、Topic と Entity は公開した時刻）、種類の決まった順（原文・Claim・Topic・Entity）、`row_id` の大きい順で決めます。

確かめられない条件のある候補（未確認）は、確かな候補をすべて並べた後に置きます。順位は確かな候補と未確認の候補で別々に付けるので、未確認を含めても外しても確かな候補の順は変わりません。`include_unknown: false` で未確認の候補を外します。

### 原文の並べ替え

原文（Memory）は、どの片が検索語に合うかで並べ直します（[search/rerank.rs](../../crates/memnive-core/src/search/rerank.rs)）。会話の原文は 1 件が長く、検索語に合う箇所は一部だけのことが多いためです。並べ替えは、確かな候補と未確認の候補のグループごとに、次の順で行います。Claim・Topic・Entity の位置と順は変えません。

1. **一段目**: [並べ方](#並べ方)の RRF で、原文を含む全候補を並べます。原文が占めた位置を覚えておきます。
2. **プール**: 一段目の順で上位 60 件の原文を、採点の対象にします。
3. **片の採点**: プールの原文を、保存した Vector の片（`memory_vector` の `start_char`〜`end_char`）に分けます。検索語の Vector がないとき（`NotRequested`・`Failed`）と、その原文に同じ接続先の Vector がないときは、本文全体を 1 つの片にします。片ごとに次の値を求め、一番高い片の値を原文の値にします。
   - **意味**: 片と検索語の似ている度合い。下限より低い片も使います。Vector のない片は 0 です。
   - **BM25**: 片を 1 文書として数えます（`k1 = 1.2`、`b = 0.75`）。`idf(t) = ln(1 + (N − df(t) + 0.5) / (df(t) + 0.5))` と平均の長さは、プールの全部の片から求めます。語は索引と同じく正規化した語で、識別子（`wal_file` など）はその部分（`wal`・`file`）も語として数えます。
   - **近接**: 片に現れた検索語をすべて含む、一番短い語の並び（窓）を探します。語の位置は、止め語を除いた語だけで数えます（検索語と同じ規則です）。値は `(窓に現れた語の idf の和 / 全検索語の idf の和) × (現れた語の種類数 / 窓の語数)` です。検索語に隣り合う異なる語の組があれば、その組が片の中でも隣り合っている割合との平均にします。組は、重複を除く前の検索語の並びから作ります。
   - 意味と BM25 は、プールの片の平均 `μ` と標準偏差 `s` を使って `0.5 + (x − μ) / (6s)` に直し、0〜1 に切り詰めて尺度を揃えます。検索語を含まない片も BM25 を 0 として平均と標準偏差に入れるので、検索語を含む片が少ないほど、その片の値は高くなります。値が 1 つしかないとき、またはばらつきがないときは 0.5 です。ただし、検索語を 1 つも含まない片の BM25 と、Vector のない片の意味は、直さずに 0 のままにします。平均との差で値が付かないようにするためです。
   - 片の値は `意味 + BM25 + 0.5 × 近接 + 0.5 × 意味 × BM25` です。最後の項は、意味と字句の両方が合う片を上げます。
4. **会話の次の発言に渡す**: プールの原文ごとに、同じ Scope・同じ会話で時刻が次の原文 1 件に、`0.5 × 値 × min(1, 字数 / 80)` を足します。対象は、記録時点で見えて検索の条件に合う原文だけです。足す値が 0 のときは、次の原文を探しません。次の原文がまだ採点されていなければ、同じ方法で採点してから足します。検索語を含む質問の直後にある、検索語を含まない回答を拾うためです。
5. **原文どうしの順**: 値の高い順に `Rerank` の順位を付けます。採点しなかった原文は、一段目の順のまま後ろに付けます。時間の順位（新しさ・時間近接）を指定したときは、原文の中だけで付け直します。`Rerank`（重み 2）と時間の順位（重み 0.5）の RRF で、原文を並べます。同点は[並べ方](#並べ方)と同じ順で決めます。
6. **戻す**: 1 で原文が占めた位置に、5 の順の原文を前から入れます。入りきらない原文（4 で増えた数だけ）は、グループの最後に足します。4 で増えた原文は一段目で一致していないので、ヒットの `lexical` は 0、`similarity` は `None` です。片の採点で使った似ている度合いは返しません。

原文の値の尺度は、Claim などの RRF の値と違います。そのため 2 つを同じ RRF で比べず、原文が占める位置の中だけで入れ替えます。Claim と原文が混ざった結果でも、Claim の位置は並べ替えの前と同じです。

値は `RerankParams::DEFAULT` です。評価用の `SearchEvalOptions::rerank` で変えるか、切ることができます。`search_explain` の原文のヒットは、5 で使った `Rerank` と時間のチャネルと、その RRF の値を返します。実際の会話の DB での前後の比べ方は、[手元の DB で Memory の順位を測る](../evaluation/search-tests.md#手元の-db-で-memory-の順位を測る)を参照してください。

### 意味の下限

意味の下限（`SearchInput::min_similarity`）は要求ごとに渡します。省略すると `0.78` です。`Embedder` を省いたときも下限は有限な 0〜1 の値に限ります。値は `(cos+1)/2` で直した似ている度合いで、0.78 は cosine で約 0.56 です。

一段目の RRF は順位だけを使います。似ている度合いの値そのものを使うのは、この下限と、[原文の並べ替え](#原文の並べ替え)の片の採点です。下限で決まるのは次の 3 つです。

- Vector だけで一致した記録を候補に入れるかどうか。検索の種類に Claim が入っているときは、Vector だけで一致した Entity を関係をたどる入口にするかどうかも決まります（Entity を結果に出さない既定の検索でも同じです）。字句で一致した記録は下限より低くても候補に残ります。
- 意味の順位を付けるかどうか。
- 候補の数（`candidates`）。Vector だけで一致した記録と、その入口からだけたどれる Claim の分だけ変わります。

cosine の値の帯は Embedding のモデルによって違います。同じ値でもどのくらい近いことを表すかはモデルによって違います。0.78 は前の実装から引き継いだ値で、`core` では Embedding のモデルで測って確かめていません。下限が低すぎると Vector を持つ記録の多くが候補や入口になり関係の薄い記録が結果に混ざり、高すぎると意味の候補がほとんどなくなります。`core` は接続先の ID を解釈せず接続先ごとの下限も持たないので、モデルに合う値を決めて渡すのは呼び出し側です（[Workerの責務](worker-responsibilities.md#読取りの入口)）。

Entity の保存時に候補の組を作る下限も同じ尺度を使います。保存時の既定は `0.80`（cosine `0.60`）で、検索時の下限とは独立に指定できます。[Entity 候補の参考値と検証方法](../evaluation/entity-thresholds.md)

`find` は Vector を使わず、下限も持ちません。`find` は語をすべて含む記録を漏れなく返す操作であり、下限で切るとどの記録が入るかが Embedding のモデルで変わります。また、Vector は記録時点の対象ではなく（[記録時点](#記録時点)）、後から保存も削除もされるので、cursor で続きを辿る間に一致する記録が変わります。

### 検索語の Vector の使い回し

`SearchInput::query_vector_cache` を真にすると、`search` は検索語の Vector を `Core` のメモリに持ち、同じ接続先と同じ検索語の次の検索で使い回します。省略すると偽で、毎回 `Embedder` を呼びます。

- **一致の条件**: 接続先（ID・次元・最大の字数）と検索語の完全一致です。
- **当たったとき**: `Embedder` を呼ばず、`semantic` は `Cached` です。
- **入れるもの**: 登録済みの接続先で、応答の検査を通った Vector だけです。失敗と不正な応答は入れません。未登録の接続先では引かず、入れません。
- **上限**: 項目の大きさの合計を、`Core` 全体で 4 MiB に抑えます。項目の大きさは、Vector のバイト数、検索語の UTF-8 のバイト数、項目の固定分の和です。入れる前に、最後に使ってから一番長い項目から捨てます。1 件で上限を超える項目は入れません。
- **消える時点**: `delete_vectors` は、その接続先の項目を消します。`forget`・`delete_scope`・`clear_scope` は、確定した後にすべての項目を消します。項目は Scope を持たず、どの検索語が消した内容を指すか分からないためです。`Core::clear_query_vectors` もすべての項目を消します。`Core` を閉じると、すべて消えます。
- **消去と重なった検索**: 検索が始まった後に消去があると、その検索は得た Vector を入れません。検索そのものは成功します。
- **DB に書きません。** `last_write_at` は進みません。

偽で検索しても、入っている項目は消えません。メモリを放すには `clear_query_vectors` を呼びます。上限の 4 MiB は判断で決めた値で、同じ検索語が繰り返される割合を測って決めた値ではありません。

### 知識の条件

知識の条件（`SearchConditions`）は保存済みの値で判定します（[search/conditions.rs](../../crates/memnive-core/src/search/conditions.rs)）。どれも指定したときだけ判定します。

| 条件 | 判定 |
| --- | --- |
| 適用時点・適用期間（`validity`） | Claim の適用期間で判定します。適用時点（`At`）か、期間と比べ方（`Overlap` は重なり、`Covers` は検索期間全体を覆うこと）。期間は開始を含み、終わりを含みません |
| 発生期間（`occurred_period`） | 発生時刻の両端が解決できるときだけ判定し、範囲の全体が検索期間に入れば一致、完全に外れれば除外、一部だけ重なれば未確認。発生時刻がないか片端しか解決できなければ未確認です |
| 位置付け（`position`） | 7 つの位置付けから 1 つ。位置付けのない Claim は未確認です |
| 適用対象（`applies_to`） | その Entity と、記録時点で同じ共通プロフィールに所属する Entity のどれかが Claim の適用対象にあれば一致。適用対象がない Claim は未確認、別の Entity だけが適用対象なら除外です |
| 関係（`related_to`） | 指定した記録から、関係を 1 歩たどった先だけを結果に残します（下の表）。候補を増やすことはしません |

同じ共通プロフィールの Entity は、関係をたどる入口でも適用対象の条件でも、記録時点で開いている所属の行で決まります。プロフィール同士は統合しないので、たどるのは 1 つのプロフィールのメンバーだけです。

適用期間の判定は、解決した境界の時刻で行います。

- Claim の開始と終わりがどちらも解決でき、同時刻か逆順のときは先に未確認にします（本文は検索でき、根拠も引用できます）。
- 既知の境界で期間の外と分かれば除外します。片方の境界が不明でも、既知の境界だけで外と分かれば除外です。
- 外と分からず、不明の境界が判定に要るときは未確認です。原文が明示した無期限（`unbounded`）は不明ではありません。

複数の条件のうち 1 つでも外れれば除外し、外れたものがなく 1 つでも未確認なら未確認です。検索の期間（`period`）・適用期間・発生期間は、両端を渡して開始が終わり以降なら入力の誤りとして拒みます。

原文・Topic・Entity は、適用期間・発生期間・位置付け・適用対象のどれかを指定すると未確認になります（これらの値は Claim だけが持つためです）。

| `related_to` の起点 | 1 歩先 |
| --- | --- |
| 原文 | その原文を根拠に持つ Claim |
| Claim | 根拠の原文、所属する Topic、関係する Entity |
| Topic | 所属する Claim、所属する Claim を共有する Entity |
| Entity | 関係する Claim、関係する Claim を共有する Topic、同じ共通プロフィールに所属する Entity |

1 歩先は、起点と同じ Scope で、記録時点で見える記録だけです。共通プロフィールの所属は記録時点で開いているもの、Topic と Entity を結ぶ Claim は公開済みのものだけを使います。`related_to` は直接の 1 歩だけを使い、Entity の 1 歩先には同じ共通プロフィールのほかのメンバーが全部入ります。`related_to` は結果を絞るだけなので、Claim を起点に根拠の原文を返すには、その原文が検索語に一致し `include_represented: true` で候補に残る必要があります。検索語なしで 1 歩先をすべて読むには `related` を使います（[たどる（`related`）](#たどるrelated)）。

`related_to` と `applies_to` に、記録時点で見えない記録や読取り Scope の外の記録を渡すと結果は空です。

### 結果

結果（`SearchOutput`）は、ヒットの一覧・候補の数・使った記録時点（`known_at`）・検索語の Embedding の結果（`semantic`）を持ちます。ヒット（`SearchHit`）は、Scope ID・同点の順に使った時刻・記録・字句の一致の値（IDF 重み付き被覆率）・似ている度合い（測ったときだけ）・未確認の印を持ちます。

| 種類 | 記録の中身 |
| --- | --- |
| 原文 | 属性（入力 ID・会話 ID・話者・発言日時・保存時刻とタイムゾーン・Source タグ）と抜粋。抜粋は最大 1,000 字です。基準は、[原文の並べ替え](#原文の並べ替え)で値の一番高い片の窓（検索語がなければ片の先頭）です。並べ替えで採点しなかった原文は、字句の一致箇所、なければ一番似ている片の先頭を基準にします |
| Claim | 本文・位置付け・適用期間・発生時刻・根拠の区間（記録時点で見える原文だけ）・公開した時刻と、所属する Topic、関係する Entity の呼称 |
| Topic | 見出し・分類・記録時点で見える所属 Claim の ID（Claim の行番号順）・公開した時刻。本文は `get_knowledge` で読みます |
| Entity | 呼称・説明・公開した時刻と、記録時点の共通プロフィール（名前・作った Entity の説明・メンバー） |

抜粋は、本文と、開始と終わりの位置、本文全体の字数、前と後ろを省いたかどうかを持ちます。位置は Unicode のスカラー値で数えます。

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

## たどる（`related`）

`related` は、検索語を使わずに、1 つの記録から関係を 1 歩たどった記録をすべて一覧します（[related.rs](../../crates/memnive-core/src/related.rs)）。Entity から関係する Topic を続きまで読むときや、関係だけで記録をたどるときに使います。

- **入力**: Scope ID、起点（`SearchRef`。原文・Claim・Topic・Entity の ID）、返す種類（`kinds`）、記録時点（`known_at`）、件数、cursor を渡します。Scope は 1 つです。1 歩先はいつも起点と同じ Scope にあるためです。
- **返す種類**: 省くとすべての種類です。順と重なりは問いません。空の一覧は拒みます。
- **件数**: 1〜100 で、既定は 20 です。ページごとに変えられます。
- **1 歩先**: [知識の条件](#知識の条件)の `related_to` の表と同じで、`search` の `related_to` と同じ SQL（[search/relations.rs](../../crates/memnive-core/src/search/relations.rs) の `neighbors_sql`）で求めます。起点と同じ Scope で、記録時点で見える記録だけです。共通プロフィールの所属は記録時点で開いているもの、Topic と Entity を結ぶ Claim は公開済みのものだけを使います。Entity の 1 歩先には、同じ共通プロフィールのほかのメンバーが全部入り、起点自身は入りません。
- **使わないもの**: 検索語・Vector・知識の条件・順位は使いません。`search` と違い、知識で代表されている原文も返します。
- **起点が見えないとき**: ほかの Scope の記録・存在しない記録・記録時点で見えない記録を起点にすると、空のページを返します（`get_knowledge` が `None` を返すのと同じ扱いです）。知らない Scope ID は `UnknownScope` で拒みます。

ヒットは `find` と同じ `FindHit`（Scope ID・並べる順に使う時刻・記録・抜粋）です。抜粋は先頭からの連続した最大 1,000 字で、原文は本文、Claim は本文、Topic は見出し、Entity は呼称と説明を改行でつないだ文から取ります。並べる順も `find` と同じで、時刻の新しい順、種類の決まった順（原文・Claim・Topic・Entity）、`row_id` の大きい順です。時刻は [探す（`find`）](#探すfind)の表の「並べる順に使う時刻」です。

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

cursor の扱いは `find` にそろえています（[related/cursor.rs](../../crates/memnive-core/src/related/cursor.rs)）。cursor は DB に保存せず文字列にして返します。cursor が持つのは、渡された記録時点（省略したかどうかを含みます）、切り詰めた後の記録時点、最後に返した結果の時刻・種類・`row_id`、復元の ID、条件のハッシュです。

条件のハッシュは、Scope ID・起点・返す種類（集合として扱い、省いたときとすべての種類を並べたときは同じです）・渡された記録時点から作ります。続きの要求には最初と同じ入力を渡します。記録時点は最初に渡した値をそのまま渡し、結果の `known_at` に置き換えません。

| 続きの要求の状態 | 結果 |
| --- | --- |
| 渡した記録時点が最初と違う | `KnownAtMismatch` |
| 条件が最初と違う、cursor が壊れている、`find` の cursor を渡した | `InvalidCursor` |
| 最初のページの後に `restore` で復元した | `CursorExpired`。最初からやり直します |
| 最初のページの後に Scope が消された、起点が忘却や作り直しで消された | 空のページ |

続きを辿れば、最初のページの記録時点で見えた 1 歩先のすべてに届き、同じ記録を 2 度返しません。

- 固定した記録時点以下の時刻で、後から公開・所属が記録されることはありません（[記録時点](#記録時点)の単調性）。
- 根拠・Topic の所属・Entity と Claim の関係の行は、Claim・Topic・Entity を作るときに一緒に書き、後から足しません。
- 消した行は続きから消えるだけで、続きの位置は行そのもので決まるので、消去があっても続けられます。

### `related` の計測値

各ページで、種類ごとに 1 歩先を SQL の中で全件並べ、件数より 1 件多く取ります。続きの位置より前の行も毎回並べ直すので、全ページを読む時間は 1 歩先の数の 2 乗で増えます。1 歩先が多いのは、大きな共通プロフィールに所属する Entity です（同じ相手が会話ごとに Entity になり、1 つのプロフィールに集まるとき）。合成データで、1 つのプロフィールに集めた Entity を起点に測りました（`examples/perf.rs`、40,000 件の Memory での実行）。

| プロフィールの Entity の数 | 1 ページ目（100 件） | 最後のページ（100 件） | 全ページ（100 件ずつ） | 全ページ（既定の 20 件ずつ） |
| --- | --- | --- | --- | --- |
| 4,000 | 約 2 ミリ秒 | 約 1.5 ミリ秒 | 約 0.08 秒（41 ページ） | 約 0.36 秒（201 ページ） |
| 20,000 | 約 11 ミリ秒 | 約 8 ミリ秒 | 約 2.1 秒（201 ページ） | 約 9.9 秒（1,001 ページ） |

- 1 ページの時間は 1 歩先の数に比例し、20,000 でも約 11 ミリ秒です。
- 返す種類に Entity を入れなければ、プロフィールのメンバーは並べません。同じ Entity から Topic だけを読む 1 ページは約 0.01 ミリ秒です。
- 合成データの中の 1 件の原文・Claim・Entity からの 1 ページは、約 0.02〜0.04 ミリ秒です。

全ページを読む時間が実際のデータで問題になったら、そのときに、続きの位置から索引で読み始められる並べ方（種類と `row_id` の順など）に変えます。

## 共通プロフィールの一覧（`profiles`）

指定した Scope 内で、記録時点に所属があるプロフィールを 1 件ずつ返します。`words` を渡すと、1 つの Entity の呼称・説明か、その時点のプロフィール名に、すべての語が含まれるものに絞ります。語の抽出と一致は `find` と共通です。空文字列・NUL は `Invalid`、抽出後に語が残らない場合は空のページです。

各ヒットは、その時点のメンバー数と名前（忘却で消えていれば `None`）、履歴を開くための Entity を持ちます。並びはメンバー全体の最新の所属開始時刻、次にその Entity の行番号の降順です。一致したメンバーがあれば、その中で同じ順の先頭を返します。名前だけの一致と語の省略では、並びを決めた Entity を返します。一覧から履歴を開くときは、ヒットの Scope・Entity と、一覧の結果の `known_at` を渡します。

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

## 共通プロフィールの履歴（`profile_history`）

指定した Entity が記録時点で所属するプロフィールの履歴です。Entity がその Scope と時点で見えなければ `None` です。読み取れるのはその時点までに始まった期間で、それより後の終了は `known_to: None` で返します。`present` の各期間は開始を含み、終わりを含みません。重なる期間と隣り合う期間はまとめ、空の期間を除きます。

| 記録 | ページに含める範囲と期間 |
| --- | --- |
| 名前 | 忘却で消えた版を除く全版の `period` を、毎ページに古い順で返します |
| Entity | 過去に退出した Entity を含みます。`present` は中心のプロフィールへの所属期間です。最後に加わった時刻、次に行番号の降順です |
| Claim | ページ内の関連 Entity の所属期間を合わせ、Claim 公開前を除きます。本文・根拠・時間境界は `get_knowledge` と共通です。`others` は記録時点で別のプロフィールにいる関連 Entity と、その時点のプロフィール名です |
| Topic | ページの所属 Claim の期間から Topic 公開前を除いて合わせます。重なりが残る Claim の ID を返します |

両操作の `limit` は 1〜100、既定は 20 です。履歴の単位は Entity で、次の Entity を含めると異なる Claim が 2,000 件を超えるときは手前で切ります。先頭の Entity は単独で上限を超えても関連 Claim をすべて返します。ページを合わせるときは、Claim と Topic をそれぞれ ID でまとめ、期間の和と Topic の Claim ID の集合を取ります。

続きには最初と同じ条件と元の `known_at`（省略を含む）を渡します。`limit` は変えられます。記録時点の指定が違えば `KnownAtMismatch`、別の条件・別の操作・壊れた cursor は `InvalidCursor`、復元後は `CursorExpired` です。忘却で一覧の並びを決めた Entity が消えると同じプロフィールが再度現れます。名前だけで一致していたものは、その版が消えると続きから外れます。履歴では起点が消えると `None` です。ページ間で削除があり、グラフ全体を同じ状態で揃えたい場合は先頭から読み直します。

### プロフィールの計測値

`cargo run --release --features testing --example perf -- profile-reads` の合成データで測りました。単独ページは 5 回の中央値、全ページは先頭から最後まで 1 回読んだ合計です。DB の作成時間は除きます。

| 一覧のプロフィール数（各 1 Entity） | 語なし・20 件 | 全件に一致する 1 語・20 件 |
| ---: | ---: | ---: |
| 4,000 | 11.38 ms | 15.02 ms |
| 40,000 | 134.03 ms | 170.72 ms |

| 履歴の Entity 数 | ページ件数 | 先頭 | 最後 | 全ページ |
| ---: | ---: | ---: | ---: | ---: |
| 4,000 | 20 | 3.79 ms | 3.02 ms | 683 ms |
| 4,000 | 100 | 4.23 ms | 3.27 ms | 153 ms |
| 20,000 | 20 | 20.12 ms | 15.91 ms | 18.34 秒 |
| 20,000 | 100 | 21.29 ms | 16.34 ms | 3.75 秒 |

履歴の表は全員が 1 Claim と 1 Topic を共有する場合です。各ページで対象プロフィールへの所属を再集計するため、全件を読む時間はページ件数で変わります。別の 4,000 Entity のプロフィールで、直近の 20 Entity が各 5 回退出して戻り、名前が 21 版ある場合、先頭 20 Entity と異なる 200 Claim を読む時間は 3.23 ms でした。

## 記録時点

記録時点（`known_at`）は、どの記録が見えるかを決める軸です。原文の発言日時、記録時点、内容の適用期間は別の軸です。

- **既定と切り詰め**: 省略すると、DB に持つ最後の記録の時刻（`core_state` の `last_write_at`）にします。それより後の時刻を渡しても最後の記録の時刻に切り詰めます。負の値は拒みます。`find`・`search`・`related`・`profiles`・`profile_history`・`recent_conversations`・`conversation_context` は切り詰めた後の値を結果に付けて返します。
- **知識の可視性**: 記録時点までに公開された Claim・Topic・Entity と、記録時点で開いている共通プロフィールの所属・名前（`known_from` が記録時点以前で、`known_to` がないか記録時点より後のもの）が見えます（[knowledge/visibility.rs](../../crates/memnive-core/src/knowledge/visibility.rs)）。
- **原文の可視性**: `search`・`related`・`recent_conversations`・`conversation_context` は原文も保存時刻が記録時点以前のものだけを見ます。`find` は原文を最初のページの時点の最大の `row_id` で決めます。
- **記録時間の開始（`known_since`）**: `search` は `known_since` を渡すと `(known_since, 切り詰めた後の known_at]` に新たに可視になった記録だけに結果を絞ります。負の値と明示指定された `known_at` より大きい値は拒み、切り詰め後の `known_at` 以上のときは空結果を返します。
- **単調性**: 記録の時刻を付ける書込み（保存・公開・判断・失効など）は、最後の記録の時刻を同じトランザクションで進め、システムの時計が戻ってもその 1 ミリ秒後以降の時刻で書きます。Scope の名前や別名の更新のように時刻を付けない書込みは進めません。そのため、固定した記録時点以下の時刻で後から公開や失効が記録されることはありません。
- **削除と Vector**: 忘却と作り直しで消した記録は、過去の記録時点でも戻りません。Vector は記録時点の対象にしないため、後から Vector が届くと同じ記録時点でも意味の順位は変わります。

## 取得と書き出し

`recent_conversations` と `conversation_context` は、記録時点までに保存した原文を使います。会話は Scope ID と会話 ID の組で区別します。会話内では発言日時（なければ保存時刻）の古い順、同じ時刻では `row_id` の小さい順に並べます。

- `recent_conversations` は会話 ID のある原文を数えます。最後の発言の時刻が同じ会話は、その発言の `row_id` の大きい順です。件数は 1〜100 で、既定は 10 です。両端の抜粋は先頭から最大 150 字です（`find`・`search` の抜粋は最大 1,000 字です）。
- `conversation_context` は Scope ID と入力 ID で起点を選び、前後をそれぞれ 0〜50 件返します。`anchor` は結果の中の起点の位置（0 始まり）です。`more_before` と `more_after` は、その側にまだ見える発言があるかを表します。会話 ID がない原文は起点だけを返し、起点が指定した Scope・記録時点で見えなければ `None` を返します。

| 操作 | 動き |
| --- | --- |
| `get` | Scope ID と入力 ID の両方が一致する行の全文と属性を返します。別の Scope の行と存在しない行は同じ `None` です。本文が大きくても全文を返します |
| `get_knowledge` | Scope ID・種類・ID・記録時点を渡し、その時点で見える 1 件を返します。別の Scope の記録・存在しない記録・その時点で見えない記録は同じ `None` です（[knowledge.rs](../../crates/memnive-core/src/knowledge.rs)） |
| `export_memories` | Scope の Memory を `row_id` の順に、すべての属性（会話 ID を含みます）と全文で返します。件数は 1〜100 で続きの位置を返します。続きの位置は前のページの最後の `row_id` だけなので、`find` の cursor と違って範囲を固定せず、後から保存された Memory も続きのページに入ります。Claim・Topic・Entity・Vector は返しません |

`get_knowledge` が返す中身は次のとおりです。

| 種類 | 中身 |
| --- | --- |
| Claim | 本文・位置付け・適用期間・発生時刻・根拠の区間（引用の順）・公開した時刻 |
| Topic | 見出し・分類・公開した時刻と、記録時点で見える所属 Claim（ID と本文の組）を抽出順（Claim の行番号順）で返します。所属 Claim の本文をつないだものが Topic の本文です |
| Entity | 呼称・説明・公開した時刻と、記録時点で見える関係する Claim（ID と適用対象の印の組、Claim の行番号順）・記録時点の共通プロフィール |

Claim の時刻境界の `basis` は、返した根拠の配列で基準の Memory が何番目かを 0 始まりで示します。記録時点でその Memory が見えない場合、その境界は `Unknown` です。`search` の時間条件・順位付けと `profile_history` も同じ境界を使います。

## 読取りの実行

`core` は読取り専用の接続 2 本で読取りを並行に実行し、読取りの 1 回の試行を 1 つの読取りトランザクション（WAL のスナップショット）の中で行います（[db.rs](../../crates/memnive-core/src/db.rs)）。書込みは別の書込み用の接続 1 本で 1 つずつ実行します。

- **取消し**: どの操作も取消しの旗を受け取ります。`core` は候補を回す途中と SQLite の処理の一定の手数ごとに旗を確かめ、立っていれば `Cancelled` を返します。
- **削除の後の読み直し**: 記録を消す書込みは、`COMMIT` の前と後で削除の回数を進めます。
  - 読取りは、試行が成功した後に回数が試行の前と違えば、削除の後の状態で読み直します（確認のときに削除の `COMMIT` が進行中でも読み直します）。読取り自体のエラーは読み直さずにそのまま返します。
  - 専用のスレッドが名前のない Scope の中身を消す書込みは、どの操作からも読めない記録なので読み直しを起こしません。
  - 対象は `find`・`search`・`has_knowledge`・`related`・`profiles`・`profile_history`・`recent_conversations`・`conversation_context`・`get`・`get_knowledge`・`export_memories` と、Vector の不足の一覧や LLM の入力を返す操作です。
  - 確認より前に確定した削除は必ず反映され、確認の直後に確定した削除はその読取りには反映されません。返し終えた結果を持ち越さないのは呼び出し側の役目です。
- **消している途中の Scope**: `delete_scope` と `clear_scope` の中身は専用のスレッドが後から消しますが、名前のない Scope の記録はどの操作からも読めません。

## VectorやLLMを使わない場合

`core` は Vector と LLM を使うかどうかの設定を持ちません。呼び出し側が渡すものと保存したものだけで動きます。

LLM の段階を Vector なしで進める構成は想定しません。LLM の段階を進めるなら、公開した Claim・Entity の Vector も保存します（[構成と検索対象](#構成と検索対象)）。

| 条件 | `search` の挙動 |
| --- | --- |
| `Embedder` を省いた、または検索語が空白だけ | Embedding を呼ばず、`semantic` は `NotRequested` です。空文字列は入力の誤りです |
| 渡した接続先が登録されていない（Vector の保存も失敗の印もない） | 検索語を送り、成功すれば `Used` です。検索では接続先を登録しません。同じ接続先の保存済み Vector がなければ意味の候補は空です |
| `query_vector_cache` が真で、同じ接続先と検索語の Vector がメモリにある | Embedding を呼ばず、`semantic` は `Cached` です（[検索語の Vector の使い回し](#検索語の-vector-の使い回し)） |
| 渡した接続先の次元か最大の字数が登録と違う | Embedding を呼ぶ前に `VectorTargetMismatch` で拒みます。失敗の印だけでも接続先は登録されるので、Vector を 1 度も保存していなくても拒みます |
| 下限が不正、または使う接続先の次元か最大の字数が 0 | Embedding を呼ぶ前に `Invalid` で拒みます |
| Embedding が失敗した | `Failed(error)` と字句の一致をもとにした結果を返します。応答が 1 本でない、次元が違う、有限でない値を含む、ノルムが 0 のときの理由は `InvalidResponse` です |
| Embedding が取消しを返した、または通信中に取消しの旗が立った | 検索全体を `Cancelled` で打ち切ります |
| LLM の段階を進めない | 新しい原文から知識は増えません。保存済みの Claim・Topic・Entity はそのまま検索できます |

`related` は Vector を使いません。LLM の段階を進めていなければ知識がないので、原文を起点にした 1 歩先は空です。

`profiles` と `profile_history` は保存済みの所属と名前を読み、Vector や LLM を呼びません。同一性判断を進めていないときは、公開済みの Entity ごとに単独のプロフィールが返ります。

`NotRequested` と `Failed` のときも、字句で見つけた記録から関係をたどります。`Used` は検索語の Vector を作れたことを表します。`Cached` は前の検索の Vector を使い回したことを表します。下限を満たす記録が 0 件でも `Used` か `Cached` です。

## 実装の入口

| 確認したい箇所 | 主な実装 |
| --- | --- |
| `find` | [find.rs](../../crates/memnive-core/src/find.rs)、[find/query.rs](../../crates/memnive-core/src/find/query.rs)、[find/cursor.rs](../../crates/memnive-core/src/find/cursor.rs) |
| `search` の候補と順位 | [search.rs](../../crates/memnive-core/src/search.rs)、[search/candidates.rs](../../crates/memnive-core/src/search/candidates.rs)、[search/rank.rs](../../crates/memnive-core/src/search/rank.rs)、[search/rerank.rs](../../crates/memnive-core/src/search/rerank.rs)、[search/relations.rs](../../crates/memnive-core/src/search/relations.rs) |
| 検索語の Vector の使い回し | [search/query_cache.rs](../../crates/memnive-core/src/search/query_cache.rs)。引くのと入れるのは [search.rs](../../crates/memnive-core/src/search.rs) の `embed_query` |
| `search` の条件と結果 | [search/conditions.rs](../../crates/memnive-core/src/search/conditions.rs)、[search/hits.rs](../../crates/memnive-core/src/search/hits.rs) |
| `related` | [related.rs](../../crates/memnive-core/src/related.rs)、[related/cursor.rs](../../crates/memnive-core/src/related/cursor.rs)。1 歩先の SQL は `related_to` と共通の [search/relations.rs](../../crates/memnive-core/src/search/relations.rs) |
| 語の抽出・索引・照合・抜粋 | [text/words.rs](../../crates/memnive-core/src/text/words.rs)、[text/index.rs](../../crates/memnive-core/src/text/index.rs)、[text/lexical.rs](../../crates/memnive-core/src/text/lexical.rs) |
| 会話の一覧と前後の発言 | [conversations.rs](../../crates/memnive-core/src/conversations.rs) |
| 取得と書き出し | [memory.rs](../../crates/memnive-core/src/memory.rs)、[knowledge.rs](../../crates/memnive-core/src/knowledge.rs)、[knowledge/read.rs](../../crates/memnive-core/src/knowledge/read.rs)、[knowledge/visibility.rs](../../crates/memnive-core/src/knowledge/visibility.rs) |
| `profiles` | [profiles.rs](../../crates/memnive-core/src/profiles.rs)。一覧と履歴の cursor は [profiles/cursor.rs](../../crates/memnive-core/src/profiles/cursor.rs) |
| `profile_history` | [profile_history.rs](../../crates/memnive-core/src/profile_history.rs)、[期間の計算](../../crates/memnive-core/src/profile_history/period.rs)、[関連する記録](../../crates/memnive-core/src/profile_history/graph.rs) |
| 読取りの実行と記録時点 | [db.rs](../../crates/memnive-core/src/db.rs) |
