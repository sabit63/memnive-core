# 複数の環境での記憶の参照（Environment）と PostgreSQL の保存先の設計

- **作成日**: 2026-11-22
- **最終更新**: 2026-12-09（各端末の Worker が PostgreSQL に直接つなぐ形と、`Scope × Environment` のパーティションをやめた。Worker を 1 台にして Environment を Memory に付ける形へ全面改訂。同日に Phase 1 を実装し、実装で決めた点を 3.3 に足した）
- **ステータス**: Environment（Phase 1）は実装済み。PostgreSQL は将来の拡張で、着手しない
- **関連文書**:
  - [アーキテクチャとデータモデル](../design/architecture.md)
  - [検索・読取り設計](../design/search.md)
  - [知識グラフ構築パイプラインとAPI部品](../design/knowledge-pipeline.md)
  - [DBの設計](../design/database.md)
  - [過剰実装と判断した指摘一覧](../decisions/over-engineering.md)
  - memnive の `docs/issue/memnive-protocol-separation.md`（Worker を 1 台にする形と、端末の Worker による中継）

## 目次

- [1. 目的と前提](#1-目的と前提)
- [2. 全体像](#2-全体像)
- [3. Environment](#3-environment)
- [4. PostgreSQL の保存先（将来の拡張）](#4-postgresql-の保存先将来の拡張)
- [5. 進め方](#5-進め方)
- [6. 未決](#6-未決)
- [7. 採らなかった案](#7-採らなかった案)

---

## 1. 目的と前提

### 目的

自宅の PC、会社の PC、VPS、コンテナなど、複数の環境で使った記憶を 1 つにまとめて検索・参照できるようにします。OS 環境ごとに結果や内容が変わるので、各記録がどの環境のものかも分かるようにします。

### 前提

この文書の設計は、2026-12-09 に合意した次の前提に立ちます。

| 項目 | 決めたこと | 設計への影響 |
| --- | --- | --- |
| **対象** | 個人の複数端末 | 端末どうしのなりすましを防ぐ仕組みや、端末ごとの権限は作らない |
| **`core` を開くプロセス** | Worker 1 つだけ。各端末は、端末の Worker が上流の Worker へ中継してつながる | 複数のプロセスが同時に書くための仕組みが要らない。今の「単一プロセス・単一ライター」の作りをそのまま使う |
| **Environment の持ち方** | Scope を分けず、Memory に付ける | Scope の一意制約、重複判定、Scope の削除の仕組みは変わらない |
| **Environment を使う場面** | 読取りの絞り込みと表示だけ | 削除・忘却・作り直しと、知識グラフの作成は Environment で分岐しない |
| **LLM の抽出と Vector** | 1 台の Worker が全環境の Memory を処理する | LLM と Embedding の設定は 1 つになる。リースやバッチを環境で分けない |
| **PostgreSQL** | 1 台の Worker の保存先を、SQLite の代わりにできるようにする。将来の拡張 | 得られるのは運用面だけで、機能は増えない。今の `core` の構造を PostgreSQL のために先に変えない |

---

## 2. 全体像

```text
端末 A（Environment A）                    端末 B（Environment B）
  CLI・MCP・Dashboard・Hook                  CLI・MCP・Dashboard・Hook
        │                                          │
  端末の Worker（中継。core を開かない）      端末の Worker（中継。core を開かない）
        │                                          │
        └──────────────┬───────────────────────────┘
                       ▼
               上流の Worker（1 台）
                 LLM の抽出・Vector・検索
                       │
                 memnive-core
                       │
               SQLite のファイル
          （将来は PostgreSQL も選べる）
```

端末が 1 台だけのときは、端末の Worker がそのまま `core` を開きます。Environment は 1 つになり、同じスキーマで動きます。

`core` から見ると、変わるのは次の 2 点だけです。

- 呼び出し側（memnive の Worker）が、保存のたびに Environment を示す。
- 読取りの結果に Environment が付き、Environment で絞れる。

`core` は、端末・中継・認証を知りません。Environment の ID の作り方も知りません。中継と認証は memnive の側の設計で、memnive の `docs/issue/memnive-protocol-separation.md` に書いています。

---

## 3. Environment

Environment は、記憶を保存した端末の OS 環境を表します。

### 3.1 識別

- **ID は端末の Fingerprint から作る**: 呼び出し側が、OS のマシン ID と memnive 用の固定の文字列を合わせてハッシュにし、その 16 バイトを渡す。`core` は受け取った値をそのまま使う。
- **同じ端末は、どの DB でも同じ ID になる**: 端末は ID を保存しない。DB を別の端末へ移すと、移した先は別の Environment になる。
- **端末の情報は判断に使わない**: 端末名、OS の種類、OS の版は呼び出し側が送り、`core` が履歴として保存する。OS の版や端末名が変わっても、同じ端末は同じ Environment のままとする。
- **保存では Environment を必ず示す**: `core` は既定の Environment を持たない。省略の補完は呼び出し側が行う。CLI・MCP・Hook の利用者は ID を渡さず、Worker が接続の Environment を入れる。中継の形では、上流の Worker が多くの端末の代わりに保存するので、プロセスに 1 つの既定は誤った値になるため。
- **呼び出し側は ID を 1 度だけ計算する**: 計算した値をメモリに持ち、保存のたびには計算しない。

マシン ID の読取り、マシン ID が無い端末での扱い、複製した VM での限界は、memnive の側の文書に書いています。

### 3.2 スキーマ

1. **Environment の表**: ID だけを持つ `environment` と、端末の情報を履歴で持つ `environment_info` に分ける。

   ```sql
   CREATE TABLE environment (
       environment_id BLOB PRIMARY KEY CHECK (length(environment_id) = 16),
       created_at INTEGER NOT NULL CHECK (created_at >= 0)
   ) STRICT, WITHOUT ROWID;

   CREATE TABLE environment_info (
       row_id INTEGER PRIMARY KEY AUTOINCREMENT,
       environment_id BLOB NOT NULL REFERENCES environment(environment_id),
       name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 64),
       os TEXT NOT NULL CHECK (length(os) BETWEEN 1 AND 64),
       os_version TEXT NOT NULL CHECK (length(os_version) BETWEEN 1 AND 64),
       known_from INTEGER NOT NULL CHECK (known_from >= 0)
   ) STRICT;

   CREATE INDEX environment_info_by_environment
       ON environment_info(environment_id, known_from);
   ```

   - 情報が変わったときだけ行を足す。最新の行と同じなら何もしない。違えば、その時刻を `known_from` にして行を足す。
   - Memory を保存したときの情報は、保存時刻より前で最も新しい行から分かる。過去の履歴を取り込んだ Memory には、取り込んだときの情報が当たる。

2. **`memory_input` の列**: `environment_id BLOB NOT NULL REFERENCES environment(environment_id)` を足す。`NULL` は許さない。`SaveInput` の `environment_id` は必須とする。知らない ID は、知らない Scope と同じく、その入力だけ不正として飛ばす。

3. **会話と Environment**: 1 つの会話（Scope と会話 ID の組）の Memory は、すべて同じ Environment に属する。保存のとき、同じ Scope・同じ会話 ID の既存の Memory と Environment が違えば、その入力を不正とする。抽出の単位は必ず 1 つの Environment になる。同じセッションを別の端末で続けた場合は、呼び出し側が会話 ID に Environment を含めて別の会話にする。

4. **Claim・Topic・Entity の列**: `claim`・`topic`・`entity` に `environment_id` を足し、公開のときに書く。この 3 つの表が `scope_id` を持つのと同じ形で、検索の Scope の条件と同じ場所に条件を足せる。共通プロフィール、LLM の作業の表、抽出の途中の表、Vector の表には足さない。

5. **プロジェクトパスの別名**: `project_path` を `scope_alias` から外し、環境ごとに持つ表に分ける。同じパスが、別の端末では別のプロジェクトを指しうるため。git remote・表示名・取込みラベルは今のままとする。

   ```sql
   CREATE TABLE scope_path (
       environment_id BLOB NOT NULL REFERENCES environment(environment_id),
       path TEXT NOT NULL CHECK (length(path) BETWEEN 1 AND 4096),
       scope_id BLOB NOT NULL REFERENCES scope(scope_id),
       PRIMARY KEY (environment_id, path)
   ) STRICT, WITHOUT ROWID;

   CREATE INDEX scope_path_by_scope ON scope_path(scope_id);
   ```

6. **索引**: 専用の索引は足さない。`memory_input` の今の 2 つの索引の末尾に `environment_id` を足す。索引の名前は変えない。`claim`・`topic`・`entity` には索引を足さない。

   ```sql
   CREATE INDEX memory_input_by_time
       ON memory_input(scope_id, coalesce(occurred_at, saved_at), row_id, environment_id);
   CREATE INDEX memory_input_by_conversation
       ON memory_input(scope_id, conversation_id, coalesce(occurred_at, saved_at), row_id,
           environment_id);
   ```

   環境の条件のために表の行を読みに行くのは、検索語のない `find` の Memory と、会話の一覧だけである。`search` と、検索語のある `find` と、Claim・Topic・Entity の `find` は、条件を見る前に行を読み込んでいる。末尾に列を足すと、この 2 つの読取りが索引だけで条件を見られる。保存のときの会話と Environment の検査（上の 3）も索引だけで済む。

   2026-12-09 に合成データで測った値は次のとおり。条件は、Memory 33 万件、Scope 2 つ、本文 1,500 字、統計なし（`core` は `ANALYZE` を実行しない）、SQLite 3.54.0、5〜7 回の中央値。

   | 読取り | 絞る環境の割合 | 索引を変えない | 末尾に足す | 専用の索引を足す |
   | --- | --- | --- | --- | --- |
   | `find`（Memory、51 件） | 絞らない・60% | 0.1ms | 0.1ms | 0.1ms |
   | `find`（Memory、51 件） | 1% | 14.7ms | 1.5ms | 0.1ms |
   | `find`（Memory、51 件） | 0.1%・0 件 | 372ms | 約 40ms | 0.1ms |
   | 会話の一覧（20 件） | 絞らない | 504ms | 505ms | 505ms |
   | 会話の一覧（20 件） | 1% | 282ms | 42ms | 281ms |

   増える大きさは、索引 1 つにつき 30 万件で約 5MB。専用の索引 `(scope_id, environment_id, 時刻, row_id)` は、`find` が常に 0.1ms になるが、会話の一覧には効かず、保存のたびに書く索引が 1 つ増えるので足さない。

### 3.3 操作の変更

| 操作 | 変更 |
| --- | --- |
| Environment の登録・更新（新規） | ID と端末の情報を受け取る。行が無ければ作る。情報が変わっていれば履歴の行を足す |
| `list_environments`（新規） | Environment と、端末の情報の履歴と、その Environment で最後に保存した時刻を返す。時刻が無ければ、その Environment の Memory は 0 件 |
| 保存（`SaveInput`） | `environment_id` を必須で足す。`time_zone` を任意で足す。省くと、今のとおり `core` が動くマシンのゾーンになる。IANA の名前として解釈できない値は、その入力を不正とする |
| `search`・`find`・会話の一覧（`recent_conversations`） | `environment_ids` を任意で足す。省くと全環境が対象になる。各ヒットに `environment_id` を返す。`find` の続きの cursor の条件に `environment_ids` を含める |
| `profiles` | `environment_ids` は足さない。各ヒットに、代表の Entity の `environment_id` を返す |
| `get`・`related`・`profile_history` など、ID から読む操作 | 環境で絞らない。返す記録に `environment_id` を付ける |
| プロジェクトパスの登録と照合 | Environment ごとに行う。Environment は必ず示す |
| 書き出し | 書き出す Memory の属性に `environment_id` を含める |

- 自分の環境かどうかの印は、呼び出し側が接続の Environment と比べて付ける。`core` は `environment_id` を返すだけとする。
- **使われなくなった Environment**: 削除の操作は作らない。隠すか畳むかは、呼び出し側が「最後に保存した時刻」を見て決める。この時刻は読むときに `memory_input` の索引から求め、列も保存のたびの書込みも足さない。
- **タイムゾーン**: 保存のときのゾーンは、抽出で「明日」などの相対的な日付を解くのに使う。中継の形では、`core` が動くマシンは発言した端末と違うので、端末の Worker が保存のたびに自分のゾーンを送る。
- **関係たどり**: `search` が関係たどりで見つけた Claim は、字句や意味の条件を通らずに候補へ入る。共通プロフィールは環境をまたぐので、この Claim にも最終の候補の段で環境の条件を当てる。
- **`profiles` を環境で絞らない理由**: 1 つの共通プロフィールに複数の環境の Entity が属する。共通プロフィールは環境をまたいでまとめるものなので、環境で絞らない。
- **別の DB への取込み**: 同じ端末はどの DB でも同じ ID なので、環境の対応は保てる。取込み先に無い Environment は、先に登録する必要がある。呼び出し側は、書き出しに Environment の最新の情報（端末名・OS・OS の版）を含め、取込みでは取込み先に無い Environment だけをその情報で登録する。取込み先にすでにある Environment には何もしない。情報のない Environment は作らない。
- Environment を削除する操作は作らない。Memory をすべて忘却しても、Environment の行と端末の情報の履歴は残る。

実装のときに決めた点は次のとおり。

- **プロジェクトパスの更新**: `update_scope` は、指定した Environment の分だけを入れ替える。ほかの Environment のパスは残す。パスから Scope を探す操作は足さず、呼び出し側が `list_scopes` の結果から探す。
- **絞り込みの ID**: `environment_ids` の知らない ID は検査せず、何にも一致しないだけとする。空の一覧は不正とする。
- **ID で指した記録は絞らない**: `search` の `related_to`・`applies_to` の根は、絞った Environment の外にあっても読む。絞るのは結果だけとする。
- **関係たどりの入口は絞らない**: `search` は、入口の Topic・Entity を Environment で絞らず、最終の候補で絞る。`period` や `known_since` と同じ扱いにする。別の Environment の Entity に一致した検索語から、同じ共通プロフィールに属する、絞った Environment の Claim へ届く。
- **会話と Environment が食い違う保存**: 「会話 ID が使えない」と同じ不正（`conversation_id`・`Reserved`）で返す。呼び出し側の対処が同じ（別の会話 ID を使う）ため。
- **重複判定**: 保存内容のハッシュに Environment とタイムゾーンを含めない。同じキー・同じ内容を別の Environment から送ると、会話 ID の有無に関係なく、重複として最初の入力 ID を返す。会話と Environment の検査は重複判定の後に行う。Fingerprint が変わった端末が同じ履歴を取り込み直しても、すでにある分は飛ばせる。
- **Claim・Topic・Entity の列**: 下書きの間は `NULL` で、公開のときに書く。「公開時刻があるなら Environment もある」を行の中の `CHECK` で保つ。
- **返す型**: Memory は属性に、Claim・Topic・Entity は各記録に `environment_id` を持つ。ヒットの段には重ねて持たせない。
- **`list_environments` の最終保存時刻**: 削除中の Scope の Memory は数えない。
- **`list_conversations`**: 各会話の Environment を返す。絞り込みは足さない。

### 3.4 Environment を使う場面

Environment は「どの端末で保存したか」を示す印で、使うのは読取りの絞り込みと表示だけとします。

- **削除・忘却・作り直しでは使わない**: `forget`、Scope の削除と消去、会話や Topic の作り直しは、今のとおり記録の ID と Scope だけで動かす。Environment を条件にも制限にも使わず、「自分の環境の記録しか消せない」という決まりは作らない。環境ごとにまとめて消す操作も作らない。
- **知識グラフの作成では使わない**: LLM への入力に Environment の情報を入れず、プロンプトは変えない。同一性判断の候補の選び方と判断、Vector の作成と候補の組にも使わない。
- **機械的に触れるのは 2 か所だけ**: 保存のときの検査（3.2 の 3）と、公開のときに Claim・Topic・Entity へ写すこと（3.2 の 4）。抽出の処理は Environment で分岐しない。

### 3.5 この形で起きること

- 同じ対象の共通プロフィールは、環境をまたいで 1 つにまとまる。所属する Entity がそれぞれ環境を持つ。
- 同一性判断が環境をまたぐので、抽出を回す Worker は 1 つとする。
- 会話の中で環境に触れていなければ、Claim の文面に環境は書かれない。環境は印として付くだけになる。
- 別の環境の新しい Claim が、検索で上位に来ることがある。当てはまるかどうかは、読む側が印を見て判断する。

### 3.6 変えないもの

- 重複判定の一意制約（Scope と重複判定キー）。
- LLM のリースとバッチ。持ち主が 1 つなので、環境で分けない。
- Vector の対象（`vector_target`）。`core` は今のとおり複数の対象の並存を許す。Worker が 1 つなので、環境ごとに違う Embedding が混ざることは起きない。
- Scope の削除の仕組み。

---

## 4. PostgreSQL の保存先（将来の拡張）

### 4.1 位置づけ

PostgreSQL は、1 台の Worker の保存先を SQLite の代わりにできるようにするものです。今は着手しません。

- **接続するプロセスは Worker 1 つだけ**: 複数の端末での共有は中継で行い、PostgreSQL はその役を持たない。複数の Worker が同時に書く形は対象にしない。
- **得られるのは運用面だけ**: DB のサービス側のバックアップや複製を使えることと、ローカルのディスクが残らないサーバーに Worker を置けること。機能は増えない。
- **今の `core` の構造は PostgreSQL のために変えない**: 永続化の層の切り出しは、着手が決まるまで行わない。3 節のスキーマは `BLOB` を `BYTEA` に、`INTEGER` を `BIGINT` に変えればそのまま写せるので、Environment の作業に PostgreSQL のための制約は足さない。

### 4.2 接続するプロセスを 1 つに保つ

開くときに、セッション単位の `pg_advisory_lock` を取ります。取れなければ開けません。2 つ目の Worker が誤ってつながるのを防ぐためです。

プロセスが 1 つなので、今の `core` がプロセスの中で持つ仕組みをそのまま使えます。

| 仕組み | SQLite（今） | PostgreSQL |
| --- | --- | --- |
| 書込みの直列化 | `BEGIN IMMEDIATE` による単一ライター | 書込みの接続を 1 本にする |
| 記録の時刻 | OS の時計と `core_state.last_write_at` | 同じ。時計は 1 つ |
| 削除と読取りの重なり | メモリ上の `delete_seq` を読取りの前後で比べ、違えば読み直す | 同じ |
| Vector の保存の排他 | メモリ上の `vector_save` | 同じ |
| 検索語の Vector のキャッシュ | メモリ上の `query_vector_cache`。自分の削除で捨てる | 同じ |
| スキーマの検査 | 版が完全に一致しなければ開かない | 同じ。互換範囲や段階アップグレードは作らない |

### 4.3 機能ごとの対応

| 機能 | SQLite（今） | PostgreSQL |
| --- | --- | --- |
| **ID** | 16 バイト・32 バイトの `BLOB`、`INTEGER PRIMARY KEY AUTOINCREMENT` | `BYTEA`、`BIGINT GENERATED ALWAYS AS IDENTITY` |
| **字句索引** | FTS5（`unicode61` に符号化語を入れる。[DBの設計](../design/database.md#字句索引)） | 符号化語の `TEXT[]` と GIN。`&&` が `search` の OR、`@>` が `find` の AND に当たる |
| **Vector** | `BLOB` を読み、Rust で類似度を計算する | `BYTEA` を読み、同じ Rust の処理で計算する |
| **配列の条件と実行計画** | `json_each`、`unhex`、`INDEXED BY`、`NOT INDEXED`、`CROSS JOIN` | `= ANY($1)`。結合順と索引は PostgreSQL のプランナに任せる |
| **取消し** | `progress_handler` | `CancelToken` |
| **バックアップ** | `backup`・`restore` | 対応しない。PostgreSQL の運用で行う |

字句索引を配列で持てるのは、今の FTS5 を語の集合の一致にしか使っていないためです。式は語を `AND` か `OR` でつなぐだけで（[text/index.rs](../../crates/memnive-core/src/text/index.rs) の `match_expression`）、BM25 は Rust の側で計算しています。語の切り方は両方の保存先で共有します。PostgreSQL の `to_tsvector` は独自に語を切るので使いません。

### 4.4 Vector

Vector は `BYTEA` で持ち、SQLite と同じく Rust で類似度を計算します。`pgvector` は使いません。採点の処理が SQLite と完全に同じになり、拡張の有無による分岐も要りません。

意味検索は、対象の Scope の Vector を全件読みます（[search/candidates.rs](../../crates/memnive-core/src/search/candidates.rs) の `semantic`）。PostgreSQL では、検索のたびにその全件が接続を通って Worker へ送られます。量は「チャンクの数 × 次元 × 4 バイト」です。

| チャンクの数 | 1,024 次元 | 1,536 次元 | 3,072 次元 |
| --- | --- | --- | --- |
| 1 万 | 約 41MB | 約 61MB | 約 123MB |
| 10 万 | 約 410MB | 約 614MB | 約 1.2GB |

量が増えたときの遅さは受け入れます。

### 4.5 忘却の保証

忘却の保証は、保存先ごとに分けます。

- **SQLite**: 今のとおり、`secure_delete`、FTS5 の `secure-delete`、WAL の切詰めで、ファイルの上からも消す（[DBの設計](../design/database.md#削除とファイル)）。
- **PostgreSQL**: 「削除の確定と同時に、どの読取りからも見えなくなる」までを保証する。物理消去は保証しない。削除した行が、自動の掃除を待つ領域・WAL・バックアップ・複製に残りうるため。物理的な保護は、PostgreSQL の運用（保存の暗号化、バックアップの保持期間）に任せる。

利用者に見える違いなので、保存先を選ぶときに分かるように示します。着手のときに、[DBの設計](../design/database.md) と [アーキテクチャとデータモデル](../design/architecture.md) の忘却の記述を保存先ごとに分けます。

### 4.6 SQLite との間の移行

Worker を止めた状態で、表ごと写す明示の操作を 1 つ持ちます。

- 方向は 2 つ。SQLite から PostgreSQL へ写す方向と、PostgreSQL から新しい SQLite のファイルを作る方向。
- 知識グラフ・履歴・Vector をそのまま写す。書き出しと取込みを使うと、LLM の抽出をやり直すことになるため。
- Environment の ID は Fingerprint なので、写しても対応が崩れない。
- 定期の同期や自動の切替えは作らない。いつ実行するかと、接続先の切替えは呼び出し側が決める。

### 4.7 API とクレートの構成

- 公開 API は同期のままとする。同期の `postgres` クレートを使う。
- 依存は Cargo の feature で切り替え、既定は SQLite だけとする。
- 非同期にはしない。約 40 ファイルの API とテストが変わる割に、接続するプロセスが 1 つでは利点が小さいため。

### 4.8 接続の安全性

- 秘密の伏字化は、今のとおり保存の前に呼び出し側が行う（[アーキテクチャとデータモデル](../design/architecture.md#全体構成と責務の境界)）。平文の秘密は、ネットワークにも PostgreSQL にも出ない。
- PostgreSQL へつなぐのは Worker だけとする。離れた場所へつなぐときは、証明書を検証する `sslmode=verify-full` を既定にする。
- RLS と環境ごとのロールは作らない。Environment を制限に使わない方針（3.4）と同じ。

### 4.9 費用の目安

テストを除く `core` の SQL は、約 720 箇所・57 ファイルあります（2026-12-09 に数えた値）。

| 書き方 | 箇所 |
| --- | --- |
| 結合順を固定する `CROSS JOIN` | 61 |
| `INDEXED BY`・`NOT INDEXED` | 24 |
| FTS5 の `MATCH` | 23 |
| `json_each` | 10 |

これらは PostgreSQL にそのまま写せません。PostgreSQL への対応は、実質的に約 720 の SQL の 2 つ目の実装になります。

---

## 5. 進め方

### Phase 1: Environment（SQLite。実装済み）

1. `environment`・`environment_info`・`scope_path` を足し、`memory_input`・`claim`・`topic`・`entity` に `environment_id` を足す。`memory_input` の 2 つの索引の末尾に `environment_id` を足す。
2. Environment の登録・更新と `list_environments` を足す。
3. 保存に `environment_id`（必須）と `time_zone`（任意）を足し、会話と Environment の検査を入れる。
4. 公開のときに Claim・Topic・Entity へ Environment を写す。
5. `search`・`find`・会話の一覧に `environment_ids` を足し、各ヒットに `environment_id` を返す。関係たどりで入った Claim にも環境の条件を当てる。
6. プロジェクトパスの別名を `scope_path` へ移す。
7. 書き出しに `environment_id` を含める。

端末の Worker による中継と、Fingerprint の計算は memnive の側の作業です。

### Phase 2: PostgreSQL（将来。着手しない）

1. `save` と `find` で試作し、実装の分け方を決める。
2. スキーマ、字句索引（`TEXT[]` と GIN）、開くときの排他、取消しを実装する。
3. SQLite と同じ契約のテスト（字句の一致、時間の条件、忘却、環境での絞り込み）で、同じ動きになることを確かめる。
4. SQLite との間の移行の操作を足し、忘却の保証の記述を保存先ごとに分ける。

---

## 6. 未決

- **PostgreSQL に着手するときに決めること**:
  - ネットワーク越しの書込みの再試行の扱い。`COMMIT` の途中で接続が切れると、エラーが返っても確定していることがある。
  - 実装の分け方。方言の差だけを吸収する薄い層にするか、操作のまとまりごとに保存先の実装を分けるか。
  - 排他を持つ接続が切れたときの扱い。`pg_advisory_lock` はその接続に付くので、切れると排他が外れる。

---

## 7. 採らなかった案

| 案 | 採らなかった理由 |
| --- | --- |
| 専用のハブサーバーへ、各端末が定期的に差分を送る（2026-12-05 より前の案） | 同期の手順、世代の切替え、端末とサーバーの Scope の ID の変換が要る。Worker を 1 台にすれば DB は 1 つで、同期そのものが要らない |
| 各端末の Worker が、共有の PostgreSQL に直接書く（2026-12-05 の案） | 複数のプロセスが同時に書くための規則が要る。書込みごとの排他、サーバーの時計への一本化、削除の回数を DB で数えて読み直す仕組み、キャッシュの破棄、段階アップグレードと互換範囲など。複数の端末で使うには PostgreSQL が必須になる |
| `scope_environment` で `Scope × Environment` のパーティションに分ける | 16 の表の `scope_id` を置き換え、別名を 2 表に分け、消去をパーティションの入替えに作り直すことになる。Entity が環境ごとに分かれ、同じ対象が環境の数だけ並ぶ |
| 環境ごとに LLM の抽出を回す | 同一性判断が環境をまたぐので、リースとバッチを環境で分ける仕組みが要る |
| Environment の ID を `core` が乱数で作り、端末がファイルに保存する | 端末のフォルダを消すと別の Environment になる。フォルダごと別の端末へ写すと、同じ端末と判断される |
| 既定の Environment を DB に記録する | DB を別の端末へ移すと、移した先が元の端末と同じ Environment として扱われる |
| 既定の Environment を `core` がメモリに持ち、保存で省けるようにする | 中継の形では、上流の Worker が多くの端末の代わりに保存するので、既定は誤った値になる。渡し忘れると、エラーにならずに上流の端末の環境として記録される。伝える前・知らない ID・伝え直しの状態も増える |
| `profiles` を環境で絞る | 代表の Entity・人数・並びの時刻・cursor を、絞った環境だけで決め直す定義が要る。共通プロフィールは環境をまたいでまとめるものなので、絞る意味が薄い |
| 情報のない Environment を作れるようにする | OS が分からない環境の印は、読む側の役に立たない |
| Environment の情報を LLM の入力に入れる | プロンプトと入力が変わる。OS の版が上がるたびに入力が変わる。読む側は、Claim に付いた Environment と保存時刻から、そのときの端末と OS を引ける |
| 自分の環境の記録しか消せないようにする | 個人の複数端末が対象なので、記録はどの端末からでも消せるべき。Scope の削除や忘却の決まりが、環境の数だけ場合分けされる |
| PostgreSQL で `pgvector` を使う（必須、または任意の 2 段階のスキーマ） | 採点の処理を SQLite と同じにするため。任意にすると、スキーマが 2 段階になり、未導入のときの分岐が要る |
| 公開 API を非同期にする | 4.7 のとおり |
| PostgreSQL の RLS と、環境ごとのロール | 接続するのは Worker だけで、Environment を制限に使わない |
