# SQLite＋FTS5のcore設計

`core` は新規SQLite DBに会話記録を保存し、Scopeを指定した字句検索と本文取得を提供します。保存入力1件がSQLiteの1行・FTS5の1文書に対応します。Workerと組み込み側は同じ `core` の操作を使います。

## 置き場所と範囲

この設計書のリンクは、memniveのリポジトリの今のコードと文書を指します。memniveをこのリポジトリの隣のフォルダ（`../memnive`）に置いているときに開けます。行番号は、memniveのコミット `206a685e` のものです。

`core` は新しいリポジトリ `memnive-core` に作ります。語の抽出・字句照合・抜粋と、語の抽出が使うICUのcrateは、今のmemniveから写します。memniveのコードは変えず、`core` に切り替えるまでは今のDBで動かします。

伏字化は `core` に入れません。APIキーのような秘密は、Workerが保存の前に今の規則で伏字にしてから `core` に渡します。そのため、今の規則が見つけた本文とSourceの秘密は、DB・索引・Vector・LLM・MCPの応答・バックアップのどこにも出ません。伏字化の鍵はWorkerが持ちます。組み込み側が `core` に直接保存するときは、組み込み側が自分で伏字化します。 [現行の伏字化の規則](../../memnive/crates/memnive-core/src/redaction.rs#L39)

`core` はDBの唯一の持ち主です。Workerと組み込み側はSQLiteに触れず、`core` の操作だけを使います。`core` のエラーも、SQLiteのライブラリの型を外に出さず、SQLiteの失敗は `core` の型に包んで返します。この設計は最初の版で、会話記録・字句検索・Vector・Claim・Topic・Entityを、同じ `core` の同じDBで扱います。原文の消去と、その原文から作った知識の消去を、同じトランザクションで行うためです。memniveは、この最初の版で `core` に切り替えます。Jobの考え方は `core` に持ち込みません。

## 新規DBのスキーマ

```sql
CREATE TABLE memory_input (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    input_id BLOB NOT NULL UNIQUE CHECK (length(input_id) = 16),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    speaker TEXT CHECK (speaker IS NULL OR (length(speaker) BETWEEN 1 AND 128
        AND instr(CAST(speaker AS BLOB), x'00') = 0)),
    body TEXT NOT NULL CHECK (length(body) BETWEEN 1 AND 1048576
        AND instr(CAST(body AS BLOB), x'00') = 0),
    occurred_at INTEGER CHECK (occurred_at IS NULL OR occurred_at >= 0),
    saved_at INTEGER NOT NULL CHECK (saved_at >= 0),
    saved_time_zone TEXT NOT NULL CHECK (length(saved_time_zone) BETWEEN 1 AND 64),
    source_tag TEXT CHECK (source_tag IS NULL OR (length(source_tag) BETWEEN 1 AND 500
        AND instr(CAST(source_tag AS BLOB), x'00') = 0)),
    conversation_id BLOB CHECK (conversation_id IS NULL OR length(conversation_id) = 16),
    dedupe_key BLOB CHECK (dedupe_key IS NULL OR length(dedupe_key) = 32),
    content_hash BLOB CHECK (content_hash IS NULL OR length(content_hash) = 32),
    UNIQUE (scope_id, dedupe_key),
    CHECK ((dedupe_key IS NULL) = (content_hash IS NULL))
) STRICT;

CREATE VIRTUAL TABLE memory_fts USING fts5(
    terms,
    tokenize = 'unicode61'
);
INSERT INTO memory_fts(memory_fts, rank) VALUES ('secure-delete', 1);

CREATE TABLE vector_target (
    target_id BLOB PRIMARY KEY CHECK (length(target_id) = 32),
    dimensions INTEGER NOT NULL CHECK (dimensions > 0),
    max_chars INTEGER NOT NULL CHECK (max_chars > 0)
) STRICT, WITHOUT ROWID;

CREATE TABLE memory_vector (
    target_id BLOB NOT NULL REFERENCES vector_target(target_id),
    input_row_id INTEGER NOT NULL REFERENCES memory_input(row_id),
    chunk_index INTEGER NOT NULL CHECK (chunk_index >= 0),
    start_char INTEGER NOT NULL CHECK (start_char >= 0),
    end_char INTEGER NOT NULL CHECK (end_char > start_char),
    embedding BLOB NOT NULL CHECK (length(embedding) > 0 AND length(embedding) % 4 = 0),
    PRIMARY KEY (target_id, input_row_id, chunk_index)
) STRICT;

CREATE TABLE vector_failure (
    target_id BLOB NOT NULL REFERENCES vector_target(target_id),
    input_row_id INTEGER NOT NULL REFERENCES memory_input(row_id),
    PRIMARY KEY (target_id, input_row_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX memory_input_by_time
    ON memory_input(scope_id, coalesce(occurred_at, saved_at), row_id);
CREATE INDEX memory_input_by_conversation
    ON memory_input(scope_id, conversation_id, coalesce(occurred_at, saved_at), row_id);
CREATE INDEX memory_vector_by_input ON memory_vector(input_row_id);
CREATE INDEX vector_failure_by_input ON vector_failure(input_row_id);
```

外部キーで指す側の列には、索引を置きます。指される行を消すときに、SQLiteが指す側の表を全件走査しないようにするためです。進行中の会話ごとに1行しかない `extraction_draft` だけは置きません。`memory_input_by_time` はScopeごとの時系列の検索に、`memory_input_by_conversation` は会話の順に読む抽出に使います。

`scope_id` と `input_id` は公開UUIDをSQLiteの16バイトのBLOBに保存します。Scopeは保存レコードの区画キーです。入力IDとSQLite内部の `row_id` は `core` が発行します。話者は1〜128字の表示名、`source_tag` は記録の出所を表す1〜500字の文字列で、どちらも省略すれば `NULL` です。`occurred_at` は発言の日時を表すUTCのUnixミリ秒（0以上）で、分からなければ `NULL` です。`saved_at` は `core` が保存した時刻で、同じくUTCのUnixミリ秒です。保存した行は書き換えないので、発言日時を後から補うことはありません。

`saved_time_zone` は、保存したときのシステムのタイムゾーンです。`core` が保存のたびに、環境変数 `TZ`、OSのIANA名の順に決め、どちらも取れなければUTCとの差（`+09:00` など）を入れます。`TZ` が読めない値のときも、OSのIANA名を試します。今の実装は、`TZ` が読めない値だとOSの名前を試さないので、ここは今と変わります。JSONLで取り込んだ入力は、取り込んだシステムのタイムゾーンになります。 [現行のタイムゾーンの決め方](../../memnive/crates/memnive/src/topic/temporal.rs#L5)

`dedupe_key` は呼び出し側が渡した重複判定キーのSHA-256、`content_hash` は話者・本文・発言日時・Sourceタグ・会話IDのSHA-256です。`content_hash` は、項目の境と省略を区別できる決まった形で作ります。項目ごとに、値があるかどうかの印と長さを前に付けて連ねます。キーを渡さない保存では、どちらも `NULL` です。`UNIQUE (scope_id, dedupe_key)` の索引は、Scopeの行をまとめて消すときにも使います。

`memory_input.body` は、保存で渡された本文そのものです。`core` はその全文に既存の語の抽出処理を適用し、同じ `row_id` で `memory_fts` に索引を作ります。索引は、抽出した語の写し（`terms`）を持つ普通のFTS5の表にし、`secure-delete` を有効にします。語は、英小文字と数字だけの符号に直して入れます。FTS5の `unicode61` が、語を記号の所でさらに分けたり（`can't` を `can` と `t` に）、アクセント記号を落としたり（`café` を `cafe` に）しないようにするためです。一致は、いつもICUで区切った語の完全一致で、大文字と小文字だけを同じに扱います。ギリシャ文字のシグマは、小文字が語末の `ς` とそれ以外の `σ` の2つあるので、どちらも `σ` にそろえます。符号が256バイトを超える長い語は、符号の代わりに、語のSHA-256を入れます。FTS5は1語を32,768バイトで切るので、そのままでは、切れ目より後ろだけが違う語が一致するからです。今の索引は語をそのまま入れるので、ここは今と変わります。写しがあるので、行を消すとFTS5が、その行の語を索引からすぐに取り除きます。写しを持たない形（`contentless_delete = 1`）では、検索には出なくなっても、消した語が索引の内部に残ります。本文・語の写し・索引は、同じトランザクションで確定し、同じトランザクションで消します。 [現行の語の抽出と索引登録](../../memnive/crates/memnive/src/sqlite/memory_splits.rs#L25)

## DBを開く

`Core::open(db_path)` にSQLiteファイルのパスを渡します。`core` がSQLite接続を開き、検索・保存・取得・削除は開いた `core` に対して行います。

`Core::open` は最初に、DBの隣のロックファイル（`<DB>.lock`）を排他でロックし、閉じるまで持ち続けます。同じDBを開けるのは1つのプロセスだけで、別のプロセスが開いているときは、すぐに「使用中」の専用のエラーを返します。ロックファイルも、DBのファイルと同じく本人だけの権限で作ります。

ファイルがないときと0バイトのときは、新しいDBを作ります。どちらの場合も、`-wal`・`-shm` が残っていれば、古いWALを新しいDBに当てはめないように、作らずに拒みます。スキーマと、DBの種類の印は、1つのトランザクションで書きます。このトランザクションは、WALに切り替える前に確定します。途中で止まるとファイルは0バイトのままなので、次に開くときに作り直せます。印を書き終えてから、WALに切り替えます。種類の印は、`PRAGMA application_id` に入れる `core` 固有の値です。スキーマの版の印は持ちません。まだリリースしていないので、形の違うDBを見分ける必要がないためです。リリースした後にスキーマを変えるときに、版の印を足します。

既にあるファイルは、開くときに種類の印を確かめ、違えば専用のエラーで拒みます。今のmemniveのDBは `application_id` が0なので、取り違えて開いても拒めます。

`core` は開くときに、SQLiteでFTS5と `secure-delete`（SQLite 3.42.0以降）が使えることを確かめ、使えなければ専用のエラーで拒みます。 [現行のFTS5の確認](../../memnive/crates/memnive/src/sqlite/layer.rs#L239)

DBを置くフォルダは、Workerと組み込み側が、本人だけが読める権限にします。`core` はファイルを本人だけの権限（Unixでは0600）で作り、DBのパスがシンボリックリンクなら拒みます。Unixの `-wal`・`-shm` は、SQLiteがDBのファイルと同じ権限で作ります。Windowsのファイルは、フォルダの権限を引き継ぎます。

## 接続と取消し

`core` は書込み用の接続1本と、読取り専用の接続2本を持ちます。保存と削除は書込みの接続で1つずつ順に実行し、検索と取得は読取りの接続で並行に実行します。開いた `core` は、スレッドをまたいで共有できます。このほかに、Scopeの中身を消すための専用のスレッドを1本持ちます（「削除」の小節）。このスレッドも、同じ書込みの接続を、ほかの書込みと順に使います。接続はWALモードで、`synchronous = FULL` と `busy_timeout` 5秒と `foreign_keys = ON` を指定します。返した入力IDは、プロセスやOSが落ちても失われません。macOSでは `fullfsync` を使わないので、電源が切れたときは、直前の保存が失われることがあります。 [現行の接続の設定](../../memnive/crates/memnive/src/sqlite/layer.rs#L239)

各操作には、別のスレッドから立てられる取消しの旗を渡します。`core` は候補を回す途中と、SQLiteの処理の一定の手数ごとに旗を確かめ、立っていれば中断して専用のエラーを返します。取消しのエラーを返したときは、その操作の書込みは何も残りません。`COMMIT` を始めた後に立った旗は効かず、その操作の `COMMIT` の結果を返します。成功なら成功を、失敗ならそのエラーを返します。 [現行のReaderの取消し](../../memnive/crates/memnive/src/worker/readers.rs#L105)

## Scope

`core` は、Scopeの一覧を持ちます。Scopeごとに、ID・種類（GlobalかProject）・名前・別名（プロジェクトのパス・gitのremote・表示名など）を持ち、`create_scope`・`update_scope`・`list_scopes` で作る・変える・読みます。保存や検索などの操作は、知らないScope IDを拒みます。`delete_scope` は、データと一緒にScopeも消します。Globalは `delete_scope` で消せず、専用のエラーで拒みます。`clear_scope` は、Scopeの行・名前・別名を残して、原文と知識だけをすべて消します。Globalを空にするときも `clear_scope` を使います。どちらも、中身を消す仕事は専用のスレッドに任せて、すぐに戻ります（「削除」の小節）。

```sql
CREATE TABLE scope (
    scope_id BLOB PRIMARY KEY CHECK (length(scope_id) = 16),
    kind TEXT NOT NULL CHECK (kind IN ('global', 'project')),
    name TEXT UNIQUE CHECK (name IS NULL OR length(name) BETWEEN 1 AND 64),
    created_at INTEGER NOT NULL CHECK (created_at >= 0)
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX scope_single_global ON scope(kind) WHERE kind = 'global';

CREATE TABLE scope_alias (
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    kind TEXT NOT NULL CHECK (kind IN
        ('project_path', 'git_remote', 'display_name', 'import_label')),
    value TEXT NOT NULL CHECK (length(value) BETWEEN 1 AND 4096),
    PRIMARY KEY (kind, value)
) STRICT, WITHOUT ROWID;

CREATE INDEX scope_alias_by_scope ON scope_alias(scope_id);
```

Scopeは、種類・名前・作った時刻だけを持ち、親子・識別だけの印・版・消した時刻は持ちません。名前のないScope（`name` がNULL）は、消している途中のScopeです。どの操作も、これを知らないScopeとして扱い、`list_scopes` にも出しません。Globalは1つだけです。同じ別名を2つのScopeが使うことはできません。別名は、渡された値のまま保存します。gitのremoteは、Workerが今の規則で正規化してから渡し、正規化でURLの認証情報は落ちます。 [現行の正規化](../../memnive/crates/memnive/src/sqlite/scoped.rs#L75) `memory_input` や知識の表の `scope_id` は `scope` を外部キーで指し、知らないScope IDをDBも拒みます。

## 検索・保存・取得・削除

| 操作                      | 入力                                                                                                                                                         | 出力                                                                                                                                                                               |
| ------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `find`                    | 読取りScope ID一覧、語（任意）、発言日時の期間（任意）、対象（任意。既定は原文）、記録時点（任意）、件数上限、継続時のcursor                                 | ヒットごとの種類と属性と抜粋。使った記録時点。続きがある場合は次のcursor                                                                                                           |
| `search`                  | 読取りScope ID一覧、検索語、検索語のVectorと接続先と下限（任意）、発言日時の期間（任意）、検索の範囲（任意）、知識の条件（任意）、記録時点（任意）、件数上限 | ヒットごとの種類（原文・Claim・Topic・Entity）と属性。原文は抜粋、Claimは本文、Topicは見出しと所属ClaimのID、Entityは呼称と説明。候補の数。使った記録時点                          |
| `save`                    | 書込みScope ID、話者（任意）、原文、発言日時（任意）、Sourceタグ（任意）、会話ID（任意）、重複判定キー（任意）                                               | コミット済みの入力ID                                                                                                                                                               |
| `save_many`               | `save` と同じ入力の一覧                                                                                                                                      | 入力ごとの結果（保存した・重複・競合・不正）と入力ID                                                                                                                               |
| `get`                     | 読取りScope ID、入力ID                                                                                                                                       | 保存済み本文の全文、話者（あれば）、発言日時（あれば）、保存時刻とそのタイムゾーン、Sourceタグ（あれば）                                                                           |
| `get_knowledge`           | 読取りScope ID、種類（Claim・Topic・Entity）、ID、記録時点                                                                                                   | Claimは本文・位置付け・期間・根拠の区間。Topicは見出し・分類・所属Claim。Entityは呼称・説明・関係するClaim・その記録時点のプロフィール                                             |
| `forget`                  | 書込みScope ID、入力IDの一覧                                                                                                                                 | 消した入力IDの一覧                                                                                                                                                                 |
| `delete_scope`            | 書込みScope ID                                                                                                                                               | 消すMemoryの件数                                                                                                                                                                   |
| `clear_scope`             | 書込みScope ID                                                                                                                                               | 消すMemoryの件数                                                                                                                                                                   |
| `delete_vectors`          | 接続先の識別子                                                                                                                                               | 消したVectorの件数                                                                                                                                                                 |
| `mark_vector_failed`      | 接続先（識別子・次元・最大の字数）、対象の種類、対象のID                                                                                                     | なし                                                                                                                                                                               |
| `clear_vector_failures`   | 接続先の識別子                                                                                                                                               | 外した印の件数                                                                                                                                                                     |
| `missing_vector_chunks`   | 接続先（識別子・次元・最大の字数）、対象の種類、Scope ID一覧、件数上限                                                                                       | Vectorのない対象ごとの、すべての片（対象のID・片の番号・片の範囲・片の本文）。区切れない対象は、片を付けずに「区切れない」の印                                                     |
| `save_vectors`            | 接続先（識別子・次元・最大の字数）、対象の種類、対象ごとのすべての片の番号とVector                                                                           | 対象ごとの結果（保存した・保存済み・拒んだ）                                                                                                                                       |
| `rebuild_topic`           | 書込みScope ID、Topic ID                                                                                                                                     | 消した公開済みのTopicの件数。指定したTopicがなければ未取得                                                                                                                         |
| `rebuild_conversation`    | 書込みScope ID、会話ID（会話IDのないMemoryは入力ID）                                                                                                         | 消した公開済みのTopicの件数                                                                                                                                                        |
| `export_memories`         | 読取りScope ID、件数上限、継続の位置                                                                                                                         | Memoryの一覧（すべての属性と全文）と、続きがある場合は次の位置                                                                                                                     |
| `backup`                  | 写しを作るパス                                                                                                                                               | なし                                                                                                                                                                               |
| `restore`                 | DBのパス、写しのパス（DBを開いていないときに呼ぶ）                                                                                                           | なし                                                                                                                                                                               |
| `create_scope`            | 種類（GlobalかProject）、名前、別名の一覧                                                                                                                    | 作ったScope ID                                                                                                                                                                     |
| `update_scope`            | Scope ID、新しい名前か別名の一覧                                                                                                                             | なし                                                                                                                                                                               |
| `list_scopes`             | なし                                                                                                                                                         | Scopeの一覧（ID・種類・名前・別名）                                                                                                                                                |
| `pending_scope_deletions` | なし                                                                                                                                                         | 消している途中のScopeの数                                                                                                                                                          |
| `list_llm_work`           | 作業の段階、Scope ID一覧、件数上限                                                                                                                           | 未処理の対象の一覧（Scope IDと対象の鍵。`plan` では、最初の未処理のMemoryの保存時刻も。`contents` の対象は、読み終えた会話か、作り直しの印が付いた組）。失敗の印の付いた対象は除く |
| `prepare_llm_input`       | 作業の段階、Scope ID、対象の鍵、入力の上限                                                                                                                   | 指示文、簡易IDを付けた入力の本文（Markdown）、応答のSchema、準備の札。入力の上限に収まらないときは、この3つを作らず、収まらないことと札を返す。対象がもうないときは「対象なし」    |
| `save_llm_response`       | 準備の札、応答                                                                                                                                               | 結果（保存した・公開した・古くなった・不正）                                                                                                                                       |
| `mark_llm_failed`         | 準備の札                                                                                                                                                     | 印を付けたかどうか（札が今のデータと合わなければ、付けずに「付けていない」を返す）                                                                                                 |
| `clear_llm_failures`      | 作業の段階、Scope ID                                                                                                                                         | 外した印の件数                                                                                                                                                                     |
| `record_llm_usage`        | 呼出しID、作業の段階、Scope ID、まとまり、Provider、モデル、開始時刻、かかった時間、入力と出力の量、結果、失敗の理由（失敗のとき）                           | なし                                                                                                                                                                               |
| `llm_usage`               | Scope IDと期間                                                                                                                                               | 作業の段階・モデル・結果ごとの集計                                                                                                                                                 |

### 検索

検索の操作は2つあります。答える問いが違うので、分けています。

- **`find`（探す）**: 「この語は、どこに出てくるか」に答えます。渡した語をすべて含む記録を、新しい順に、漏れなく返します。
- **`search`（思い出す）**: 「この話題について、何が分かっているか」に答えます。字句の近さ・意味の近さ・関係を合わせて、近い順に返します。

どちらも、期間は開始を含み、終わりを含みません。開始と終わりの両方を渡して、開始が終わり以降になっている期間は、どちらも入力の誤りとして拒みます。発言日時がない行は、保存時刻で期間を判定します。`find` が知識を返すときは、並べる順に使う時刻で、期間を判定します。結果から外す記録の指定はありません。件数上限は1〜100で、省略時は20です。

### 探す（`find`）

語と発言日時の期間は、どちらか一方があれば使えます。語があるときは、既存の語の抽出を適用し、すべての語を含む行をFTS5で集めます。抽出すると語が1つも残らないとき（ストップワードだけのときなど）は、一致なしを返します。空の文字列は拒みます。そのうち、読取りScopeに属し、期間に入り、`row_id` が最初のページの時点の最大値以下の行を返します。語がないときは、期間に入る行をすべて返します。一致の単位はICUで区切った語なので、語の途中の文字列は見つかりません。文字列そのままの検索は、最初の版には入れません。

対象は、既定では原文のすべてです。知識で代表されているかどうかを問いません。Claimの本文に残らなかった識別子や言い回しも、同じ語で見つかります。引数で、Claimの本文・Topicの見出し・Entityの呼称と説明も対象にできます。Entityは、呼称と説明を合わせて照合し、渡した語がすべて含まれていれば、Entityごとに1件として返します。Entityの抜粋は、呼称と説明を改行でつないだ文から取ります。Topicは、Topicごとに1件です。知識は、記録時点（`knownAt`）で見えるものを返します。原文には記録時点を当てず、`row_id` の上限で決めます。続きの要求では、最初と同じ記録時点を渡し、`core` はcursorに固定した値を使います。違う値を渡したら、専用のエラーにします。

並べる順は、次のとおりです。採点はしません。

1. 発言日時の新しい順（発言日時がない行は保存時刻を使う）
2. 種類の決まった順（原文・Claim・Topic・Entity）
3. `row_id` の大きい順

Claimは、根拠のMemoryのうち一番新しい日時を使います。TopicとEntityは、公開した時刻を使います。

ヒットごとに、種類と属性と抜粋を返します。抜粋は、最初に一致した語を基準に、連続した範囲を最大1,000文字で返します。語がないときは、先頭から返します。

`find` のcursorはDBに保存せず、最初のページの時点の最大の `row_id`、切り詰めた後の記録時点、最後に返した結果の時刻・種類・`row_id`、復元の回数、条件（読取りScope ID一覧・語・期間・対象・渡された記録時点）のハッシュを持ちます。Scope IDの一覧は、並びの順と重なりを問いません。並べる値が行そのもので決まり、候補から外す規則もないので、消去があっても続けられます。消した行は続きから消え、続きを辿れば、一致したすべての記録に届きます。件数の打ち切りもありません。復元の回数が今の回数と違えば、やり直しを求める専用のエラーにします。

続きの要求で、条件のハッシュが合っているのに知らないScope IDがあれば、最初のページの後に消されたScopeなので、空として扱います。残りのScopeの続きは、そのまま返します。

`core` は、`find` のcursorと記録時点のために、最後の記録の時刻と復元の回数を、DBの1行に持ちます。

```sql
CREATE TABLE core_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last_write_at INTEGER NOT NULL CHECK (last_write_at >= 0),
    restore_count INTEGER NOT NULL CHECK (restore_count >= 0)
) STRICT;
INSERT INTO core_state VALUES (1, 0, 0);
```

### 思い出す（`search`）

検索語は必須です。記録時点（`knownAt`）は任意で、使い方は知識グラフの「知識の検索」の小節にあります。

既存の語の抽出を適用し、どれかの語を含む行をFTS5で集めます。そのうち、読取りScopeに属し、期間に入る行を候補にします。候補はすべて本文を読んで採点し、次の順に並べます。

1. 一番よく一致する文の中で見つかった検索語の割合が高い順
2. 発言日時の新しい順（発言日時がない行は保存時刻を使う）
3. `row_id` の大きい順

検索語のVectorと接続先が渡されたときは、意味で似ている候補も足します。読取りScopeに属し、期間に入る行のうち、その接続先のVectorを持つ行を読み、片ごとにcosineを計算します。`(cos+1)/2` で0〜1の似ている度合いに直し、その入力の片のうち一番高い値を使います。似ている度合いが下限（省略時は0.78）以上の入力を、意味で似ている候補にします。字句で一致した候補と合わせ、字句の順位と意味の順位をRRF（k=60）で合わせた値の高い順に並べ、同点は上の2と3の順にします。片方だけで候補になった入力は、その片方の順位だけで値を作ります。検索語のVectorは、呼び出し側が作って渡し、検索語は片に区切りません。 [現行の意味の候補の下限](../../memnive/crates/memnive/src/application/memory/search_items.rs#L256)

抜粋は、一致箇所を基準に保存本文の連続した範囲を最大1,000文字で返します。字句の一致がなく意味だけで候補になった入力は、一番似ている片の先頭を基準にします。

ヒットごとに、Scope ID・入力ID・話者（あれば）・発言日時（あれば）・保存時刻とそのタイムゾーン・Sourceタグ（あれば）と、抜粋を返します。抜粋は、本文と、開始と終わりの位置、本文全体の字数、前と後ろを省いたかどうかを持ちます。一致の割合も返し、検索語のVectorがあるときは似ている度合いも返します。`get` との違いは、本文が抜粋か全文かだけです。同点の順は今と変わります。今は片の鍵で決め、ここでは `row_id` で決めます。 [現行の字句照合と抜粋](../../memnive/crates/memnive-core/src/search.rs#L18) · [抜粋の文字数上限](../../memnive/crates/memnive-core/src/search.rs#L367) · [現行の並べ方](../../memnive/crates/memnive-core/src/retrieval.rs#L205)

`search` は、近い順の上位を、件数上限まで返します。続きのページはなく、cursorは持ちません。候補の数は、いつも結果に付けます。返った件数と比べれば、まだ先があるかが分かります。その先を見たいときは、条件を絞るか、`find` で漏れなく辿ります。採点の前に候補を絞る上限は、持ちません。語に一致した全件を採点するので、結果と候補の数は正確です。時間は、一致した件数に比例します。合成データで測ると、よくある語の検索は、Memory 8,000件のScopeで約0.09秒、40,000件で約0.5秒でした。実際のデータで遅いと分かったら、そのときに上限を入れます。今のWorkerは、並べた後の先頭1,000件までを続きのページで返すので、ここは今と変わります。 [現行の候補の上限](../../memnive/crates/memnive/src/application/memory/search_items.rs#L8)

同じ会話の前後の発言を読む操作は、最初の版には入れません。

### 保存

`SaveInput` のフィールドは `scope_id`、`speaker`、`body`、`occurred_at`、`source_tag`、`conversation_id`、`dedupe_key` の7つで、`scope_id` と `body` 以外は省略できます。`core` が入力IDを発行し、保存した時刻とタイムゾーンを `saved_at` と `saved_time_zone` に入れて、本文と索引を保存します。入力IDはトランザクションのコミット後に返します。

本文は分割せず、1〜1,048,576字を受け付けます。空白だけの本文も受け付けます。話者は1〜128字、Sourceタグは1〜500字で、空の文字列は拒みます。話者・本文・SourceタグにNUL文字（U+0000）があれば拒みます。SQLiteの `length()` はNUL文字のところで数えるのをやめるので、NUL文字を拒んで、Rustと `CHECK` の字数を揃えます。発言日時は0（1970年）以上です。字数はUnicodeのスカラー値で数えます。範囲を外れた保存は、`core` がRustで確かめて、項目ごとの専用のエラーで拒みます。スキーマにも同じ範囲の `CHECK` を書き、実装の誤りがあっても範囲外の行が入らないようにします。Scopeの名前と別名、Claimの本文、Topicの見出し、Entityの呼称と説明も、同じ理由で、NUL文字があればRustで拒みます。今のWorkerは同じ上限をUTF-16の単位で数えるので、Workerの検証を通った本文と話者は、必ずこの字数に収まります。今の契約はNUL文字を通すので、NUL文字を含む保存は、Workerの検証を通っても `core` が拒みます。 [現行の本文の上限](../../memnive/contracts/src/memory-write.ts#L16) · [現行の話者の上限](../../memnive/contracts/src/common.ts#L25)

保存・字句検索・`get` は、1件を分けずに1行で扱います。VectorやClaim抽出のように長さの上限がある用途は、その用途の上限で、本文をその場で区切ります。区切り方には今の分割の規則を使います。空行・文・単語・書記素の順に大きい境目を選び、片をつなぐと元の本文に戻ります。区切った片は、入力IDと文字の範囲で指します。 [現行の分割の規則](../../memnive/crates/memnive-core/src/memory_splitting.rs#L9)

重複判定キーは、同じScopeの中で照らし合わせます。同じScopeに同じキーの行があり、保存内容（話者・本文・発言日時・Sourceタグ・会話ID）が同じなら、保存せずに最初の入力IDを返します。保存内容が違えば、競合のエラーにします。別のScopeにある同じキーは照らし合わせず、別の入力として保存します。キーは入力と同じ行にあるので、`forget`・`delete_scope`・`clear_scope` で入力を消すとキーも消えます。消した後に同じキーで送り直された保存は、新しい入力として保存します。

`save_many` は `SaveInput` の一覧を1つのトランザクションで保存します。重複・競合・不正な入力はその入力だけを飛ばし、残りの入力は保存します。不正は、範囲を外れた値などで `save` なら拒む入力で、その理由も返します。知らないScope IDの入力も、不正として、その入力だけを飛ばします。結果は入力ごとに、保存したものは新しい入力ID、重複したものは最初の入力IDを返し、競合したものと不正なものは入力IDを返しません。同じ一覧の中で同じキーが2回出たときは、後の方を前の方との重複か競合として扱います。

### 取得

Scope IDと入力IDの両方が一致する行から、検索の抜粋に対応する保存本文の全文を返します。そのScopeに対象の行がなければ未取得として扱います。別のScopeにある行と、存在しない行は、同じ未取得として返し、区別できる情報を返しません。本文が大きくても、`get` は常に全文を返します。

知識は `get_knowledge` で取得します。Scope ID・種類・ID・記録時点を渡すと、その時点で見える記録を返します。Claimは本文・位置付け・期間・根拠の区間、Topicは見出し・分類・所属Claim、Entityは呼称・説明・関係するClaim・その記録時点のプロフィールです。Claimの根拠とTopicの所属Claimは、保存した順で返します。Topicの所属Claimは、本文と一緒に返します。これが、Topicの本文です。Entityの関係するClaimと、プロフィールのメンバーは、作られた順で返します。別のScopeの記録・存在しない記録・その時点で見えない記録は、同じ未取得として返します。

### 削除

`forget` は書込みScopeの中で、指定された入力IDの行を消します。そのScopeにない入力IDは飛ばし、消した入力IDだけを返します。同じ入力IDが重ねて渡されたら、1回分として扱い、消した入力IDを、渡された順に1回ずつ返します。送り直してもDBの状態は変わらず、返る一覧は空になります。`delete_scope` は書込みScopeの行をすべて消し、Scopeそのもの（名前・別名）と、そのScopeのLLMの使用量の記録も消します。どちらも、原文（本文の行・語の写しと索引・すべての接続先のVectorと失敗の印・抽出の位置）と、その原文から作った知識を、1つのトランザクションで消し、墓標などの記録は残しません。消した後の `get` は、存在しない行と同じく未取得になります。

`forget` は、消すMemoryから作った知識を、行ごと消します。消す範囲は、根拠からたどって決めます。

- **Claim**: 消すMemoryを根拠（`claim_evidence`）に1つでも持つClaimです。本文・根拠・時刻・Vectorと失敗の印・索引と、Topicへの所属、Entityとの関係、そのClaimを端にする訂正・撤回の候補の組と判断を消します。
- **Entity**: 消すClaimと同じ組のEntityのすべてです。呼称・説明・Vectorと失敗の印・索引と、Claimとの関係、そのEntityを端にする同一性判断を消します。
- **共通プロフィール**: 消すEntityをメンバーに持つプロフィールです。名前・説明・索引・メンバーを消します。
- **Topic**: 消すClaimと同じ組のTopicのすべてです。Topicの行・見出し・所属・索引を消します。
- **進行中の抽出**: 消すMemoryのまとまりで抽出が進行中なら、消すMemoryと関係のない部分も含めて、すべて捨てます。途中の状態（`extraction_draft`・`extraction_carryover`）と、そのまとまりの非公開のClaim・Topic・Entity・組を消します。いつもの抽出が、「済んだ」の印のないMemoryから、最初からやり直します。捨てた後に、そのまとまりに未抽出のMemoryが残っていれば、会話の作り直しと同じく、空の途中の状態を新しい乱数のIDで作ります。捨てる前に準備した札が、後からまた通らないようにするためです。未抽出のMemoryが残っていなければ、作りません。作ると、仕事のない範囲を持つ途中の状態が残り、後から保存されたMemoryを読めなくなるからです。このとき、捨てる前の札は、その範囲に未抽出のMemoryがないので、どのみち通りません。そのまとまりの `plan` と `contents` の失敗の印（`llm_failure`）も外します。入力が変わったので、もう一度試せるようにするためです。抽出が進行中でなくても、消すMemoryのまとまりの `plan` と `contents` の失敗の印は、同じ理由で外します。

TopicとEntityは、組のClaimをまとめてLLMに渡して作ります。見出し・呼称・説明が、所属や関係のないClaimの内容を写していることがあるので、組のTopicとEntityをすべて消します。

公開済みの記録は、上の範囲で消します。同じ組のほかのClaimは、消すMemoryを根拠に持たなければ、IDと、Claimどうしの訂正・撤回の判断を保ちます。LLMには今と同じく、主張の解釈に使った文脈のMemoryも根拠に含めさせるので、根拠が消すClaimの範囲を決めます。消した知識は、過去の `knownAt` でも戻りません。Claimが残った組には、同じトランザクションで作り直しの印を付け、残ったClaimからTopicとEntityを作り直します（「作り直し」の小節）。印を付け直すときは、その組の失敗の印も外します。Claimが1件も残らなかった組は、組ごと消します。組を消すときは、その組の作り直しの印と、`contents` の失敗の印も消します。原文は読み直しません。

`delete_scope` は、Scopeの次の行をすべて消します。`clear_scope` は、このうち「Scope」の3つの表を残して、ほかをすべて消します。Scopeが残るので、LLMの使用量の記録も残ります。

削除の時間は、Memory 1件あたり約1ミリ秒です。全文索引から語を1つずつ取り除く時間で、Memory 40,000件のScopeでは約42秒かかります。その間、ほかのScopeの書込みを待たせないように、どちらの操作も、短い書込みを1回だけ行って戻り、中身は専用のスレッドが後から消します。

- **`delete_scope`**: Scopeの名前をNULLにし、別名を消します。名前のないScopeは、消している途中のScopeです。この書込みが確定した時点から、すべての操作が、このScopeを知らないScopeとして拒みます。同じ名前・同じ別名のScopeは、すぐに作れます。
- **`clear_scope`**: 名前のない新しいScope（隠しScope）を作り、原文と知識の持ち主を、そのScopeに付け替えます。付け替えるのは、`scope_id` を持つ `memory_input`・`section`・`claim`・`topic`・`entity`・`entity_profile` の行です。ほかの行は、これらの行から行番号でたどるので、一緒に移ります。途中の状態と印（`extraction_draft`・`extraction_carryover`・`llm_failure`）は、小さいので、この書込みの中で消します。元のScopeは、この書込みが確定した時点で空になり、拒まずにそのまま使えます。隠しScopeのIDは外に出しません。
- どちらも、その時点でScopeにあったMemoryの件数を返します。
- 入力IDや知識のIDだけで記録を指す操作（`save_vectors` など）と、Scopeをまたいで集計する操作は、名前のないScopeの記録を、ない記録として扱います。

専用のスレッドは、名前のないScopeを1つずつ選び、その行を、小さな書込み（記録100件ほど）に分けて消します。書込みと書込みの間に、待っているほかの書込みを先に通します。消す順は、1回で消すときと同じです。最後に、LLMの使用量の記録とScopeの行を消します。名前のないScopeは、どの操作からも読めないので、この書込みは、読取りの読み直し（下の段落）を起こしません。

名前がNULLであることがDBに残るので、途中で `core` を閉じても、異常終了しても、次に開いたときに、スレッドが続きから消します。閉じるときは、スレッドが実行中の書込みを取り消して止まるのを待ちます。`pending_scope_deletions` は、名前のないScopeの数を返します。0なら、消し残しはありません。

消した中身がファイルから消え切るのは、スレッドがそのScopeを消し終え、WALの切り詰めが通った時点です。それまでは、どの操作からも読めませんが、ファイルの中には残ります。その間に作ったバックアップにも残ります。バックアップを復元して開くと、スレッドが続きから消します。

- **原文**: `memory_input`・`memory_fts`・`memory_vector`・`vector_failure`・`extraction_done`
- **知識**: 組（`section`）、Claim（`claim`・`claim_evidence`・`claim_time`）、Topic（`topic`・`topic_member`）、Entity（`entity`・`entity_claim`）、候補の組（`entity_candidate`・`claim_candidate`）、判断（`entity_judgment`・`claim_judgment`）、共通プロフィール（`entity_profile`・`entity_profile_member`）、知識の索引（`knowledge_text`・`knowledge_fts`）、知識のVectorと失敗の印（`claim_vector`・`entity_vector`・`claim_vector_failure`・`entity_vector_failure`）
- **途中の状態と印**: `extraction_draft`・`extraction_carryover`・`section_rebuild`・`llm_failure`
- **Scope**: `llm_usage`・`scope_alias`・`scope`

`forget`・`delete_scope`・`clear_scope` は、外部キーに反しないように、指す側の行から先に消します。

消した原文と知識がファイルに残らないように、`core` は接続で常に `PRAGMA secure_delete = ON` にし、`memory_fts` と `knowledge_fts` の両方でFTS5の `secure-delete` を有効にします。

`core` は、読取りの結果を返す直前に、その読取りの間に削除が確定していないかを確かめます。確定していたら、削除の後の状態で読み直します。対象は、`find`・`search`・`get`・`get_knowledge`・`export_memories` と、Vectorの不足の一覧やLLMの入力を返す操作です。読み直しは `core` の中で行い、呼び出し側には見えません。実行中の読取りは止めません。確認と削除の確定の間に、排他は置きません。確認より前に確定した削除は、必ず反映されます。確認を終えた直後に確定した削除は、その読取りには反映されず、削除の成功の直後に、消した内容を返すことがあります。`core` が返し終えた結果を持ち越さないのは、Workerの役目です。`delete_scope`・`clear_scope` の最初の書込みと、`delete_vectors`・作り直しで知識を消すときも、同じ扱いです。

削除を確定した後は `wal_checkpoint(TRUNCATE)` を行います。消した内容がファイルから消えるのは、この切り詰めが通った時点です。読取りやバックアップの実行中で切り詰められなくても、削除は成功として返します。`core` は切り詰め待ちを覚えておき、読取りが終わったとき・次の書込みの後・閉じるときに試し直します。異常終了に備えて、DBを開くときにも必ず切り詰めます。

### 書き出し（JSONL）

`export_memories` は、ScopeのMemoryを、すべての属性と全文で、`row_id` の順にページで返します。1ページの件数上限は1〜100です。JSONLの行・ヘッダ・フッタのHashは、Workerが作ります。JSONLが運ぶのはMemoryだけで、Claim・Topic・Entity・判断・Vectorは運ばず、取込先で作り直します。`core` の版をまたいで会話記録を持っていく手段はJSONLだけなので、知識の形が版で変わっても困らないようにするためです。取り込むとき、Workerは元の入力IDから重複判定キーを作り、取り込み直しても重ならないようにします。会話IDも運ぶので、取り込んだ先でも、同じ会話の原文が1つのまとまりとして抽出されます。 [現行の移出入](../../memnive/docs/memory-knowledge-graph-architecture.md#移出入)

### バックアップ

`backup` は、SQLiteのバックアップの仕組みで、DB全体の写しを指定したパスに作ります。開いたまま作れ、写しのファイルも本人だけの権限で作ります。写しは、WALを伴わない1つのファイルです。一時の名前で作り終えてから、ハードリンクで宛先の名前を付けるので、書きかけのファイルは、宛先の名前では見えません。宛先に既にファイルがあるときと、宛先の隣にSQLiteの残り（`-journal`・`-wal`・`-shm`）があるときは、専用のエラーで拒みます。ハードリンクを使えないファイルシステムには、直接は作れません。復元は、`Core::restore(db_path, backup_path)` で行い、DBを開いていないときに呼びます。ロックを取り、写しを、DBと同じフォルダの一時ファイルに、本人だけの権限で写します。一時ファイルで、種類の印とSQLiteの整合性の検査を確かめ、復元の回数と最後の記録の時刻を書き換えます。それが済んでから、古いDBのWALを切り詰めます。ロックを知らない接続が読んでいて切り詰めきれないときは、何も変えずに「使用中」で中止します。切り詰めた後に、残った `-journal`・`-wal`・`-shm` を消してから、一時ファイルを古いDBと入れ替えます。古いWALを、復元したDBに当てはめないためです。入れ替える前に失敗しても、元のDBが残ります。復元の回数は、元のDBと写しの大きい方より1つ進めます。復元の前に配った `find` のcursorを、復元の後に使えないようにするためです。古い写しに戻すと `row_id` が巻き戻り、復元の後に保存した行が、古いcursorの範囲に入るためです。最後の記録の時刻も、元のDBと写しの大きい方にします。復元の後の書込みが、復元の前に固定した記録時点より後の時刻になるようにするためです。その後、`Core::open` で開きます。知識とVectorも一緒に戻ります。忘却の記録を残さないので、復元すると、バックアップの後に忘却したものも戻ります。写しは、作ったときと同じスキーマの `core` でしか使えません。

## Vector

`core` は、本文を接続先の長さで区切り、片ごとにVectorを持ちます。1つのMemoryの片は、すべてそろえて、まとめて保存します。途中まで保存した状態はありません。MemoryのVectorが今の接続先で作られているかは、そのMemoryのVectorの行があるかどうかで決まり、本文を読みません。Vectorの行は、片の文字の範囲を持ちます。区切りの規則が後から変わっても、保存済みのVectorは自分の範囲を持つので、片とずれません。知識のVectorも同じ形です。作業の予約やリースのようなJobの表は持ちません。

Vectorは、片ごとに `memory_vector` の1行に、float32（リトルエンディアン）のBLOBで保存します。SQLiteの拡張は読み込みません。接続先の次元と最大の字数は `vector_target` に、失敗の印は `vector_failure` に持ちます。検索では、候補のVectorを読んで、Rustでcosineを計算します。 [現行の似ている度合いの計算](../../memnive/crates/memnive/src/application/memory/vector.rs#L11)

`core` は、今の接続先でVectorのないMemoryを数件ずつ選び、そのすべての片を、入力ID・片の番号・片の範囲・片の本文で返します。一度に返す件数の上限は1〜100です。1つの書記素が接続先の最大の字数を超えていて区切れないMemoryは、片を付けずに、「区切れない」の印を付けて返します。一覧は止めません。Workerは、そのMemoryに失敗の印を付けて、一覧から外します。EmbeddingのAPIは、呼び出し側（Workerや組み込み側）が呼び、1つのMemoryのすべての片のVectorを、片の番号を付けて、まとめて `core` に渡します。渡す順は問いません。`core` は、そのMemoryがまだあり、渡された片の番号が、その接続先の区切りの番号と、抜けも重なりもなく合い、どのVectorの長さも接続先の次元と合うときだけ、まとめて保存します。1つでも合わなければ、そのMemoryの片は保存しません。有限でない値を含むVectorと、長さ（ノルム）が0のVectorは、cosineを計算できないので拒みます。保存済みのMemoryのVectorは書き換えません。もう一度届いたら、保存せずに「保存済み」を返します。Vectorを保存できたMemoryに失敗の印が付いていたら、同じトランザクションで外します。作り直すときは、`delete_vectors` で消してから保存し直します。`core` はネットワークと認証情報を持ちません。

接続先は、呼び出し側が作る32バイトの識別子と、次元と、1つのVectorに入れる最大の字数で表します。識別子に何を含めるか（たとえば、エンドポイント・モデル・次元・前処理の版のSHA-256）はWorkerが決め、`core` は中身を解釈しません。最大の字数は、モデルの入力の上限を知っているWorkerが決めます。次元と最大の字数は、その識別子が最初に使われたときに固定し、違う値で渡されたら拒みます。片の境目が変わらないので、作ったVectorと片が食い違いません。似ているかの計算は、常にcosineです。検索では、その入力の片のうち一番似ている片の値を使い、その片を抜粋の場所にも使えます。

`core` は「今の接続先」を持ちません。足りないMemoryの一覧・Vectorの保存・検索のたびに、呼び出し側が接続先を渡します。接続先を変えた後に、古い接続先で作ったVectorが届いても、古い接続先のVectorとして保存されるだけで、新しい接続先の検索には混ざりません。

接続先を変えても、前の接続先のVectorは残します。同じ接続先に戻せば、そのまま使えます。`delete_vectors` は、指定した接続先のVectorを、すべてのScopeから消します。接続先の登録（`vector_target`）も消すので、同じ識別子を次に使うときは、次元と最大の字数を新しく登録し直します。いつ消すかはWorkerが決めます。消したVectorの跡は、本文と同じく `secure_delete` で上書きします。Memoryを `forget`・`delete_scope`・`clear_scope` で消すときは、すべての接続先のVectorと失敗の印を一緒に消します。

特定のMemoryだけEmbeddingを作れないときは、Workerがそう判断して、`mark_vector_failed` で接続先・入力IDの印を付けます。理由は保存しません。なぜ諦めたかは、Workerが自分の記録に残します。接続先がまだ登録されていなければ、このときに登録します。接続先は、最初のVectorの保存か、最初の失敗の印で登録されます。足りないMemoryの一覧は、その接続先で印の付いたMemoryを除きます。`clear_vector_failures` は、指定した接続先の印をすべて外し、それらのMemoryを再び一覧に戻します。`core` は失敗の回数や次に試す時刻を持ちません。通信の失敗や混雑のような一時的な失敗には印を付けず、呼び出し側が時間を置いて試し直します。`delete_vectors` で接続先のVectorを消すときは、その接続先の印も一緒に消します。

## LLM

Claim・Topic・Entityを作るときの生成LLMのAPIは、Vectorと同じく呼び出し側（Workerや組み込み側）が呼びます。`core` は、ネットワーク・認証情報・CLIの子プロセスを持ちません。

`core` は、段階ごとに、まだ処理していないものをデータから判定し、LLMに渡すものをすべて返します。段階ごとの指示文（プロンプト）、簡易IDを付けた入力の本文（今と同じ規則で整形したMarkdown）、応答のSchema（JSON Schema）の3つです。プロンプトと応答のSchemaは `core` が持ち、呼び出し側は差し替えられません。プロンプトは、入力のどのIDを使って、どの項目を返すかを指示する文なので、入力の形・応答の形・検証と、必ず一緒に変わるためです。応答の形は、`core` が持つ段階ごとのSchemaが正で、5つの段階のどれも、根はオブジェクトです。Schemaで表せない条件（UTF-8のバイト数の上限、入力にある簡易IDだけを指すこと、重なりがないこと）は、`core` が保存のときに確かめ、合わない応答は不正として保存しません。応答を受け取ると、`core` がSchemaと参照を検証し、簡易IDを永続IDに戻して保存します。構造のある入力は `core` の中だけで使い、外には返しません。入力が上限に収まるかは、指示文・入力の本文・応答のSchemaの、UTF-8のバイト数の合計で判定します。Providerごとの要求の組み立て・呼出し・やり直しの判断は、呼び出し側の役目です。呼び出し側は、Providerの包み（JSONの枠など）の分を引いた上限を渡し、`core` が返した3つをProviderの形に包んで送り、返ってきた文字列を、そのまま `core` に渡します。今は、プロンプトと応答のSchemaをWorkerが持つので、ここは今と変わります。Jobの表は持ちません。 [現行のプロンプト](../../memnive/crates/memnive/assets/prompts) · [現行の応答のSchema](../../memnive/contracts/src/temporal-topics.ts)

作業の段階は、Claim抽出（`plan`）・Topic・Entity作成（`contents`）・同一性判断（`entity`）・共通プロフィール（`profile`）・訂正と撤回の調査（`claim`）の5つです。今の計測の名前と同じで、段階ごとにプロンプトが1つ決まります。`list_llm_work` が未処理の対象を返し、`prepare_llm_input` が指示文・入力の本文・応答のSchema・準備の札を返し、`save_llm_response` が札と応答を受け取って、検証して保存します。会話は、途中の状態が示す段階の一覧に出ます。途中の状態がない会話と、読んでいる途中の会話は、未抽出のMemoryがあれば `plan` の一覧に出ます。読み終えた会話は、公開するまで `contents` の一覧に出ます。`contents` の一覧は、忘却の後に作り直しの印が付いた組も返します。一覧が返す対象の鍵は、そのまま `prepare_llm_input` と `record_llm_usage` に渡せます。一度に返す件数の上限は1〜100です。`plan` の一覧は、渡されたScopeをまたいで、最初の未処理のMemoryが古い会話から返します。待つ長さを過ぎた会話が、先に並びます。失敗の印と使用量の記録も、同じ5つの段階で持ちます。 [現行のLLMの呼出し](../../memnive/docs/knowledge-graph-llm-execution.md)

Claim抽出が済んだかどうかは、Memoryごとの「済んだ」の印（`extraction_done`）で決めます。印は、まとまりを公開するときに、その回に読んだMemoryのすべてに付けます。Claimが0件でも同じです。保存を分けないので、長いMemoryは何回かに分けて抽出します。途中の読んだ位置（Memoryと文字の位置）は、公開前の途中の状態が持ちます。モデルやプロンプトを変えても、済んだMemoryは作り直しません。作り直したいときは、明示の作り直しで読み直します（「作り直し」の小節）。 [再設計で決めた抽出の完了の記録](../../memnive/docs/issues/write-read-redesign.md#cの処理の記録の細部)

Claim抽出より後の段階も、今と同じ考え方にします。Topic・Entity作成は、抽出と同じく作り直しません。同一性判断と、訂正と撤回の調査は、比べた組ごとにプロンプトの指紋を持ち、指紋が変われば、比べ直します。比べるClaimとEntityは、公開した後に変わらないので、入力の指紋は持ちません。共通プロフィールは、メンバーが変わるので、入力の指紋を持ち、プロンプトの指紋もそこに含めます。プロンプトの指紋は、`core` が、その段階の指示文と応答のSchemaから作ります。`core` を新しくしてプロンプトが変わると、指紋も変わります。未処理の一覧には、プロンプトの指紋もVectorの接続先も渡しません。候補は、Vectorを保存したときに決まっているからです。`core` は、指紋の違う判断も、未処理として返します。印は、知識グラフの「判断」の小節にある判断の記録です。 [現行のプロンプトを変えたときの動作](../../memnive/docs/knowledge-graph-llm-execution.md#プロンプトschemaを変えたとき)

Claim抽出は、同じScope・同じ会話のMemoryを1つのまとまりとし、発言日時（なければ保存時刻）と `row_id` の順に読みます。会話IDは保存の任意の項目で、抽出のまとまりにだけ使い、前後の発言を読む操作には使いません。会話IDに、同じScopeの既存の入力IDと同じ値を渡した保存は拒みます。会話のまとまりと、会話IDのないMemoryのまとまりが、同じIDで重ならないようにするためです。会話IDのないMemoryは、1件で1つのまとまりです。

1回の抽出が読む範囲は、最初の準備のときに固定します。最初の準備は、そのときの最大の `row_id` を、準備の札に入れて返します。最初の応答を保存するときに、札の値で途中の状態を作り、その回は、`row_id` がそれ以下の未処理のMemoryだけを読みます。準備は、読むだけの操作のままです。会話の作り直しの後は、作り直しが作った空の途中の状態が、読む範囲を持ちます（「作り直し」の小節）。行は書き換えないので、読む集合と順は途中で変わりません。後から保存されたMemoryは、ただの未抽出のMemoryとして残り、発言日時が古くても、公開の後の次の回が読みます。次の回は、その回に出たClaimだけでTopicとEntityを作り、前の回のTopicとEntityは変えません。同じ対象のEntityは、別の会話と同じく、公開後の同一性判断で結び付けます。

1つのまとまりを何回かに分けて抽出するときは、`core` が、まとまりごとに読んだ位置・持ち越すMemory・非公開のClaimを途中の状態として持ち、次の準備はそこから続けます。持ち越すMemoryは、次の入力の前に並べます。応答が指定した持ち越しが大きく、次の入力に、持ち越しと次のMemoryが収まらなくなるときは、今と同じく、その応答を不正として保存しません。全部読み終えたら、Topic・Entity作成の入力を返します。Claimが多くて1回で送れないときは、今と同じく、先頭から収まるだけのClaimを1グループにして送り、残りは次の回に送ります。途中の状態が、どのClaimまで送ったかを持ちます。一緒に送ったClaimが、1つの組になります（「知識グラフ」の節）。別の組の同じ対象のEntityは統合せず、公開後の同一性判断に回します。すべてのグループの応答を保存したら、まとまりのClaim・Topic・Entityをまとめて公開します。Claimが0件のときは、Topic・Entity作成を呼ばずに公開します。公開するまで、途中の知識は検索に出ません。途中の状態はJobではなくデータで、リースや再試行の回数は持ちません。 [現行の抽出の続き](../../memnive/docs/knowledge-graph-llm-execution.md#検証と後続処理)

`core` は、抽出を始める時機を期限として保存しません。未処理のまとまりごとに、最初の未処理のMemoryの保存時刻を返します。Workerは、待つ長さ（今は24時間）や、待たずに始めるかを決めて、準備を頼みます。 [現行の生成の期限](../../memnive/docs/memory-knowledge-graph-architecture.md)

`core` は準備した入力を記録せず、入力と一緒に準備の札を返します。札は、作業の段階・対象・入力の上限・入力の指紋を持ちます。最初の `plan` の札は、読む範囲も持ちます。`core` は、札だけで同じ入力を作り直せます。入力が、渡された入力の上限に収まらないときは、`prepare_llm_input` は入力を作らず、収まらないことと準備の札を返します。Workerは、上限を大きくして呼び直すか、その札で失敗の印を付けます。一覧を取った後に対象がなくなっていたとき（忘却された、もう公開された、など）は、エラーにせず、「対象なし」を返します。応答の保存と失敗の印は、この札を受け取ります。札が今のデータと合わなければ、応答を保存せず、失敗の印も付けません。指紋には、MemoryのIDと内容のハッシュ、読む位置、途中の状態のIDと版、プロンプトの指紋を含めます。応答は指紋と一緒に渡してもらい、`core` が今のデータから指紋を作り直して比べます。違えば「古くなった」として何も保存せず、呼び出し側は準備し直します。準備から応答までの間にMemoryが忘却されれば指紋が変わるので、そのMemoryから作った知識は公開されません。同じまとまりに2つの応答が届いても、最初の保存で途中の状態の版が進むので、後の方は拒まれます。途中の状態には、作るたびに乱数のIDを付けます。消して作り直すとIDが変わるので、前の状態に対する応答も拒まれます。簡易IDの対応は、同じ入力から同じ規則で作り直せるので、記録しません。Memoryを消すときは、そのMemoryを含む途中の状態も、同じトランザクションで消します。 [現行の準備後の照合](../../memnive/docs/knowledge-graph-llm-execution.md#入力上限と理由コード)

応答がSchemaや参照に合わず、同じまとまりで何度も失敗するときは、Vectorと同じく、Workerがそう判断して、`mark_llm_failed` で、そのまとまりに失敗の印を付けます。理由は保存しません。未処理の一覧は、印の付いたまとまりを除き、`clear_llm_failures` で戻します。応答を保存できたときは、その対象の失敗の印を、同じトランザクションで外します。`core` は失敗の回数や次に試す時刻を持たず、何回で印を付けるかはWorkerが決めます。忘却や作り直しで消えたClaim・Entityを対象にした `entity`・`profile`・`claim` の印は、消さずに残ります。行番号は使い回さないので、残った印が別の対象を隠すことはなく、`clear_llm_failures` が返す件数に入るだけです。Scopeを消すときに、一緒に消えます。

LLMの使用量は、`core` が記録します。Workerは、LLMを呼ぶたびに、成功も失敗も、作業の段階・Scope・まとまり・Provider・モデル・開始時刻・かかった時間・入力と出力の量・結果（失敗のときは理由）を `record_llm_usage` で渡します。本文は記録しません。Workerは呼出しごとにIDを付けて渡し、同じIDの再送は、記録せずに成功を返します。`llm_usage` は、Scopeと期間を指定して、作業の段階・モデル・結果ごとの集計を返します。期間は `find`・`search` と同じ扱いで、開始が終わり以降の期間は拒みます。

```sql
CREATE TABLE llm_usage (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    call_id BLOB NOT NULL UNIQUE CHECK (length(call_id) = 16),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    stage TEXT NOT NULL CHECK (stage IN ('plan', 'contents', 'entity', 'profile', 'claim')),
    target_key BLOB NOT NULL CHECK (length(target_key) = 32),
    provider_id TEXT NOT NULL CHECK (length(provider_id) BETWEEN 1 AND 256),
    model_id TEXT NOT NULL CHECK (length(model_id) BETWEEN 1 AND 256),
    started_at INTEGER NOT NULL CHECK (started_at >= 0),
    duration_ms INTEGER NOT NULL CHECK (duration_ms >= 0),
    result TEXT NOT NULL CHECK (result IN ('completed', 'failed')),
    failure_reason TEXT CHECK (failure_reason IS NULL
        OR length(failure_reason) BETWEEN 1 AND 64),
    input_tokens INTEGER CHECK (input_tokens >= 0),
    output_tokens INTEGER CHECK (output_tokens >= 0),
    cached_input_tokens INTEGER CHECK (cached_input_tokens >= 0),
    reasoning_output_tokens INTEGER CHECK (reasoning_output_tokens >= 0),
    CHECK ((result = 'failed') = (failure_reason IS NOT NULL))
) STRICT;

CREATE INDEX llm_usage_by_scope ON llm_usage(scope_id, started_at);
```

使用量は、呼出し1回を1行にし、今の呼出しの記録に合わせた量を持ちます。`stage` は、今の記録が持つ段階のうち、知識グラフの5つの作業の段階です（今の名前から `temporal-` を外したもの）。Token数はProviderが返さなければ `NULL` です。今の記録が持つ合計のToken数は持たず、入力と出力から導きます。 [現行のLLMの呼出しの記録](../../memnive/contracts/schema.sql#L309)

## 知識グラフ

Claim・Topic・Entityと、同一性・訂正・撤回の判断は、Scopeの中で完結します。

公開したClaim・Topic・Entityの本文・根拠・関係は、後から書き換えません。訂正・撤回・同一性・共通プロフィールは、元の記録を指す別の記録で表します。忘却と作り直しでは、書き換えずに記録ごと消します（「削除」と「作り直し」の小節）。

Claim・Topic・Entityは、公開した時刻（`known_from`）だけを持ちます。閉じた履歴と版は持ちません。消すか、消して作り直すだけだからです。判断と共通プロフィールは、記録時点の履歴（`known_from`・`known_to`）を持ちます。今はTopicの版も履歴を持つので、ここは今と変わります。 [現行の別々に管理する履歴](../../memnive/docs/memory-knowledge-graph-architecture.md#別々に管理する履歴)

Claimの根拠は、Claim抽出でChunkに入れた区切り（MemoryのIDと文字の範囲）を、引用の順に持ちます。Memoryはなるべく分けません。Chunkには丸ごと入るMemoryだけを入れ、残りの予算に入らないMemoryは次のChunkに回します。1件だけで上限を超えるMemoryに限って、今の分割の規則で区切ります。分けずに入れたMemoryは、範囲が全体になります。 [現行のChunkの組み立て](../../memnive/crates/memnive/src/sqlite/topics/temporal/extraction.rs#L272)

Topic・Entity作成に一緒に送ったClaimを、組と呼びます。ふつうは1回の抽出で出たClaimの全部で、多くて分けて送ったときは、そのグループです。TopicとEntityは、組の中のClaimだけを結びます。組は `section` の1行で、Claim・Topic・Entityが指します。忘却の後は、組の単位でTopicとEntityを作り直します（「作り直し」の小節）。

```sql
CREATE TABLE section (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    group_id BLOB NOT NULL CHECK (length(group_id) = 16)
) STRICT;

CREATE INDEX section_by_group ON section(scope_id, group_id);
```

### Claim

Claimは、本文・位置付け・適用期間・発生時刻・根拠を持ちます。

- **本文**: 1つの主張です。対象・条件・例外・誰が言ったか・不確かさ・設定値・承認や実施の経緯は、本文の中に書きます。上限は16KiBです。今の64KiBから下げます。今と同じ入力の上限（65,536バイト）で、2つのClaimを1回の要求で比べられるようにするためです。
- **位置付け**: 主張（`asserted`）・提案（`proposed`）・予定（`planned`）・承認（`approved`）・実施（`performed`）・撤回（`withdrawn`）・未確認（`unconfirmed`）のどれかか、分類できなければなしです。値の違いや新しさだけで、訂正や矛盾とは決めません。
- **適用期間**: 内容が当てはまる期間で、開始を含み終わりを含みません。開始と終わりの境界は、不明・無期限・絶対（日付か日時）・相対のどれかです。相対の境界は、基準のMemoryと日数に加えて、保存のときに解決した日時も持ちます。解決には基準のMemoryの発言日時と `saved_time_zone` を使い、発言日時がなければ不明のままにします。1日より細かい相対の表現は本文に残し、境界にはしません。Claimは書き換えないので、解決した日時も変わりません。
- **発生時刻**: 出来事が起きた日や時間帯で、開始・終わり・基準のMemoryを持ちます。特定できなければなしです。日付だけのときは、基準のMemoryの `saved_time_zone` を使います。

[現行の時間と位置付け](../../memnive/docs/memory-knowledge-graph-architecture.md#時間と位置付け) · [現行の時間の境界のSchema](../../memnive/contracts/src/temporal-topics.ts#L14) · [現行のClaimの応答Schema](../../memnive/contracts/src/temporal-topics.ts#L38)

```sql
CREATE TABLE claim (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    claim_id BLOB NOT NULL UNIQUE CHECK (length(claim_id) = 16),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    group_id BLOB NOT NULL CHECK (length(group_id) = 16),
    section_row_id INTEGER REFERENCES section(row_id),
    text TEXT NOT NULL CHECK (length(CAST(text AS BLOB)) BETWEEN 1 AND 16384),
    position TEXT CHECK (position IN ('asserted', 'proposed', 'planned',
        'approved', 'performed', 'withdrawn', 'unconfirmed')),
    known_from INTEGER CHECK (known_from IS NULL OR known_from >= 0),
    CHECK (known_from IS NULL OR section_row_id IS NOT NULL)
) STRICT;

CREATE TABLE claim_evidence (
    claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    position INTEGER NOT NULL CHECK (position >= 0),
    input_row_id INTEGER NOT NULL REFERENCES memory_input(row_id),
    start_char INTEGER NOT NULL CHECK (start_char >= 0),
    end_char INTEGER NOT NULL CHECK (end_char > start_char),
    PRIMARY KEY (claim_row_id, position)
) STRICT, WITHOUT ROWID;

CREATE INDEX claim_evidence_by_input ON claim_evidence(input_row_id);
CREATE INDEX claim_by_section ON claim(section_row_id);
CREATE INDEX claim_by_group ON claim(scope_id, group_id);

CREATE TABLE claim_time (
    claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    axis TEXT NOT NULL CHECK (axis IN
        ('valid_from', 'valid_to', 'occurred_from', 'occurred_to')),
    kind TEXT NOT NULL CHECK (kind IN ('unknown', 'unbounded', 'absolute', 'relative')),
    value TEXT,
    basis_position INTEGER,
    offset_days INTEGER,
    resolved_at INTEGER,
    PRIMARY KEY (claim_row_id, axis),
    FOREIGN KEY (claim_row_id, basis_position)
        REFERENCES claim_evidence(claim_row_id, position),
    CHECK ((kind = 'absolute') = (value IS NOT NULL)),
    CHECK ((kind = 'relative') = (offset_days IS NOT NULL)),
    CHECK (kind <> 'relative' OR basis_position IS NOT NULL),
    CHECK (kind IN ('absolute', 'relative')
        OR (basis_position IS NULL AND resolved_at IS NULL))
) STRICT, WITHOUT ROWID;

CREATE INDEX claim_time_by_basis ON claim_time(claim_row_id, basis_position);
```

`group_id` は抽出のまとまりで、会話IDがあれば会話ID、なければ入力IDです。Scopeと組み合わせて使い、まとまりの表は作りません。`section_row_id` は、Topic・Entity作成に一緒に送った組です。送る前の抽出の途中のClaimは `NULL` で、公開したClaimは必ず1つの組に属します。`known_from` は公開した時刻で、`NULL` の行は抽出の途中の非公開のClaimです。検索は `known_from` のある行だけを読み、公開は `known_from` を入れるだけです。Claimは閉じません。忘却と作り直しでは、行ごと消します。LLMの応答のClaimが本文の上限を超えたら、その応答を不正として保存しません。`claim_evidence` は根拠を引用の順に、入力と文字の範囲で持ちます。`claim_time` は適用期間と発生時刻の境界4つを1つの表で持ち、`resolved_at` は解決した日時（UTCミリ秒、解決できなければ `NULL`）、`basis_position` は基準にした根拠の番号です。発生時刻が特定できないClaimは、`occurred_*` の行を持ちません。根拠が同じScopeのMemoryを指すことと、文字の範囲が本文の長さに収まることは、表をまたぐ確かめなので、`CHECK` ではなくRustで行います。

### Topic

Topicは、Claimの組の中で、関連するClaimを見出し付きでまとめます。別の組のTopicとは、同じ会話の中でも統合しません。同じ対象が別の組に出たときは、Entityの同一性判断で結び付けます。

Topicが保存するのは、見出し・分類（出来事 `episodic`・事実 `semantic`・手順 `procedural`）・順序付きの所属Claimだけです。1つのClaimは0件以上のTopicに属します。Topicの本文・根拠・関わるEntityは、読むときに所属Claimから導きます。本文は所属Claimの本文をつないだもので、Claimにないことは本文に入りません。

Topicは、公開した後は変えません。版と状態は持ちません。忘却と作り直しでは、Topicを消して作り直すので、Topic IDは変わります。固定参照は、Topic IDで指します。 [現行のTopic・Entity作成](../../memnive/docs/knowledge-graph-llm-execution.md#2-topicentity作成)

```sql
CREATE TABLE topic (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    topic_id BLOB NOT NULL UNIQUE CHECK (length(topic_id) = 16),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    section_row_id INTEGER NOT NULL REFERENCES section(row_id),
    title TEXT NOT NULL CHECK (length(title) BETWEEN 1 AND 512),
    category TEXT NOT NULL CHECK (category IN ('episodic', 'semantic', 'procedural')),
    known_from INTEGER CHECK (known_from IS NULL OR known_from >= 0)
) STRICT;

CREATE INDEX topic_by_section ON topic(section_row_id);
CREATE INDEX topic_by_scope ON topic(scope_id);

CREATE TABLE topic_member (
    topic_row_id INTEGER NOT NULL REFERENCES topic(row_id),
    position INTEGER NOT NULL CHECK (position >= 0),
    claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    PRIMARY KEY (topic_row_id, position),
    UNIQUE (topic_row_id, claim_row_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX topic_member_by_claim ON topic_member(claim_row_id);
```

Topicは、ID・Scope・組・見出し・分類・公開した時刻を `topic` の1行に持ち、所属Claimを `topic_member` に順序付きで持ちます。`known_from` が `NULL` の行は、抽出の途中の非公開のTopicです。見出しの上限は512字です。数は今のWorker APIと同じですが、今はUTF-16の単位で数え、ここではUnicodeのスカラー値で数えます。所属Claimが同じScopeにあるかのような、表をまたぐ確かめは、トリガーではなくRustで行います。

### Entity

Entityは、話題の対象（人・組織・システムなど）を表し、Topicと一緒に作ります。Claimの組の中で、同じ対象を1つのEntityにします。別の組の同じ対象は、同じ会話の中でも別のEntityのままにし、公開後の同一性判断で結び付けます。

Entityが保存するのは、呼称と、識別のための説明（なしも可）だけです。種類は持たず、版も持ちません。根拠は、関係するClaimの根拠から導きます。

Claimとの関係は「関連」と、その一部の「適用対象」の2つです。関連は、そのEntityについての主張、識別や説明の根拠になる主張、行為者・承認者・受信者などとして関わる主張です。適用対象は、そのClaimの位置付けと適用期間が、そのEntityに当てはまるものです。関連しているだけでは、Claimの状態をEntityに当てはめません。関係はEntityと一緒に公開し、書き換えません。TopicとEntityは、所属Claimを共有していることで結び付きます。 [現行のEntityとClaimの関係](../../memnive/crates/memnive/src/sqlite/topics/temporal/claims.sql#L71)

```sql
CREATE TABLE entity (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    entity_id BLOB NOT NULL UNIQUE CHECK (length(entity_id) = 16),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    section_row_id INTEGER NOT NULL REFERENCES section(row_id),
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 512),
    description TEXT CHECK (description IS NULL
        OR length(CAST(description AS BLOB)) BETWEEN 1 AND 16384),
    known_from INTEGER CHECK (known_from IS NULL OR known_from >= 0)
) STRICT;

CREATE TABLE entity_claim (
    entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    is_target INTEGER NOT NULL CHECK (is_target IN (0, 1)),
    PRIMARY KEY (entity_row_id, claim_row_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX entity_claim_by_claim ON entity_claim(claim_row_id, entity_row_id);
CREATE INDEX entity_by_section ON entity(section_row_id);
CREATE INDEX entity_by_scope ON entity(scope_id);
```

Entityは、呼称と説明と公開した時刻だけを持ち、版はありません。呼称の上限は512字、説明の上限は16KiBで、数は今のWorker APIと同じです。呼称は、今はUTF-16の単位で数え、ここではUnicodeのスカラー値で数えます。LLMの応答がこれを超えたら、その応答を不正として保存しません。`entity_claim` の `is_target` が適用対象の印です。`known_from` が `NULL` の行は非公開です。Entityは閉じません。忘却と作り直しでは、行ごと消します。

### 判断

ClaimとEntityは、失効させません。消すか、消して作り直すだけです。消すときは、Claim → Entity → 判断と共通プロフィールの順にたどって、行ごと消します。消す範囲と順は「削除」の小節にあります。

判断は、比べた組ごとに、比べた2つの記録・結果・プロンプトの指紋を持つ別の記録にします。元の記録は変えません。比べた記録を消すときは、判断も消します。指紋が違う組は比べ直し、同じ指紋の組は比べ直しません。決められなかった結果と、どちらでもない結果も記録します。この記録が、LLMの節の「後の段階の印」です。

- **同一性判断**: 2つのEntityが、同じ対象（`same`）か、別の対象（`different`）か、決められないか（`indeterminate`）を判断します。LLMには、各Entityの呼称・説明と、関係するClaimの本文を渡します。判断は、2つのEntityがどちらも残っている間は有効です。Topicに属するEntityと属さないEntityを、同じやり方で扱います。候補は、同じScopeのEntityのうち、名前が一致するもの全部と、名前のVectorが近い上位5件と、説明のVectorが近い上位5件です。名前の一致は、今と同じく、空白を整えて小文字にした値で比べます。

  候補の組は、決めたときに `entity_candidate` に書き、後から計算し直しません。一覧や準備のたびにEntityどうしを総当たりで比べると、時間がEntityの数の二乗で増えるからです（合成データでは、Entity 4,000件で約17秒でした）。

  - **名前が一致する組**: Entityを公開するときに、同じScopeの公開済みのEntityのうち、名前が一致するもの全部との組を書きます。
  - **Vectorが近い組**: `save_vectors` でEntityの名前か説明のVectorを保存するときに、同じScope・同じ接続先・同じ項目のVectorを持つ公開済みのEntity全部と比べ、近い上位5件との組を書きます。同じ呼出しの中で先に保存したEntityも、比べる相手に入ります。近さが同じなら、行番号の小さい方を先にします。
  - どの2つのEntityも、後からVectorが入った方の保存のときに、1回だけ比べます。前からあるEntityの上位5件は、新しいEntityが来ても決め直しません。相手が消えて空いた枠も、埋め直しません。今は、新しいTopicのEntityを既存の全Entityと比べるので、この向きは今と同じです。
  - 接続先を変えたときは、新しい接続先のVectorを保存するときに、その接続先のVectorどうしで比べて、組を足します。前の接続先で決めた組は残します。
  - 比べる仕事は、書込みの接続を持たずに、読取りの接続で行います。相手が多いと時間がかかるからです（合成データでは、Claim 20,000件のScopeで、Claim 100件の保存に約1.1秒でした）。書込みの接続を持つのは、Vectorと組を書く短い間だけです。`save_vectors` どうしは、1つずつ順に実行します。同時に走ると、互いのVectorを見落とすからです。`save` や `forget` などのほかの書込みは、これを待ちません。比べた後、書くまでの間に相手が消えたか、相手のVectorが消えていたら、その組は書きません。ClaimのVectorの候補も、同じやり方で決めます。
  - `entity` の未処理の一覧は、候補の組のうち、今のプロンプトでの判断がなく、失敗の印もないものです。準備と保存は、組が `entity_candidate` に残っていることを確かめます。

- **共通プロフィール**: `same` でつながる集合全体に、共通の名前と説明を作ります。集合に `different` や矛盾があれば作らず、各Entityの呼称で表示します。集合の入力の指紋が変わったときだけ作り直します。入力の指紋には、プロンプトの指紋も含めます。判断を保存して、プロフィールのメンバーの集合が成り立たなくなったときは、同じトランザクションで、そのプロフィールに `known_to` を入れて閉じます。代わりを作れなくても閉じます。
- **訂正・撤回の調査**: 調査元のClaimが候補のClaimを、訂正するか（`corrects`）、撤回するか（`withdraws`）、どちらでもないか（`outside`）、決められないか（`indeterminate`）を、組ごとに判断します。訂正と撤回は、後の発言が前の発言を直すものなので、組の向きは、新しいClaim（行番号の大きい方）が調査元、古いClaimが候補です。Topicに属さないClaimも、同じやり方で扱います。

  候補は、同じScopeのClaimのうち、本文のVectorが近い上位10件です。同じScopeの全Claimを候補にすると、組の数がClaimの数の二乗になり、Claimが数千件を超えると終わらないからです。候補の組は、決めたときに `claim_candidate` に書き、後から計算し直しません。

  - `save_vectors` でClaimの本文のVectorを保存するときに、同じScope・同じ接続先のVectorを持つ公開済みのClaim全部と比べ、近い上位10件との組を書きます。同じ呼出しの中で先に保存したClaimも、比べる相手に入ります。近さが同じなら、行番号の小さい方を先にします。
  - ClaimのVectorは、ふつう古い順に入るので、相手は古いClaimになります。順が前後して、古いClaimのVectorが後から入ったときは、その上位10件に入った新しいClaimが、調査元になります。このとき、1つの調査元の候補が10件を超えることがあります。
  - 前からあるClaimの上位10件は、新しいClaimが来ても決め直しません。相手が消えて空いた枠も、埋め直しません。接続先を変えたときは、新しい接続先のVectorどうしで比べて、組を足します。
  - Vectorの接続先がなければ、候補の組はできず、訂正・撤回の調査は行いません。
  - Entityの同一性判断は待ちません。候補を選ぶのに、Entityとのつながりも、語の一致数も使いません。

  作業の単位は、調査元のClaimです。未処理の一覧は、候補の組のうち、今のプロンプトでの判断がないものを持つ調査元を、古い順に返します。準備は、その調査元のまだ判断していない候補を、行番号の順に、入力の上限に収まるだけ入れます。収まらなかった候補は、次の準備に回ります。最初の1件も収まらないときは、収まらないことを返します。応答は、入れた組の数だけ判断を持ち、過不足があれば不正として拒みます。失敗の印は、調査元に付けます。今は、同じScopeの全Claimを候補にして、Scopeの同一性判断が済むのを待つので、ここは今と変わります。

Entityの名前と説明、Claimの本文のVectorは、Memoryと同じ仕組みで持ちます。接続先ごとに持ち、足りないものの一覧を `core` が返して、Workerが作ります。知識を意味で探すときにも使います。 [現行の同一性判断](../../memnive/docs/knowledge-graph-llm-execution.md#3-entity同一性判断) · [現行の未所属の調査](../../memnive/docs/knowledge-graph-llm-execution.md#independent-object-review)

```sql
CREATE TABLE entity_judgment (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    left_entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    right_entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    decision TEXT NOT NULL CHECK (decision IN ('same', 'different', 'indeterminate')),
    prompt_fingerprint BLOB NOT NULL CHECK (length(prompt_fingerprint) = 32),
    known_from INTEGER NOT NULL CHECK (known_from >= 0),
    known_to INTEGER CHECK (known_to IS NULL OR known_to >= known_from),
    CHECK (left_entity_row_id < right_entity_row_id)
) STRICT;

CREATE UNIQUE INDEX entity_judgment_current
    ON entity_judgment(left_entity_row_id, right_entity_row_id) WHERE known_to IS NULL;
CREATE INDEX entity_judgment_by_left ON entity_judgment(left_entity_row_id);
CREATE INDEX entity_judgment_by_right ON entity_judgment(right_entity_row_id);

CREATE TABLE entity_candidate (
    left_entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    right_entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    PRIMARY KEY (left_entity_row_id, right_entity_row_id),
    CHECK (left_entity_row_id < right_entity_row_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX entity_candidate_by_right ON entity_candidate(right_entity_row_id);

CREATE TABLE claim_judgment (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    source_claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    candidate_claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    decision TEXT NOT NULL CHECK (decision IN
        ('corrects', 'withdraws', 'outside', 'indeterminate')),
    prompt_fingerprint BLOB NOT NULL CHECK (length(prompt_fingerprint) = 32),
    known_from INTEGER NOT NULL CHECK (known_from >= 0),
    known_to INTEGER CHECK (known_to IS NULL OR known_to >= known_from),
    CHECK (source_claim_row_id <> candidate_claim_row_id)
) STRICT;

CREATE UNIQUE INDEX claim_judgment_current
    ON claim_judgment(source_claim_row_id, candidate_claim_row_id) WHERE known_to IS NULL;
CREATE INDEX claim_judgment_by_source ON claim_judgment(source_claim_row_id);
CREATE INDEX claim_judgment_by_candidate ON claim_judgment(candidate_claim_row_id);

CREATE TABLE claim_candidate (
    source_claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    candidate_claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    PRIMARY KEY (source_claim_row_id, candidate_claim_row_id),
    CHECK (source_claim_row_id > candidate_claim_row_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX claim_candidate_by_candidate ON claim_candidate(candidate_claim_row_id);

CREATE TABLE entity_profile (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 512),
    description TEXT CHECK (description IS NULL
        OR length(CAST(description AS BLOB)) BETWEEN 1 AND 16384),
    input_fingerprint BLOB NOT NULL CHECK (length(input_fingerprint) = 32),
    known_from INTEGER NOT NULL CHECK (known_from >= 0),
    known_to INTEGER CHECK (known_to IS NULL OR known_to >= known_from)
) STRICT;

CREATE TABLE entity_profile_member (
    profile_row_id INTEGER NOT NULL REFERENCES entity_profile(row_id),
    entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    PRIMARY KEY (profile_row_id, entity_row_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX entity_profile_member_by_entity ON entity_profile_member(entity_row_id);
CREATE INDEX entity_profile_by_scope ON entity_profile(scope_id);
```

同一性判断の組は向きを持たないので、行番号の小さい方を `left` にします。訂正・撤回の判断は、調査元から候補への向きを持ちます。どちらも、同じ組の今の判断は1つだけです。判断の `known_to` は、プロンプトの指紋が変わって同じ組を比べ直し、置き換えたときだけ入れます。置き換える前の判断は、過去の記録時点で読めます。比べた記録を消すときは、閉じた判断も含めて、その判断を消します。Claimの本文の上限は16KiBなので、Workerが渡す入力の上限が今と同じ65,536バイト以上なら、調査元と候補1件は、ふつう1回の要求に収まります。1つの組を何回かに分けて比べることはありません。記号だけの長い本文どうしのように、整形した入力が上限を超える組は、収まらないことを返します。今は、長いClaimを何回かに分けて比べるので、ここは今と変わります。共通プロフィールは、作るたびに1行で、作り直すときは前の行に `known_to` を入れて閉じます。メンバーのEntityを `entity_profile_member` に持ちます。外に見せるIDは持たず、表示と検索では、Entityから、その記録時点で開いているプロフィールをたどります。別名は、メンバーの呼称から導きます。

### 変化と誤り

指摘の記録・保留・管理者による解決・Memoryの訂正は、`core` に入れません。Memoryは書き換えないので、内容の変化や誤りは、新しいMemoryを保存して積み重ねで表します。新しいMemoryから作ったClaimは、訂正・撤回の調査で古いClaimと結び付き、適用期間がそれぞれの当てはまる期間を表します。間違って保存したものや消したいものは、忘却で消します。MCPの `memory_write` の `feedback` と `correct` は外します。 [現行の指摘の解決](../../memnive/docs/memory-knowledge-graph-architecture.md#指摘の解決)

Memoryは正しいのに、LLMが誤ったClaim・Topic・Entityを作ったときは、明示の操作で作り直します（「作り直し」の小節）。古いものは書き換えず、消して作り直します。書込みできる接続が呼べ、管理者の解決は要りません。

Topicは、版も状態も持ちません。今の `hidden`・`forgotten`・`superseded` と、公開の状態（`ready`・`rechecking`・`unresolved`）は持ちません。忘却では、消すClaimと同じ組のTopicを消します（「削除」の小節）。

### 作り直し

作り直しは、消して、最初から作り直します。前の知識を残したまま差し替えることはしません。IDの引き継ぎも、読み直しの印も持ちません。

- **会話の作り直し（`rebuild_conversation`）**: その会話のClaim・Topic・Entityと、その判断・共通プロフィール・索引・Vector・組・作り直しの印・途中の状態を、1つのトランザクションで消し、その会話のMemoryの「済んだ」の印を消します。その会話の `plan` と `contents` の失敗の印（`llm_failure`）も外します。消した後に、その会話にMemoryがあれば、空の途中の状態を、新しい乱数のIDで作ります。作り直しの前に準備した最初の札は、途中の状態のIDを持たないので、この途中の状態と合わず、その札の応答は拒まれます。読む範囲は、作り直しのときの最大の `row_id` で固定し、その後に保存されたMemoryは、次の回が読みます。あとは、いつもの抽出が、最初と同じ流れで作り直します。会話IDのないMemoryは、入力IDで指定します。LLMが誤った知識を作ったときや、モデルやプロンプトを変えて作り直したいときに使います。
- **Topicの作り直し（`rebuild_topic`）**: そのTopicが属する会話を、同じやり方で作り直します。指定したTopicがあるときだけ作り直し、なければ未取得を返します。作り直すとそのTopic IDは消えるので、送り直しは未取得になります。
- **忘却の後**: 原文は読み直しません。Claimが残った組に作り直しの印（`section_rebuild`）を付け、残ったClaimで、Topic・Entity作成だけをやり直します。Workerは、`contents` の一覧から、Topic・Entity作成の入力を受け取り、応答を返します。途中の状態は要りません。応答は、その組に印があり、準備の札の指紋が今の組のClaimと合うときだけ保存します。保存するときに、TopicとEntityを公開し、印を消します。印が消えるので、2つ目の応答は拒まれます。忘却が重なると組のClaimが変わるので、前の応答も拒まれます。

明示の作り直しは、どちらも書込みできる接続が呼べ、消した公開済みのTopicの件数を返します。抽出の途中の非公開のTopicは、数えません。原文は消しません。知識を消す順は、忘却と同じく、指す側の行から先です（「削除」の小節）。

作り直しの間は、その会話の知識が検索に出ません。原文は、その間も `find` と `search` で見つかります。知識で代表されていない原文は、`search` の候補になるためです。作り直すと、Claim・Topic・EntityのIDは変わります。今は、前の知識を残したまま差し替えてIDを引き継ぐので、ここは今と変わります。

忘却で消したClaimが、残った原文も根拠にしていたときは、その原文に由来する内容は知識に戻りません。原文は残っていて、`find` で見つかります。知識に戻したいときは、会話の作り直しを使います。消えた根拠を、前のTopic本文や元のClaimで補いません。

原文を残したまま、ClaimやTopicだけを忘れる操作は入れません。誤った知識は作り直しで直し、消したい内容は原文を忘却します。そのため、同じ根拠からの再生成を止める抑止の印も持ちません。 [現行の再構築](../../memnive/docs/memory-knowledge-graph-architecture.md#再構築)

### 途中の状態・印・索引の表

```sql
CREATE TABLE extraction_done (
    input_row_id INTEGER PRIMARY KEY REFERENCES memory_input(row_id)
) STRICT;

CREATE TABLE extraction_draft (
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    group_id BLOB NOT NULL CHECK (length(group_id) = 16),
    draft_id BLOB NOT NULL UNIQUE CHECK (length(draft_id) = 16),
    revision INTEGER NOT NULL CHECK (revision >= 1),
    max_input_row_id INTEGER NOT NULL CHECK (max_input_row_id >= 1),
    read_input_row_id INTEGER REFERENCES memory_input(row_id),
    read_char INTEGER CHECK (read_char >= 0),
    read_complete INTEGER NOT NULL CHECK (read_complete IN (0, 1)),
    organized_claim_row_id INTEGER REFERENCES claim(row_id),
    PRIMARY KEY (scope_id, group_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE extraction_carryover (
    scope_id BLOB NOT NULL,
    group_id BLOB NOT NULL,
    position INTEGER NOT NULL CHECK (position >= 0),
    input_row_id INTEGER NOT NULL REFERENCES memory_input(row_id),
    start_char INTEGER NOT NULL CHECK (start_char >= 0),
    end_char INTEGER NOT NULL CHECK (end_char > start_char),
    PRIMARY KEY (scope_id, group_id, position),
    FOREIGN KEY (scope_id, group_id) REFERENCES extraction_draft(scope_id, group_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE section_rebuild (
    section_row_id INTEGER PRIMARY KEY REFERENCES section(row_id)
) STRICT;

CREATE TABLE llm_failure (
    stage TEXT NOT NULL CHECK (stage IN ('plan', 'contents', 'entity', 'profile', 'claim')),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    target_key BLOB NOT NULL CHECK (length(target_key) = 32),
    PRIMARY KEY (stage, scope_id, target_key)
) STRICT, WITHOUT ROWID;

CREATE TABLE claim_vector (
    target_id BLOB NOT NULL REFERENCES vector_target(target_id),
    claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    chunk_index INTEGER NOT NULL CHECK (chunk_index >= 0),
    start_char INTEGER NOT NULL CHECK (start_char >= 0),
    end_char INTEGER NOT NULL CHECK (end_char > start_char),
    embedding BLOB NOT NULL CHECK (length(embedding) > 0 AND length(embedding) % 4 = 0),
    PRIMARY KEY (target_id, claim_row_id, chunk_index)
) STRICT;

CREATE TABLE entity_vector (
    target_id BLOB NOT NULL REFERENCES vector_target(target_id),
    entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    field TEXT NOT NULL CHECK (field IN ('name', 'description')),
    chunk_index INTEGER NOT NULL CHECK (chunk_index >= 0),
    start_char INTEGER NOT NULL CHECK (start_char >= 0),
    end_char INTEGER NOT NULL CHECK (end_char > start_char),
    embedding BLOB NOT NULL CHECK (length(embedding) > 0 AND length(embedding) % 4 = 0),
    PRIMARY KEY (target_id, entity_row_id, field, chunk_index)
) STRICT;

CREATE TABLE claim_vector_failure (
    target_id BLOB NOT NULL REFERENCES vector_target(target_id),
    claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    PRIMARY KEY (target_id, claim_row_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE entity_vector_failure (
    target_id BLOB NOT NULL REFERENCES vector_target(target_id),
    entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    field TEXT NOT NULL CHECK (field IN ('name', 'description')),
    PRIMARY KEY (target_id, entity_row_id, field)
) STRICT, WITHOUT ROWID;

CREATE INDEX extraction_carryover_by_input ON extraction_carryover(input_row_id);
CREATE INDEX llm_failure_by_scope ON llm_failure(scope_id);
CREATE INDEX claim_vector_by_claim ON claim_vector(claim_row_id);
CREATE INDEX entity_vector_by_entity ON entity_vector(entity_row_id);
CREATE INDEX claim_vector_failure_by_claim ON claim_vector_failure(claim_row_id);
CREATE INDEX entity_vector_failure_by_entity ON entity_vector_failure(entity_row_id);

CREATE TABLE knowledge_text (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL CHECK (kind IN ('claim', 'topic_title', 'entity_name',
        'entity_description', 'profile_name', 'profile_description')),
    record_row_id INTEGER NOT NULL,
    UNIQUE (kind, record_row_id)
) STRICT;

CREATE VIRTUAL TABLE knowledge_fts USING fts5(terms, tokenize = 'unicode61');
INSERT INTO knowledge_fts(knowledge_fts, rank) VALUES ('secure-delete', 1);
```

- **`extraction_done`**: 抽出が済んだMemoryの印です。行があれば済んでいます。まとまりを公開するときに、同じトランザクションで、その回に読んだMemoryのすべてに付けます。検索は、この表を見ません。原文を検索から外す判定は、Claimの根拠で決まります（「知識の検索」の小節）。
- **`extraction_draft`・`extraction_carryover`**: まとまりごとの公開前の途中の状態です。読む範囲（`max_input_row_id`）・読んだ位置・読み終えたか・Topic・Entity作成でどのClaimまで送ったか（`organized_claim_row_id`）・持ち越す区切りを持ちます。`draft_id` は作るたびに付ける乱数のID、`revision` は応答を保存するたびに進める版で、どちらも準備の指紋に入れます。非公開のClaim・Topic・Entityは、それぞれの表に `known_from` が `NULL` の行として持ちます。
- **作り直しの印**: `section_rebuild` は、Topic・Entity作成をやり直す組です。忘却が付け、やり直した応答を保存するときに、同じトランザクションで消します。印は行があることだけで表し、付けた時刻は持ちません。
- **`llm_failure`**: 5つの作業の段階のどれも、段階・Scope・対象の鍵（まとまり・組・調査元のClaimから作った32バイト）で失敗の印を付けます。
- **知識のVector**: Claim用とEntity用に表を分け、外部キーで元の記録を指します。元の記録だけを消してVectorが残る誤りを、DBが拒みます。作れなかったときの印も、Memoryの `vector_failure` と同じ形で、Claim用とEntity用に持ちます。足りない一覧は印の付いたものを除き、`clear_vector_failures` と `delete_vectors` は、知識の印も一緒に外します。操作は原文のVectorと同じで、対象の種類（原文・Claim・Entityの呼称・Entityの説明）で分けます。
- **知識の索引**: `knowledge_text` の行番号が `knowledge_fts` の `rowid` です。Topicの見出しはTopicの行を、共通プロフィールは作るたびの行を指します。元の記録を消すときは、`knowledge_text` の行と `knowledge_fts` の文書も、同じトランザクションで消します。

### 知識の検索

`search` は、原文とClaim・Topic・Entityを返します。何を検索するかは、検索の範囲の引数で決めます。種類を選べるほか、知識で代表されている原文を含めるかと、訂正・撤回されたClaimを含めるかも、この引数で決めます。

知識で代表されている原文は、既定では候補から外します。処理の量を抑えるためです。代表されている原文とは、その記録時点で見えるClaimの根拠（`claim_evidence`）になっている原文です。抽出してもClaimが1件もできなかった原文と、記録時点の後に抽出された原文は、原文のまま候補に残ります。外した原文は、Claimの根拠からたどります。引数で含めたときだけ、原文全体を探します。Claimの本文に残らなかった語を探すときは、`find` を使います。

訂正・撤回されたClaimは、既定では外さずに、訂正済み・撤回済みの状態と、訂正・撤回したClaimへの参照を付けて返します。引数で外せます。

記録時点（`knownAt`）を指定すると、知識は、その時点までに公開されたClaim・Topic・Entityと、その時点で開いていた判断と共通プロフィール（`known_from` がその時点以前で、`known_to` がないか、その時点より後のもの）を返します。`search` は、原文も、保存時刻がその時点以前のものだけを返します。`find` は、原文を `row_id` の上限で決めます。負の値は拒みます。省略すると、DBに持つ最後の記録の時刻にします。指定された時刻が最後の記録の時刻より後のときも、最後の記録の時刻に切り詰めます。`find` は、この値をcursorに固定します。続きのページの間に知識が公開されたり、判断が変わったりしても、並びがずれないようにするためです。`core` は記録の時刻を逆戻りさせず、渡した `knownAt` 以下の時刻で、後から公開や失効を記録しません。`core` は、最後の記録の時刻をDBに持ち（`core_state` の `last_write_at`）、書込みのたびに同じトランザクションで進めます。システムの時計がそれより前を指していても、書込みの時刻を、その1ミリ秒後以降にします。その後の書込みは必ず固定した記録時点より後の時刻になるので、再起動や時計の逆戻りをまたいでも、見え方が変わりません。`find` と `search` は、切り詰めた後の記録時点を、結果に付けて返します。`get_knowledge` に渡す参照には、この値を持たせます。忘却や作り直しで消したものは、過去の時点でも戻りません。Vectorは、原文や知識から作る派生のデータで、記録時点の対象にしません。記録時点が固定するのは、どの記録が見えるかです。後からVectorが届くと、同じ記録時点でも、`search` の意味の近さの順位は変わります。記録時点は、適用期間（内容がいつ当てはまるか）と並ぶ、時系列の知識グラフのもう1つの軸です。

知識の候補は、直接と関係の両方から集めます。Claimは本文で直接探します。検索語で見つかったEntityとTopicからも、関係をたどってClaimを候補に足します。Entityを通った候補は、同一性判断で `same` になった別の会話のEntityのClaimまで広げます。こうすると、Entityに結び付いていないClaimにも届き、同じ対象のClaimを会話をまたいで集められます。

答えの単位は、Claimと、知識で代表されていない原文です。代表されている原文は、引数で含めたときだけ返します。各Claimに、所属するTopicの見出しと、関係するEntityの呼称を添えます。TopicやEntityそのものは、検索の範囲の引数で種類を選んだときだけ、結果に出します。Topicは、見出し・分類と、所属ClaimのIDを順序付きで返します。Topicの本文は、`get_knowledge` で読みます。

並べ方は、「字句で直接」「意味で直接」「関係をたどって」の3つの順位をRRF（k=60）で合わせます。原文とClaimは1つの並びにし、原文は関係の順位を持ちません。関係をたどった順位には、入口になったEntity・Topicの順位を使います。両方から見つかったClaimほど上に来ます。同点は発言日時（なければ保存時刻）の新しい順です。Claimは、根拠のMemoryのうち一番新しい日時を使います。それも同じなら、種類の決まった順（原文・Claim・Topic・Entity）と、`row_id` の大きい順で決めます。

知識の字句の索引には、Claimの本文、Topicの見出し、Entityの呼称と説明、共通プロフィールの名前と説明を入れます。区切りと語の符号化は原文と同じ（ICUの語をunicode61で）で、語の写しを持つ普通のFTS5の表にし、`secure-delete` で消します。

条件を確かめられない候補（適用期間で絞ったのに期間が不明なClaimなど）は、「未確認」の印を付けて、確かな候補をすべて並べた後に置きます。引数で外せます。順位は、確かな候補と未確認の候補で、別々に付けます。未確認を含めても外しても、確かな候補の順は変わりません。今のWorkerは未確認の候補を2・11・21…件目に挟むので、ここは今と変わります。

知識の条件は今と同じく、適用期間（`validAt`・`validPeriod`）・発生期間（`occurredPeriod`）・位置付け（`position`）・種類を持ちます。関係の条件も持ちます。ある記録から関係を1歩たどった先だけを候補にする条件と、適用対象のEntity（`same` でつながるものを含む）で絞る条件です。Claimと、その根拠の原文は、どちらを起点にしても、互いに1歩先です。自動で関係をたどる入口とは別に、呼び出し側が範囲をはっきり絞れます。 再設計は、検索語があれば、抽出が済んだ原文も字句の候補にしていました。ここでは、その役目を `find` が受け持ちます。 [現行の再設計後の通常検索](../../memnive/docs/search-architecture.md#再設計後の通常検索)

## Workerの責務

Workerは接続先のDBパスを解決して `core` を開きます。APIやMCPから要求を受け付け、接続を認可し、使える読取りScopeと書込み先を確定します。要求の実行順や取消しを調整し、`core` の入力と結果をAPIやMCPの形式に変換します。Hook・履歴の取込み・MCPとAPIの保存では、本文とSourceを伏字化してから `core` に渡します。話者は表示名なので、伏字化せずに渡します。今のWorkerは話者も伏字化しているので、ここは今と変わります。重複判定キーは、保存の要求では `requestId` から、JSONLでは行から作り、通常の保存とJSONLで別の接頭辞を付けて、互いに重ならないようにします。会話IDは、操作で指定されたものか、省略されたときはMCPのプロセスのIDや、履歴の取込みの会話から作って渡します。話者やSourceが省かれた保存は、値を補わずに省いたまま渡します。空の文字列のSourceも、省いたものとして渡します。`get` の全文がAPIの1件の上限（256KiB）を超えるときは、Workerが分けて返し、続きの位置をcursorで渡します。続きを返すたびに `core` から読み直し、前に読んだ本文を持ち越しません。`core` は渡されたScopeをSQLiteの検索・保存・取得・削除に適用します。

Workerは、接続ごとの状態を保存しません。読める・書けるScopeの許可と既定、自動保存の有無は、`memnive serve` の起動の設定で決めます。各操作では、許可の範囲の中からScopeと会話IDを指定でき、省略すれば既定のScopeとMCPのプロセスのIDを使います。MCPの `session` の操作はなくします。別のプロジェクトの接続は、別の `memnive serve` が別の起動の設定で受け持ち、どれも同じWorkerと同じDBを使います。 [現行の起動オプション](../../memnive/docs/mcp-interface-and-search.md#起動オプション)

Workerは、参照（`ref`）・cursor・忘却の計画・要求の記録も保存しません。`ref` は、記録のIDと、`core` が結果に付けて返した記録時点を入れた札にし、権限にはせず、使うときにScopeを確かめます。cursorは `core` のものをそのまま使います。忘却のpreviewは対象を読んで見せ、executeは対象のIDで `forget` を呼びます。重複判定キーを付けた保存と、忘却は、送り直してもDBの状態が変わらないので、要求の記録は要りません。`rebuild_conversation` は、送り直すと、もう一度消して作り直します。`rebuild_topic` は、送り直すと未取得になります。

Providerの選択・承認・利用の設定と、履歴の取込みの記録は、Workerが本人だけの権限のファイルに持ちます。プロンプトと応答のSchemaは `core` が持つので、Workerは持ちません。

JSONLを取り込む場合は、Workerがファイルを解析し、形式を検証し、取込先Scopeを対応付けます。話者・原文・日時・Sourceタグ・会話IDを整え、本文とSourceを伏字化し、取込先Scope IDと、行の元の入力IDから作った重複判定キーを加えて、通常保存と同じ `SaveInput` の一覧として `core` の `save_many` に渡します。
