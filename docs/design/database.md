# DBの設計

この文書は、`core` の SQLite ファイル・接続・耐久性・スキーマ検証・索引と実行計画・字句索引・Vector 格納・物理削除・バックアップについて、実装から読み取りにくい決まりと理由を説明します。DB 層を変更またはレビューする開発者向けです。

- **関連文書**: 表の定義は [schema.sql](../../crates/memnive-core/src/schema.sql)、データモデルと論理ライフサイクルは [アーキテクチャとデータモデル](architecture.md)、LLM リース・バッチ状態表の契約は [知識グラフ構築パイプラインとAPI部品](knowledge-pipeline.md)、検索・読取り仕様は [検索・読取り設計](search.md)、過剰実装として見送った論点は [過剰実装と判断した指摘一覧](../decisions/over-engineering.md) を参照してください。

## 目次

- [エラーの型](#エラーの型)
- [DBを開く](#dbを開く)
  - [排他ロックとファイル権限](#排他ロックとファイル権限)
  - [新規作成と WAL の保護](#新規作成と-wal-の保護)
  - [スキーマと FTS5 の検証](#スキーマと-fts5-の検証)
  - [スキーマ版と互換性](#スキーマ版と互換性)
- [接続と耐久性](#接続と耐久性)
- [表の決まり](#表の決まり)
  - [入力検証と不変条件](#入力検証と不変条件)
  - [索引と実行計画の工夫](#索引と実行計画の工夫)
  - [LLM の貸出しと回収](#llm-の貸出しと回収)
- [字句索引](#字句索引)
- [Vector](#vector)
- [削除とファイル](#削除とファイル)
  - [物理消去と専用スレッド（Sweeper）](#物理消去と専用スレッドsweeper)
  - [WAL の切り詰め](#wal-の切り詰め)
- [バックアップと復元](#バックアップと復元)
- [実装の入口](#実装の入口)

---

## エラーの型

`core` の公開エラー型は SQLite ライブラリの型を外に出しません。SQLite の失敗はすべて `core` の型（`SqliteError` 等）に包んで返し、呼び出し側が SQLite 実装に依存しないようにします。

---

## DBを開く

### 排他ロックとファイル権限

- **1 つのプロセスだけが開きます。** `Core::open` は DB の隣のロックファイル（`<DB>.lock`）を排他ロックし、閉じるまで保持します。別プロセスが開いているときは待たずに「使用中」のエラーを返します。
- DB のパスがシンボリックリンクなら拒みます。フォルダの権限は呼び出し側が本人限定で管理します。
- Unix では DB を本人権限（`0600`）で作り、SQLite が `-wal`・`-shm` を DB と同じ権限で作ります。Windows では通常の DB ファイルはフォルダ権限を引き継ぎ、バックアップの写しには作成時に専用の保護付き ACL を設定します（[バックアップと復元](#バックアップと復元)）。

### 新規作成と WAL の保護

- **新しい DB は古い WAL を当てはめずに作ります。** ファイルがないか 0 バイトのときに新規作成しますが、`-wal`・`-shm` が残っていれば拒みます。
- スキーマ、種類の印（`application_id`）、スキーマ版、字句索引の規則版は 1 トランザクションで書き、WAL へ切り替える前に確定します。版の値は Rust の定数（`SCHEMA_VERSION`・`RULES_VERSION`）だけが持ち、`schema.sql` には書きません。途中で止まっても 0 バイトのままか、ロールバックジャーナルを次回オープン時に SQLite が戻して 0 バイトにするため、安全に作り直せます。

### スキーマと FTS5 の検証

既存 DB のオープン時と復元時は、次の順に検査します。

1. `PRAGMA application_id` で `core` の DB か確かめます。違えば `NotCoreDatabase` で拒みます。
2. `PRAGMA user_version` のスキーマ版を、このビルドの `SCHEMA_VERSION`（[schema.rs](../../crates/memnive-core/src/schema.rs)）と比べます。現行版は 2 です。版 1 は検査後に移行し、2 より大きければ `NewerDatabase`、1 未満なら `SchemaMismatch` で拒みます。大きいかどうかは、接続の設定（`synchronous` など）と復元の整合性検査より前に確かめます。
3. 表・索引・仮想表などの定義を、そのスキーマ版の定義と一字ずつ照合します。不一致なら `SchemaMismatch` で拒みます（`sqlite_` 内部オブジェクトは対象外）。
4. `core_state.rules_version` の字句索引の規則版を、このビルドの `RULES_VERSION`（[text/index.rs](../../crates/memnive-core/src/text/index.rs)）と比べます。大きければ `NewerDatabase`、小さければ `SchemaMismatch` で拒みます。`core_state` の行がなければ `Corrupt` で拒みます。
5. FTS5 の `secure-delete` を確かめます。無効なら `Corrupt` で拒みます。

各検査の決まりは次のとおりです。

- **スキーマ版は、スキーマを解析する操作より先に読みます。** `application_id` と `user_version` はファイルの先頭部分にあり、SQLite はスキーマを解析せずに読めます。一方、`synchronous`・`page_count`・`journal_mode`・`integrity_check` はスキーマを解析し、解析できなければ失敗します。新しい版の DB は、このビルドの SQLite が解析できない定義を持つことがあります。そのような DB でも SQLite のエラーではなく `NewerDatabase` を返すため、スキーマ版を最初に読みます。
- **字句索引の規則版も照合します。** 語の境界・正規化・部分語展開・IPADIC・ストップワード・符号化の規則が変わると、検索語が既存の索引に当たらず、結果が黙って減ります。そのため DB の作成時に `RULES_VERSION` を `core_state.rules_version` に書き込み、オープン時と復元時に比べます。規則版の列は定義の照合を通った後に読むため、列が欠けた DB はその前に `SchemaMismatch` になります。
- **FTS5 の影の表も DDL 文のまま比較します。** 同梱 SQLite の更新で影の表の文が変わると、それまでの DB は `SchemaMismatch` で開けなくなります。そうなる SQLite の更新は、移行を伴うリリースとして扱います（[スキーマ版と互換性](#スキーマ版と互換性)）。
- **FTS5 の `secure-delete` を検証します。** 2 つの FTS5 索引（`memory_fts`・`knowledge_fts`）で `secure-delete` が有効であることを確かめ、無効なら `Corrupt` で拒みます。FTS5 は設定キーを最初の NUL 文字まで大小区別なしで読み後の行で上書きするため、`secure-delete` と解釈される全行が整数 `1` であることを要求します（Sweeper は自トランザクション内のみ無効にするため、確定済み DB では常に有効です）。
- **行の中身は検査しません。** 検証対象は定義と FTS5 設定のみで、外部ツールで手動改ざんされた任意行の不変条件違反は検出しません（[過剰実装と判断した指摘一覧](../decisions/over-engineering.md#1-dbファイル復元並行性)）。

### スキーマ版と互換性

互換性を保つ対象は、初回の公開版以降に作った DB とバックアップです。現行の互換性判定にはスキーマ版・字句索引の規則版・DDL の一致を使います。クレートの版は直接比較しません。

- **初回の公開版の DB がスキーマ版 1 です。** 公開前に作った DB とバックアップの互換性は保証しません。中身を移すときは JSONL で書き出して取り込み直します。
- **保存形式を変える公開版で、スキーマ版を 1 上げます。** 対象は DDL の変更だけではありません。`name_key` の正規化規則、BLOB の形式、列の値の意味のように、保存したデータの読み方が変わる変更も含みます。保存形式が同じリリースでは版を据え置きます。字句索引の規則は、スキーマ版と別に規則版が持ちます。
- **古い `core` は新しい DB を開きません。** スキーマ版か規則版がこのビルドより大きい DB とバックアップは、`NewerDatabase` で拒みます。呼び出し側は、DB を作り直すのではなく `core` を更新するよう案内できます。
- **古い `core` は新しい DB を復元で上書きしません。** 置き換え先の DB のスキーマ版か規則版がこのビルドより大きければ、`Core::restore` は `NewerDatabase` で拒み、何も変えません。古い `core` に戻して写しを復元するときは、新しい版の DB と隣接ファイルを退避してから復元します。
- **移行は `Core::open` が自動で行い、元に戻しません。** 排他ロックを取った後、読取り接続と Sweeper を始める前に、DB をその場で書き換えます。`Core::restore` は、写しの一時コピーに同じ移行を当ててから DB と入れ替えます。
- **版 1 から版 2 への移行**では、[open.rs](../../crates/memnive-core/src/db/open.rs) が 1 トランザクションで版 1 の定義・規則版・FTS5 設定を検査し、別名用の 3 表と索引を作ります。`knowledge_text` は `kind` に `entity_alias` を加えた定義で作り直し、FTS5 と対応する `row_id` と採番上限を保ちます。版 2 の新規 DB と定義が一致したことを確認してから確定します。旧 Entity の別名は空で、既存の `entity_vector` に変更はありません。説明からの別名抽出や再抽出の予約は行いません。
- **移行前の写し**が必要な場合は、版 1 を開ける旧 `core` で先に `Core::backup` を実行します。移行処理は自動で写しを残しません。
- **古い版からは 1 版ずつ順に移行します。** v1 → v2 → v3 のように、版ごとの移行を順に当てます。v1 以降のどの公開版の DB とバックアップも、今の版まで移行できます。古い版の対応を打ち切るときは、打ち切る版と理由をこの節に書きます。
- **字句索引の規則が変わったら、索引を作り直して移行します。** スキーマ版の移行を終えた後、規則版が古ければ、今の規則で字句索引を作り直します。規則が何度変わっても作り直しは 1 回で済むため、規則版はスキーマ版と別に持ちます。作り直しは、公開後に初めて規則を変えるリリースで実装します。公開前は作り直しを持たず、規則版の古い DB を `SchemaMismatch` で拒みます（[過剰実装と判断した指摘一覧](../decisions/over-engineering.md#4-検索findテキスト処理)）。
- **公開版ごとにテスト用 DB を残します。** [tests/fixtures/v1.db](../../crates/memnive-core/tests/fixtures/v1.db) は、すべての表に行を入れたスキーマ版 1 の DB です。`Core::backup` の写しと同じく、WAL を伴わない単一ファイルです。[v1.txt](../../crates/memnive-core/tests/fixtures/v1.txt) は全行の書き出しで、移行の後にデータが残っているかを確かめる期待値です。通常のテストが、期待値との一致、`Core::open` と `Core::restore` が通ること、新しく足した表にも行があることを確かめます。版 1 のファイルは固定し、[v2.db](../../crates/memnive-core/tests/fixtures/v2.db) と [v2.txt](../../crates/memnive-core/tests/fixtures/v2.txt) を版 2 の全表の検査に使います。版 2 の公開前に定義を変える場合の再生成手順は [db/fixture_tests.rs](../../crates/memnive-core/src/db/fixture_tests.rs) の先頭にあります。

版と定義の検査が返すエラーは次のとおりです。

| DB の状態 | エラー |
| --- | --- |
| スキーマ版か規則版が、このビルドより大きい（復元の置き換え先も含む） | `NewerDatabase` |
| スキーマ版が 1 未満、または規則版がこのビルドより小さい | `SchemaMismatch` |
| 定義がそのスキーマ版と違う（外部ツールで書き換えた DB など） | `SchemaMismatch` |
| `core_state` の行がない、または FTS5 の `secure-delete` が無効 | `Corrupt` |

---

## 接続と耐久性

- **接続構成**: 書込み専用接続 1 本（保存・削除・Sweeper を直列実行）と、読取り専用接続 2 本（検索・取得を並行実行）を持ちます。前景の書込み・読取りは接続空き待ちの間も 20 ミリ秒ごとに取消しの旗（`Cancel`）を確かめます。
- **耐久性**: 既定は `synchronous = FULL` で、返した入力 ID はプロセス・OS クラッシュでも失われません（macOS は `fullfsync` を使わないため電源断時に直前の保存が失われることがあります）。
  - **Sweeper の同期**: 全 OS で Scope 消去専用スレッド（Sweeper）の書込みだけ `synchronous = NORMAL` にします。全文索引を 1 ページずつマージするたびにドライブへの同期を待つと、削除に時間がかかるためです（Linux の `fsync` や Windows の `FlushFileBuffers`）。電源断では最後に同期した時点より後のバッチがまとめて失われることがありますが、失われるのは末尾の確定だけなので DB の整合性は保たれ、次回オープン時に残りの消去を再開します（macOS の `fullfsync` を使わない点も同様に当てはまります）。書込みごとに書込み元に合わせて設定し、Scope を隠す最初の確定を含む前景の書込みには常に `FULL` を使います。
- **取消しと `COMMIT`・読み直し**:
  - 1 トランザクションで完結する操作は `Cancelled` を返すと部分書込みを残しません。複数のトランザクションにまたがる操作では、それまでに確定した書込みは残ります。`COMMIT` 開始後に立った旗は効かず、`COMMIT` の結果（成功またはエラー）を返します。
  - `run_llm_step` は `Generator::generate` が応答を返した後に取消しの旗が立っても、使用量記録と完了処理を最後まで行います。`commit_vector_step` は `Cancel` を受け取らず、受信済みの応答を最後まで保存します。
  - 読取り試行中に前景削除が確定した場合は削除後の状態で読み直しますが、読み直しが必要な時点で取消しの旗が立っていれば読み直さず即座に `Cancelled` を返します（[検索・読取り設計](search.md#読取りの実行)）。
  - 取り消された読取りの後であっても、保留中の WAL 切り詰め再試行（`retry_truncate`）は削除済み内容が WAL に残らないよう書込み接続が空くまで待ちます。

---

## 表の決まり

### 入力検証と不変条件

- **Rust と `CHECK` の二重検証**: 範囲外入力は Rust が項目ごとのエラーで拒み、`CHECK` は実装誤りから DB を守ります。Claim 本文の上限は **16KiB** です。
- **表をまたぐ検証は Rust で行います。** 根拠が同じ Scope の Memory を指すこと、文字範囲が本文長に収まること、所属 Claim が同一 Scope にあることなどはトリガーではなく Rust 側で確かめます。
- **NUL 文字を拒否します。** SQLite の `length()` は NUL 文字で数えるのを止めるため、Rust と `CHECK` で Unicode スカラー長が揃うよう NUL 文字を拒みます。Rust 側で書込み前に検証し、値の集合が決まっていない文字列の列すべてに SQL の `CHECK` も置きます。
- **保存した行は書き換えません。** Memory の発言日時補完や公開済み Claim・Topic・Entity の変更は行いません。例外は `clear_scope` で、隠し Scope へ移すために `scope_id` のみ書き換えます。
- **重複判定ハッシュ**: 項目の境界と省略を区別できるよう、項目ごとに有無フラグと長さを前置して連結しハッシュ化します。

### 索引と実行計画の工夫

#### 列の順

- **`memory_input.body` は最後の列に置きます。** 最大 1,048,576 字（UTF-8 最大 4 MiB）の overflow ページを跨がずに時刻や会話 ID を読めるようにするためです（SQLite 単体計測で 500KB 本文 300 行の会話 ID 読取りが約 40ms → 約 0.09ms）。新規列も `body` の前に追加します。

- **`memory_input` の時刻順索引と会話索引は、末尾に `environment_id` を持ちます。** 検索語のない `find` の Memory と `recent_conversations` が、Environment の条件を表の行を読まずに判定できます。保存時の「会話と Environment」の検査も索引だけで済みます。`list_environments` は、索引だけで Environment ごとの最後の Memory を選び、その 1 行から保存時刻を読みます。Environment 専用の索引は置きません（`find` には効くが会話一覧には効かず、保存のたびに書く索引が 1 つ増えるため）。

#### 外部キーと部分索引

- **外部キー参照元には索引を置きます。** 参照先削除時の全件走査を防ぐためです（進行中会話ごとに 1 行のみの `extraction_draft` を除く）。`environment` を参照する列（`memory_input`・`claim`・`topic`・`entity`）には置きません。Environment は削除しないためです。`scope_path` は Scope の削除で消すので、`scope_path_by_scope` を置きます。
- **開いた所属と名前だけの部分索引**: 現在有効な行の読取りが過去履歴を走査しないよう、`entity_profile_member` と `entity_profile_name` に開いた行のみの一意部分索引を置きます（「1 Entity に開いた所属は 1 つ」「1 プロフィールに開いた名前は 1 つ」の制約も兼ねます）。名前候補検索用の `entity_profile_name_by_key` も開いた名前のみの部分索引（非一意）です。

#### 実行計画の固定

- **書出し（`export_memories`）は `NOT INDEXED` で行番号順に読みます。** `scope_id` 索引を使うとページごとに残件全件をソートするため、表を 1 回行番号順に走査します（20 万件 Scope で約 26 秒 → 約 0.3 秒）。`memory_input(scope_id)` 単独索引を置くと他クエリが時刻順索引を選ばなくなるため置きません。
- **抽出まとまりの Memory 読取りは `UNION ALL` で分けます。** 会話 ID あり（会話 ID 索引）となし（入力 ID 索引）を `OR` でつなぐと Scope 全件走査になるため、`UNION ALL` で索引順マージし上限到達で打ち切ります（5 万件 Scope で約 6ms → 約 0.2ms）。
- **Topic・Entity 公開は `INDEXED BY` で Section 索引（`topic_by_section`・`entity_by_section`）を明示します。** `scope_id` 条件による Scope 全件走査を避けつつ、別 Scope への書込み防止のため `scope_id` 条件自体は残します。
- **行番号で相手が決まる結合は `CROSS JOIN` で結合順を固定します。** 検索の関係たどり・プロフィール成員・再構築待ち Section 一覧では SQLite 統計がないと Scope 索引から全件走査するため、根行から中間表経由で相手へ進む順を固定します（Claim 2 万・Topic 4,000・Entity 4,000 の Scope で Topic → Entity が約 44 秒 → 約 0.3ms）。索引選択のみ違う箇所（再構築 Section の Claim 読取り）は `INDEXED BY` を使い、いずれでも `scope_id` 条件を残します（単項 `+` は再構築 Section 一覧が全件走査になるため使わない）。

#### 並べ替え回避と一覧読取り

- **未 Vector 記録の一覧**: 先に行番号のみ選び、後から行番号で本文を引きます（一時 B-tree への本文コピー回避：1 万件×16KiB で約 160ms → 約 5ms）。
- **同一性判断待ち Entity 一覧**: `entity_candidate` 表の `entity_candidate_by_mark` 索引（`scope_id, compared_mark, right_entity_row_id`）で未比較（索引順＝比較元行番号順でソート不要）または印不一致の比較元だけを拾います。印不一致は `<>` が索引範囲にならないため「現在印より前」と「後」の 2 範囲に分けて読みます。
- **判断の回更新時の非書換え**: `reopen_entity_judgments` は `llm_judgment_round` の 1 行だけを更新し、`entity_candidate` の行は書き換えません（20 万組規模での長時間ロック回避）。
- **古い会話の一覧**: `extraction_origin_by_origin(origin_row_id, scope_id, group_id)` を古い `llm_origin` ごとに引き、ソートせず上限件数で打ち切ります（2 万会話から 100 件取得で約 0.14ms、`examples/perf.rs`）。
- **会話一覧（`list_conversations`）**: 時刻順索引から各会話の先頭 Memory を拾う際、行値比較 `(時刻, 行番号) < (...)` が会話索引の範囲条件にならないため「時刻が前」「同時刻で行番号が前」の 2 条件に分けます（単独 Memory は入力 ID 一意索引）。次ページも「同時刻で行番号が後」「時刻が後」の 2 回に分け、`save_many` で同時刻が多数並んでも先頭から読み直さないようにします。会話 ID ありの件数と最終時刻は索引のみで集計し表行を読みません。
- **Entity 正規化名前索引**: 公開時の同名候補探索用に `(name_key, scope_id, known_from)` の順で索引を置きます（`scope_id` 先頭だと判断一覧が O(N²) になるため `name_key` 先頭）。`known_from` を含むため表行を読まずに新しい順で別プロフィール 5 件揃った時点で終了できます（5 プロフィール未満で同名 3,000 件のときは末尾まで読み、1 公開あたり約 1.3ms 加算）。正規化規則を変えるときは作り直しが必要です。

### LLM の貸出しと回収

各状態表の役割・消去条件は [知識グラフ構築パイプラインとAPI部品（途中の状態と印）](knowledge-pipeline.md#途中の状態と印)、`llm_usage.batch` による経路別集計は [同（使用量の記録）](knowledge-pipeline.md#使用量の記録) にあります。DB スキーマおよびトランザクション上の不変条件は次のとおりです。

- `claim.chunk_index` は元抽出チャンク番号の順序保持に使います。
- 貸出しと入力範囲の固定、結果保存とリース消費、忘却と関連リース失効はそれぞれ同一の書込みトランザクションで行います。
- `llm_request` の部分一意索引により、対象・段階・チャンクごとの二重貸出しを防ぎます。
- 送信後失効した `llm_request`（`abandoned`）の検証情報削除と、`delete_scope` 隠し Scope の `llm_request` 先行削除（Sweeper）により、`llm_batch` は外部削除完了まで一貫した使用量回収状態を保ちます。

---

## 字句索引

`memory_fts`（原文）と `knowledge_fts`（Claim 本文・Topic 見出し・Entity の主名・別名・説明・共通プロフィール名）は、抽出した語の写し（`terms`）を持つ通常の FTS5 表です（[text/index.rs](../../crates/memnive-core/src/text/index.rs)）。語の抽出規則の正本はここに集約します。

- `entity_alias` は別名ごとに 16 バイトの `alias_id` を持ちます。`UNIQUE (entity_row_id, name_key)` の索引で親 Entity から別名を引きます。Scope と公開時刻は親から読みます。公開時に `knowledge_text.kind = 'entity_alias'` の `record_row_id` に別名の行番号を記録します。
- **語の写しを持つ理由**: 行削除時に FTS5 がその行の語を即座に索引から取り除くためです（`contentless_delete = 1` では検索に出なくても語が内部に残ります）。
- **英小文字と数字だけの符号化**: FTS5 の `unicode61` が記号で再分割（`can't` → `can` + `t`）したりアクセントを落としたり（`café` → `cafe`）しないよう、抽出語を英小文字・数字のみの符号へ変換して格納します。一致は常に抽出語の完全一致です（[text/words.rs](../../crates/memnive-core/src/text/words.rs)）。
- **Unicode の語境界（UAX #29）**:
  - `unicode-segmentation` で区切り、文字または 10 進数字を含む区切りだけを語にします（空白・句読点・絵文字・記号・結合文字のみは除外、[text/unicode.rs](../../crates/memnive-core/src/text/unicode.rs)）。文字種判定はコンパイラ更新で語が変わらないよう版を固定した ICU4X データを使います。
  - UAX #29 が隣の英数字とつなぐハングルと繰り返し記号（`々`）の境でも分割します（`API를` → `API`・`를`、`色々API` → `色々`・`API`）。
  - 文字に挟まれた `.`・`_`・`:`（全角含む）は 1 語としてつながるため、**索引に入れる側だけ**で全体に加えて区切り部分も語にします（`foo_bar.py` → `foo_bar.py`・`foo`・`bar`・`py`、`__init__` → `__init__`・`init`）。前後がどちらも 10 進数字なら切りません（`3.14`・`v1.2`・`1_000`）。各部分は文と同じ規則を通るためカタカナのみの部分も形態素解析されます。検索語は全体のまま照合します（[検索・読取り設計](search.md#構成と検索対象)）。
  - タイ語・ラオ語・クメール語・ビルマ語は辞書を持たないため 1〜2 文字断片になり字句検索には使えません（意味検索は可能。[判断記録](../decisions/over-engineering.md#4-検索findテキスト処理)）。
- **日本語の形態素解析（IPADIC）**:
  - 漢字・かな・部首のみの連続を 1 つの並びとし、同梱の `memnive-ipadic`（Lindera 7.0.0 の辞書を品詞・非自立フラグ・異なる原形のみに縮約し 47.5MB → 15.5MB にしたもの、[reduce_dictionary.rs](../../crates/memnive-ipadic/examples/reduce_dictionary.rs)）の `Decompose` モードで解析します。区切り結果は縮約前と同一です。
  - 助詞・助動詞・記号と、IPADIC が非自立とする動詞・形容詞（`走っている` の `いる`、`確認してください` の `くださる`、`食べてほしい` の `ほしい`）を除外し、活用語は原形にします（`東京タワーに行った` → `東京`・`タワー`・`行く`、`食べた`／`食べました` → `食べる`）。自立動詞（`家にいる` の `いる`）は残します。
  - 非自立の名詞（`会議の日` の `日`、`部屋の中` の `中`）は除外しません（文脈で自立／非自立が揺れ、単独検索語と不一致になるのを防ぐため）。`こと` はストップワードで除外します。
  - IPADIC 未定義の漢字（`𠮷`・`𠮟` など）は記号として返りますが語として残します。漢字のみの文（中国語など）も日本語として解析します。空白・句読点で並びが終わるため、文（`passages`）単位と全文解析で語が一致します。
  - FTS5 の語幹化（`porter`）は Rust 側照合と規則が揃わず `unicode61` が記号分割するため使いません（[判断記録](../decisions/over-engineering.md#4-検索findテキスト処理)）。
- **NFKC_Casefold 正規化**:
  - 全角／半角（`ＡＰＩ`＝`API`、`ﾃﾞｰﾀ`＝`データ`）、大文字／小文字、ギリシャ文字シグマ（`Σ`＝`σ`＝`ς`）を ICU4X の正規化と case fold の組合せ（[text/unicode/casefold.rs](../../crates/memnive-core/src/text/unicode/casefold.rs)）で統一します。
  - 日本語の並びは解析前に字素ごとに正規化し原文位置との対応を保つため、半角カナ（`ﾃﾞｰﾀﾍﾞｰｽ`）も解析でき抜粋は原文位置を指します。
  - `①`・`½`・`㈱` のような記号は除外しますが、康熙部首（`⽇` など）と囲みかな（`㋐`・`㌔`・`🈀`）は例外として日本語の並びに入れます（`⽇本` → `日本`、`10㌔` → `10`・`キロ`）。
- **長い語のハッシュ化**: 符号が 256 バイトを超える語は SHA-256 を格納します（FTS5 の 32,768 バイト切り詰めによる誤一致を防ぐため）。

---

## Vector

- SQLite 拡張は読み込まず、float32 の BLOB として保存し、検索時は候補の Vector を読んで Rust 側で cosine を計算します。
- 各 Vector 行は片の文字範囲（`start_char`・`end_char`）を保持し、将来の本文分割規則変更でも保存済み Vector と片がずれないようにします。
- 知識の Vector は `claim_vector`・`entity_vector`・`entity_alias_vector` に表を分け、外部キーで元記録を参照します（元記録のみ消えて孤立 Vector が残る誤りを DB が拒否します）。

Vector の接続先登録・分割・実行・候補組生成の仕様は [知識グラフ構築パイプラインとAPI部品](knowledge-pipeline.md#vectorと候補の組) を参照してください。

---

## 削除とファイル

### 物理消去と専用スレッド（Sweeper）

- **物理消去（`secure_delete`）**: 消した原文・知識がファイルに残らないよう、書込み接続で常に `PRAGMA secure_delete = ON` と FTS5 の `secure-delete`（SQLite 3.42.0 以降）を有効にします。オープン時に非対応なら拒みます。
- **削除順と墓標なし**: 外部キーに反しないよう参照元（子表）から先に削除します。墓標は残しません。
- **Scope 削除専用スレッド（[db/sweeper.rs](../../crates/memnive-core/src/db/sweeper.rs)）**:
  - 途中の状態 → 知識 → Memory → 組（`section`） → LLM 使用量（`delete_scope` 時のみ）の順に、約 100 件単位の小さな書込みへ分割して削除します。
  - Sweeper の書込み中だけ FTS5 の `secure-delete` を無効にし、確定直前に戻します。削除完了後、2 つの全文索引を `merge` で小さな書込みに分けてまとめ、消した語を取り除いてから最後に隠し Scope 行を削除します。
  - 各ステップの間で待機中の他書込みを先に通します。名前が `NULL` の Scope 行が DB に残るため、終了・異常終了しても次回オープン時に自動再開します（書込み失敗時は 30 秒待機して再試行）。残数は `pending_scope_deletions` で確認できます。
  - Sweeper の書込みは不可視レコードしか触らないため、並行読取りの読み直しを起こしません。

### WAL の切り詰め

- 削除確定後に `wal_checkpoint(TRUNCATE)` を実行します。消した内容がファイルから消えるのはこの切り詰めが通った時点（Scope 削除では Sweeper が全文索引をまとめ終えた後の切り詰め時点）です。
- **Sweeper の全文索引マージ**: 全 OS で、マージ途中の確定では WAL を切り詰めず、Scope 行を消す最後の確定後に切り詰めます。マージが終わるまで削除した語が索引に残るためです。途中の WAL は自動チェックポイントで使い回します。ディスク満杯（`SQLITE_FULL`）で確定できないと自動チェックポイントが走らないため、バッチをやり直す前に WAL の切り詰めを試みます。
- **保留と再試行**: 読取りやバックアップ実行中で切り詰められなくても削除自体は成功として返し、読取り終了時・次の書込み後・クローズ時に試し直します（取り消された読取りの後でも、保留中の切り詰め再試行は書込み接続が空くまで待ちます）。
- **起動時**: 異常終了に備えてオープン時にも切り詰めを試します。ロックや進行中読取りで切り詰められない場合は後続操作で再試行し、それ以外の失敗はオープンエラーとして返します。

---

## バックアップと復元

- **作成時の権限保護**: Unix の一時ファイルは `0600` で作ります。Windows では現在の利用者を所有者に指定し、継承を無効にした保護付き DACL（その利用者に `FILE_ALL_ACCESS` を許す継承なし ACE 1 件）を最初の書込み前に設定します（[db/backup/windows.rs](../../crates/memnive-core/src/db/backup/windows.rs)）。一時ファイルと公開先名は同一ファイルを指すため、公開後もこの権限が維持されます。
- **スナップショット固定とコピー**: `backup` は `Core::read` 内の読取りトランザクションで最初の読取り（`core_state`）により WAL の時点を固定してから、256 ページずつ一時ファイルへ写します。通常の保存が並行しても最初からやり直しません。完了前に前景削除（`forget` 等）が確定したときは一時ファイルを空にして新時点から写し直し、成功後に一度だけ公開します。
- **原子的な公開**: 一時名で作り終えてからハードリンクで宛先名を付けるため、書きかけの写しは宛先に見えません（ハードリンク非対応 FS には直接作成不可）。宛先に既存ファイルまたは `-journal`・`-wal`・`-shm` がある場合は拒みます。写しは WAL を伴わない単一ファイルです。
- **復元手順と安全性（`Core::restore`）**:
  1. ロックを取得し、写しを DB と同じフォルダの一時ファイルへコピーします。種類の印とスキーマ版の上限を確認してから整合性を検査します。
  2. 一時コピーの版・定義と FTS5 `secure-delete` を[オープン時と同様に検証](#スキーマと-fts5-の検証)し、WAL モードを解除します。置き換え先の DB のスキーマ版か規則版が新しければ `NewerDatabase` で拒みます。
  3. 一時コピーの `last_write_at` を元 DB と写しの大きい方にし、同じ更新で `restore_id` をランダムに再生成します。記録時刻の後戻りを防ぎ、旧 cursor や `entity` の札を失効させて一時コピーを閉じます。
  4. 旧 DB の WAL を切り詰めます。切り詰めきれない場合は `InUse` で入れ替えを中止します。
  5. 旧 DB の `-journal`・`-wal`・`-shm` を削除してから一時コピーを DB と入れ替えます。
  6. **壊れた DB の扱い**: 壊れて読めない DB の上には直接復元せず、DB と隣接 `-wal`・`-shm`・`-journal` を退避してから復元します（退避後も旧 cursor は失効し、新規書込みは時計が退避前の最終時刻を下回らない限り後戻りしません）。
- **運用上の注意**: 忘却記録を残さないため復元でバックアップ後の忘却も戻ります。写しの互換性は[スキーマ版・規則版と DDL](#スキーマ版と互換性) で決まります。

---

## 実装の入口

| 確認したい箇所 | 主な実装 |
| --- | --- |
| スキーマ定義と検証 | [schema.sql](../../crates/memnive-core/src/schema.sql)、[schema.rs](../../crates/memnive-core/src/schema.rs) |
| 接続・ロック・開く処理・取消し | [db.rs](../../crates/memnive-core/src/db.rs)、[db/open.rs](../../crates/memnive-core/src/db/open.rs)、[cancel.rs](../../crates/memnive-core/src/cancel.rs) |
| Scope 削除専用スレッド | [db/sweeper.rs](../../crates/memnive-core/src/db/sweeper.rs)、[delete/scopes.rs](../../crates/memnive-core/src/delete/scopes.rs) |
| バックアップと復元 | [db/backup.rs](../../crates/memnive-core/src/db/backup.rs)、[db/backup/windows.rs](../../crates/memnive-core/src/db/backup/windows.rs) |
| スキーマ版のテスト用 DB | [db/fixture_tests.rs](../../crates/memnive-core/src/db/fixture_tests.rs)、[tests/fixtures/](../../crates/memnive-core/tests/fixtures) |
| 字句索引・Unicode・IPADIC | [text/index.rs](../../crates/memnive-core/src/text/index.rs)、[text/words.rs](../../crates/memnive-core/src/text/words.rs)、[text/unicode.rs](../../crates/memnive-core/src/text/unicode.rs)、[text/unicode/casefold.rs](../../crates/memnive-core/src/text/unicode/casefold.rs) |
