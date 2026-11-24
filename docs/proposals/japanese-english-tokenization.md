# 日本語と英語の字句索引（形態素解析と語幹化）の検討

- **作成日**: 2026-11-24
- **ステータス**: 一部実装（日本語を IPADIC で区切り、FTS5 は `unicode61` のまま。英語の語幹化は入れていません）
- **関連文書**:
  - [DBの設計の字句索引](../design/database.md#字句索引)
  - [検索構造](../design/search.md)
  - [サーバークライアント型時系列知識グラフへの拡張設計](client-server-temporal-knowledge-graph.md)（PostgreSQL へ同じ語を入れる前提）

## 目次

- [1. 目的と今の仕組み](#1-目的と今の仕組み)
- [2. 今の取りこぼし](#2-今の取りこぼし)
- [3. FTS5 の `porter unicode61` の実測](#3-fts5-の-porter-unicode61-の実測)
- [4. 形態素解析器の実測](#4-形態素解析器の実測)
- [5. 推奨する構成](#5-推奨する構成)
- [6. 残っている確認事項](#6-残っている確認事項)

> [!NOTE]
> 決めた構成: 日本語の並びを IPADIC（`Decompose`）で区切り、助詞・助動詞・記号を除いて原形にします。FTS5 は `unicode61` のまま使い、`porter` は使いません。英語は今の ICU の語のままで、語幹化は入れていません。辞書は品詞と、表層形と違う原形だけに縮め（区切りに使うデータはそのまま）、ICU と同じく版とハッシュを固定して [`memnive-ipadic`](../../crates/memnive-ipadic) に同梱し、ビルドにネットワークは要りません。組み込む量は 47.5MB から 15.5MB になりました。下の 1〜4 は検討したときの記録です。

---

## 1. 目的と今の仕組み

日本語と英語の両方で、字句検索（`find` と `search` の字句の候補）が語の変化や表記の違いに強くなるようにします。検討の出発点は「日本語を形態素解析で区切り、`porter unicode61` で索引する」案です。

今の仕組みは次のとおりです（[text/words.rs](../../crates/memnive-core/src/text/words.rs)、[text/index.rs](../../crates/memnive-core/src/text/index.rs)）。

1. ICU 78.3 の語の区切り（日本語は ICU の辞書 `cjdict`）。
2. 語ごとに NFKC_Casefold（全角と半角、大文字と小文字をそろえる）。
3. ストップワードと 1 文字のひらがなを除き、重なりを除く。
4. 語を英小文字と数字だけの符号に直し、`unicode61` の FTS5 表に入れる。`unicode61` は空白で区切るだけの役です。

同じ `words()` を索引・検索式・Rust 側の照合（[text/lexical.rs](../../crates/memnive-core/src/text/lexical.rs) の `lex` と `best_lexical_match`）が使うので、3 つはいつも同じ規則になります。

## 2. 今の取りこぼし

ICU の区切りで、助詞などを除いて残る語です（試作で確認）。

| 文 | ICU の語 | 起きること |
| --- | --- | --- |
| 東京タワーに行った | 東京タワー / 行 | `東京` で見つからない |
| 子猫が好き | 子猫 / 好き | `猫` で見つからない |
| 食べた / 食べる / 食べました | 食・べた / 食べる / 食 | 活用が違うと見つからない |
| スシ | ス / シ | 1 文字ずつに分かれ、`search`（OR）でほぼどの文にも当たる |
| 打合せ / 打ち合わせ | 打合せ / 打ち合わせ | 表記ゆれが別の語になる |
| running / runs | running / runs | 英語の活用が別の語になる |

## 3. FTS5 の `porter unicode61` の実測

同梱の SQLite 3.54.1 で、`fts5vocab` を使って保存した語を見ました。

| 入力 | `unicode61` | `porter unicode61` |
| --- | --- | --- |
| running runs ran runner | running / runs / ran / runner | run / run / ran / runner |
| organization organize organ organic | （そのまま） | organ / organ / organ / organ |
| university universe universal | （そのまま） | univers / univers / univers |
| news new | news / new | new / new |
| generalization general generate generous | （そのまま） | gener ×4 |
| can't v1.2 café e-mail foo_bar | can / t / v1 / 2 / cafe / e / mail / foo / bar | 同じ |
| 東京 タワー に 行っ た（区切り済み） | そのまま | そのまま |
| 東京タワーに行った（区切りなし） | 1 語 | 1 語 |

わかったことは次の 4 つです。

- **英語の活用はまとまりますが、まとめすぎもあります。** `organ` と `organization`、`news` と `new` が同じ語になります。
- **FTS5 の中だけで語幹化すると、Rust 側の照合とずれます。** `search` は、FTS5 が返した行を `best_lexical_match` が `words()` で照合できたときだけ候補にします（[search/candidates.rs](../../crates/memnive-core/src/search/candidates.rs) の `collect_candidates`）。FTS5 が `runs` で `running` の行を返しても、Rust 側では一致しないため候補から黙って落ちます。`find` では抜粋が本文の先頭に戻ります。
- **`unicode61` に生の語を渡すと、今の「語の完全一致」が崩れます。** `can't`・`v1.2`・`e-mail` を記号で分け、`café` からアクセントを落とします（`remove_diacritics 0` で止められるのはアクセントだけです）。
- **今の符号に `porter` をかけると、`z` を含む英単語の語幹化が崩れます。** `z` は `z7az` に直すので、たとえば `sizes` の符号 `siz7azes` は `siz7az` になります。日本語の符号はいつも `z` で終わるため変わりません。

PostgreSQL へ同じ語を入れる案（[関連文書](client-server-temporal-knowledge-graph.md)）では、FTS5 の `porter` と同じ語幹化を PostgreSQL 側で再現する必要も出ます。

Rust で語幹化する場合の候補として、`rust-stemmers` 1.2.0 の Snowball 英語（Porter2）も比べました。

| 入力 | Porter2 |
| --- | --- |
| organization organize organ organic | organ ×4 |
| university universe universal | univers ×3 |
| news new | news / new |
| generalization general generate generous | general / general / generat / generous |
| searching searched searches search | search ×4 |
| iphone iphones iphone15 | iphon / iphon / iphone15 |

Porter2 は `porter` より少しましですが、`organ` と `university` のまとめすぎは残ります。

## 4. 形態素解析器の実測

Lindera 7.0.0（MIT）で、組込み辞書を 3 つ試しました。表は、助詞・助動詞・記号を除いた語と、索引に入れる形（IPADIC は原形、UniDic は語彙素、SudachiDict は正規化形）です。分け方は既定のモードです。

| 文 | IPADIC | UniDic | SudachiDict |
| --- | --- | --- | --- |
| 東京タワーに行った | 東京 / タワー / 行く | トウキョウ / タワー-tower / 行く | 東京タワー / 行く |
| 子猫が好き | 子猫 / 好き | 子猫 / 好き | 子猫 / 好き |
| 食べた・食べました・食べない | 食べる | 食べる | 食べる |
| スシ | スシ | 寿司 | 寿司 |
| 打合せ | 打合せ | 打ち合わせ | 打ち合わせ |
| 子ども / こども | 子ども / こども | 子供 / 子供 | 子供 / 子供 |
| シュミレーション | シュミレーション | シミュレーション-simulation | シミュレーション |
| 全文検索エンジン | 全文 / 検索 / エンジン | 全文 / 検索 / エンジン-engine | 全文検索エンジン |
| 東京都に住む | 東京 / 都 / 住む | トウキョウ / 都 / 住む | 東京都 / 住む |
| 15時 | 15 / 時 | 一 / 五 / 時 | 1 / 5 / 時 |
| iPhone15 | iPhone / 15 | iPhone / 一 / 五 | iPhone / 1 / 5 |
| ﾃﾞｰﾀﾍﾞｰｽ（半角） | ﾃﾞｰﾀﾍﾞｰｽ（未知語） | 同じ | 同じ |

長い単位をさらに分けるモード（`Mode::Decompose`）にすると、IPADIC と SudachiDict のどちらも `関西国際空港` を `関西 / 国際 / 空港` に、`情報処理技術者試験` を `情報 / 処理 / 技術 / 者 / 試験` に分けます。ただ、SudachiDict は `東京タワー` と `検索エンジン` を 1 語のままにします。

大きさと速さは次のとおりです（release ビルド。比べる基準として、memnive-core を使う example の `hot_entity` は 11.6MB です）。

| 辞書 | 配布の zip | 組み込んだバイナリ | 約 30 万バイトの解析 |
| --- | --- | --- | --- |
| ICU（今） | 4.3MB（ソースとデータ） | 11.6MB（memnive-core 全体） | 22ms（区切り） |
| IPADIC | 10.5MB | 49MB | 21ms |
| UniDic | 46MB | 201MB | 37ms |
| SudachiDict | 131MB | 594MB | 48ms |

わかったことは次の 5 つです。

- **どの辞書でも、活用と未知のカタカナ語は解けます。** `食べた` は原形の `食べる` に、`スシ` は 1 語になります。
- **表記ゆれをそろえるのは UniDic と SudachiDict です。** ただし UniDic の語彙素は `トウキョウ` や `タワー-tower` の形なので、そのまま索引の語には使えません。
- **Lindera の SudachiDict は検索には単位が長く、数字を 1 桁ずつに分けます。** 本家の Sudachi が持つ A 単位の分割と数字をつなぐ処理がないためと思われます。本家の sudachi.rs は試していません。
- **`子猫` と `猫` はどの辞書でも別の語です。** 語の途中の一致には、形態素解析とは別の手段（文字の n-gram）が要ります。
- **半角カナと全角英字は、解析の前に NFKC にそろえる必要があります。**

Lindera は辞書をビルドの途中でダウンロードします。その HTTP クライアント（rustls の組込みの証明書）はこの環境のプロキシの CA を読まないため、curl で取ってハッシュを確かめ、手元のミラーから渡してビルドしました。取り込むときは、ICU と同じように版とハッシュを固定して同梱するのがよさそうです。

## 5. 推奨する構成

**FTS5 の `porter` は使わず、日本語の基本形も英語の語幹も Rust の `words()` の中で作ります。** FTS5 の表は今の `unicode61`（空白で区切るだけ）のままにします。索引・検索式・Rust 側の照合が同じ語を使い続けられ、PostgreSQL にも同じ語をそのまま入れられます。

1. **区切り**: 今の ICU の語のうち、漢字・ひらがな・カタカナだけからなる語が続く範囲を 1 つの日本語の並びとしてまとめます。それ以外の語は今の ICU の語のままです。
2. **日本語の並び**: NFKC_Casefold にそろえ、IPADIC の `Decompose` で解析します。助詞・助動詞・記号を除き、原形があれば原形を、なければ表層形を語にします。今のひらがなのストップワードは品詞で除く形に置き換えます。
3. **英語の語**: 今の NFKC_Casefold の後、英字だけの語を Porter2 で語幹にします。英語のストップワードは語幹にする前に除きます。
4. **位置**: 抜粋は原文の位置を使います。NFKC で長さが変わる半角カナのために、正規化の前後の位置の対応を ICU の `Edits` で持ちます。索引と照合はどちらも文（`passages`）ごとに解析し、前後の文で区切りが変わらないようにします。
5. **規則の版**: 辞書と語幹化の規則の版を DB に記録します。版が違う DB は、保存している原文と知識の文から字句索引を作り直します。

IPADIC を勧める理由は、検索に向く短い単位に分け、数字を分けず、いちばん小さいためです（バイナリが約 45MB 増えます）。表記ゆれはそろわないので、必要なら本家の Sudachi（A 単位と正規化形）を別に試します。

## 6. 残っている確認事項

2026-11-24 に次のように決めました。

- **決めて入れたもの**: 辞書を品詞・非自立かどうか・表層形と違う原形だけに縮めて同梱する（組み込む量は 47.5MB から 15.5MB、`hot_entity` の release ビルドは 59.5MB から 27.5MB）。非自立の動詞・形容詞を除き、効かなくなったストップワードを消す（非自立の名詞は、文脈で自立にもなるので除かない）。字句索引の規則の版を DB に記録し、違えば開かない（[DBの設計](../design/database.md#スキーマと-fts5-の検証)）。
- **見送ったもの**: 辞書の圧縮、英語の語幹化、語の途中の一致（n-gram）、表記ゆれ、規則が変わったときの索引の作り直しなど。理由は [過剰実装と判断した指摘一覧](../design/over-engineering.md#4-検索findテキスト処理icu) にあります。

まだ決めていないものは次のとおりです。

- **隣り合う語**: 検索語 `東京タワー` が `東京 / タワー` に分かれると、`find` は離れた位置の `東京` と `タワー` でも当たります。隣接を求めるには FTS5 のフレーズを使い、索引に語の順序と重なりを残す必要があります（今は重なりを除いています）。
- **動詞の連用形と同じ形の名詞**: `引っ越しをした` の `引っ越し`（名詞）はそのまま、`引っ越した`（動詞）は原形の `引っ越す` になるので、互いに見つかりません。辞書を縮めるときに、動詞の連用形と同じ表層形の名詞へその動詞の原形を書けばそろいます。ただ、形が同じだけで意味の違う名詞と動詞（ひらがなの短い語など）をまとめない規則が要り、下の評価の組で確かめてから決めます。
- **Entity 名の照合**: `name_key` は今の規則のままです。字句索引だけを変えるかを決めます。
- **評価**: `find` と `search` の日本語・英語の問い合わせで、取りこぼしと誤ヒットを今の方式と比べる組を作ります。
