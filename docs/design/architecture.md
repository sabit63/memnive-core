# アーキテクチャとデータモデル

この文書は、`memnive-core`（`core`）の全体構成、呼び出し側（Worker や組み込み側）との責務境界、Memory と知識グラフのデータモデル・時間軸、および保存から忘却・作り直し・Scope 削除・書き出しまでのライフサイクルを説明します。初めて全体像を掴む開発者、データモデルやライフサイクルを変更する開発者、および Worker などの呼び出し側を実装する開発者向けです。

- **関連文書**: 知識構築の 3 段階・Vector・API 部品・バッチ／移行手順は [知識グラフ構築パイプラインとAPI部品](knowledge-pipeline.md)、検索と読取り操作は [検索・読取り設計](search.md)、SQLite の物理設計・字句索引・物理削除・バックアップは [DBの設計](database.md)、見送った設計判断は [過剰実装と判断した指摘一覧](../decisions/over-engineering.md) を参照してください。

## 目次

- [全体構成と責務の境界](#全体構成と責務の境界)
  - [基本原則](#基本原則)
  - [coreと呼び出し側（Worker）の責務分担](#coreと呼び出し側workerの責務分担)
- [データモデルと用語](#データモデルと用語)
  - [Entity・Claim・Topicの関係](#entityclaimtopicの関係)
  - [Claimの根拠](#claimの根拠)
  - [共通プロフィールの設計](#共通プロフィールの設計)
- [時間軸と位置付け](#時間軸と位置付け)
  - [4つの時間軸と解決規則](#4つの時間軸と解決規則)
  - [記録時点の履歴と単調性](#記録時点の履歴と単調性)
- [Memoryの保存](#memoryの保存)
  - [Scope](#scope)
  - [Environment](#environment)
  - [保存の入力](#保存の入力)
  - [長い本文の区切り](#長い本文の区切り)
- [ライフサイクル概観](#ライフサイクル概観)
- [忘却・変化と誤り・作り直し・Scopeの削除](#忘却変化と誤り作り直しscopeの削除)
  - [忘却（`forget`）](#忘却forget)
  - [変化と誤り](#変化と誤り)
  - [作り直し](#作り直し)
  - [Scopeの削除](#scopeの削除)
- [書き出しとバックアップ](#書き出しとバックアップ)
  - [書き出し（`export_memories`）](#書き出しexport_memories)
  - [バックアップと復元](#バックアップと復元)
- [実装の入口](#実装の入口)

---

## 全体構成と責務の境界

```mermaid
flowchart TB
    CALLER["呼び出し側（Worker・組み込み）<br/>認可・Scope決定・伏字化・実行順と取消し"] --> API["API部品<br/>HttpEmbedder・HttpGenerator<br/>または独自実装"]
    CALLER --> CORE
    subgraph CORE["core（memnive-core）＝ DBの唯一の持ち主"]
        RAW["Memoryの原文と字句索引"]
        WORK["未処理の判定<br/>リース・バッチ控え・失敗の印"]
        KNOW["Claim・Topic・Entity<br/>組（section）"]
        JUDGE["共通プロフィールへの所属"]
        VEC["Vectorと候補の組"]
        IDX["知識の字句索引"]
        RAW --> WORK --> KNOW --> IDX
        KNOW --> VEC --> JUDGE --> IDX
    end
    CORE --> SQLITE[("1つのSQLiteファイル")]
```

### 基本原則

- **`core` は DB の唯一の持ち主です。** 呼び出し側は SQLite に直接触れず、`core` の操作だけを使います。会話記録・字句索引・Vector・Claim・Topic・Entity を 1 つの DB に同居させ、原文と派生知識の消去を同一トランザクションで行います。
- **未処理は元データから判定します。** `core` は未処理対象を元データから選び、DB には進行中の LLM リース・バッチ控え・連続失敗回数・失敗の印だけを保存します。実行時機・並列度・再試行間隔・Provider 設定は呼び出し側が決めます。
- **伏字化は `core` に入れません。** API キーなどの秘密は呼び出し側が保存前に伏字化してから渡し、`core` は渡された本文をそのまま保存します。そのため、呼び出し側の規則が見つけた本文と Source の秘密は DB・索引・Vector・LLM・バックアップのどこにも出ません。話者は表示名なので伏字化せずに渡します。
- **操作は同期で、多くは `Cancel` を受け取ります。** tokio 上で動く呼び出し側は、SQLite 操作も HTTP 部品も `spawn_blocking` で実行スレッドの外から呼びます（HTTP 部品は tokio 実行スレッドから直接呼ぶと panic します）。接続切断や停止要求では取消しの旗を立てます。
- **取消しの単位はトランザクションです。** 1 トランザクションの操作で `Cancelled` が返れば部分書込みは残りません。複数段階の操作では確定済みの書込みが残ります。`run_llm_step` は `Generator::generate` が応答を返した後に取消しを受けても使用量記録と完了処理を続けます。`commit_vector_step` は `Cancel` を受け取らず、取得済みの応答の保存を最後まで行います。

### `core`と呼び出し側（Worker）の責務分担

| 領域 | `core` が受け持つこと | 呼び出し側（Worker・組み込み）が受け持つこと |
| --- | --- | --- |
| DB と実行制御 | `Core::open` での排他ロック・ファイル権限（Unix `0600`）・symlink 拒否・スキーマ検証・同期 API と取消し確認（[DBの設計](database.md#dbを開く)） | DB パス解決、本人権限のフォルダ準備、`spawn_blocking`、要求の実行順と取消しの調整 |
| 認可と Scope | 指定 Scope 内で読み書きする（`dedupe_scopes` は生の重複判定キーで全有効 Scope を照合するため、呼び出し側で認可を確認）。Scope の CRUD と別名の一意性管理 | 接続の認可、接続ごとの許可・既定 Scope の保持（DB に保存せず呼び出し側の設定等で管理）、git remote の正規化と URL 認証情報の除去 |
| Environment | 登録と端末情報の履歴、保存時の検査、公開時の Claim・Topic・Entity への転記、読取りの絞り込み | ID の計算（端末の Fingerprint）、保存のたびの Environment とタイムゾーンの指定、自分の環境かどうかの印、使われなくなった Environment の表示の判断 |
| 保存の前処理 | 入力検証、重複判定キー照合、原文・字句索引の同一トランザクション保存 | Source タグの決定、本文と Source の伏字化、重複判定キー（通常保存と一括取込みで別接頭辞にするなど）と会話 ID の付与、外部イベントからの取込み受付・待機・再送制御 |
| 読取りの入口 | `find`・`search`・`has_knowledge`・`related`・`profiles`・`profile_history`・会話読取り（`recent_conversations`・`conversation_context`・`list_conversations`）・`get`・`get_knowledge`・`export_memories` とステートレスな cursor（[検索・読取り設計](search.md)） | 利用側インターフェース向けの形式変換と文字予算、参照札の Scope 確認、cursor の持ち回し、長文 `get` 結果の分割返却、検索時の Embedding 許可・接続先ごとの `min_similarity` と `query_vector_cache` 設定、結果を持ち越さない制御 |
| 忘却と作り直し | 1 トランザクションでの忘却・作り直し・`section_rebuild` の付与 | preview の読取りと execute の実行（計画・要求記録は DB に保存しない）、`rebuild_*` の実行 |
| LLM・Vector・API 接続先 | 未処理判定、入力構築、検証・保存・公開、リース・バッチ永続状態、失敗の印と使用量記録、検証済み HTTP 部品（[知識グラフ構築パイプラインとAPI部品](knowledge-pipeline.md)） | 実行時機・並列度・待機間隔（`plan_quiet_ms`）・再試行間隔・`max_invalid`・`texts_per_call` の決定、Provider 選択・承認・環境変数からの API キー取得、`probe`・ローカル探索、CLI／独自 `Generator` 実装、バッチ送受信・再開、モデル／プロンプト変更時の段階移行、下限再決定 |
| 書き出しと取込み | `export_memories` のページ返却、`backup`・`Core::restore` | JSONL の行・ヘッダ・フッタ Hash 生成と検証、取込み時の形式検証・Scope 対応付け・伏字化・重複判定キー付与・`save_many` 呼出し、バックアップと復元の運用 |

呼び出し側の運用上の注意点は次のとおりです。

- **接続と Scope の運用**: 読める・書ける Scope の許可や既定値、自動保存の有無は接続ごとの状態として DB に保存せず、呼び出し側の設定で決めます。各操作では許可範囲内から Scope と会話 ID を指定でき、複数のクライアント設定が同じ Worker と同じ DB を共有できます。
- **保存の省略値**: 話者や Source タグが省かれた保存は値を補わず省略のまま渡します。空文字列の Source タグも省略として扱います。
- **読取りの入口と結果の非保持**:
  - `profiles` で一覧を開くときは読取りを許した Scope ID の集合を渡し、`profile_history` を開くときも対象 Scope の権限を確認してから Scope ID・ヒットの Entity ID・一覧が返した `known_at` を渡します。`conversation_context` も同様に許可 Scope・起点入力 ID・記録時点を渡します。
  - `get` の全文が API の 1 件上限（256KiB）を超えるときは、続きの位置を cursor で返し、続きを返すたびに `core` から読み直して本文を持ち越しません。
  - 削除直後に消した内容を返さないよう、`core` が返し終えた結果は呼び出し側で持ち越しません。
- **忘却・作り直しの再送と冪等性**: 重複判定キーを付けた `save` と `forget` は送り直しても DB の状態が変わりません。一方、`rebuild_conversation` は送り直すともう一度消して作り直し、`rebuild_topic` は送り直すと未取得を返します。忘却後に作り直しの印が付いた組は通常の `contents` 実行で処理されます。

---

## データモデルと用語

| 要素 | 保存する内容 | 役割 |
| --- | --- | --- |
| Scope | ID・名前・別名・Environment ごとのプロジェクトパス | 保存・読取りの単位。知識は Scope の中で完結します |
| Environment | ID・登録時刻・端末情報（端末名・OS・OS の版）の履歴 | Memory を保存した端末の OS 環境。読取りの絞り込みと表示に使います |
| Memory | 原文・話者・発言日時・保存時刻とタイムゾーン・Source タグ・会話 ID・重複判定キー・Environment | 1 件の保存の入力。分割せず 1 行で持ちます |
| 抽出のまとまり | 表は持たず、会話 ID（なければ入力 ID）で表します | Claim 抽出で一緒に読む Memory の集まり |
| 組（`section`） | Scope と、どのまとまりの組か | Topic・Entity 作成に一緒に送った Claim の範囲。Topic と Entity の単位です |
| Claim | 本文・位置付け・適用期間・発生時刻・根拠の区間・組・公開した時刻・Environment | 検索・期間・位置付けを判定する内容の単位 |
| Topic | 見出し・分類・所属 Claim（Claim の行番号順）・組・公開した時刻・Environment | 組の中の関連する Claim を見出し付きでまとめます |
| Entity | 呼称・検索用の別名・説明・関連と適用対象の Claim・組・公開した時刻・Environment | 話題の対象。同一性判断の材料です |
| 共通プロフィール | 所属する Entity・名前・作った Entity。所属と名前は記録期間を持ちます | 同じ対象の Entity の集まりを表します。表示と検索に使います |
| 候補の組 | 同一性判断で比べる Entity 同士の組 | LLM で比べる組を、決めたときに固定します |

- **不変性**: Claim・Topic・Entity は公開した後に本文・根拠・関係を書き換えず、版も持ちません。同じ対象の Entity は共通プロフィールへの所属で表し、忘却と作り直しでは書き換えずに記録ごと消します。
- **Topic の導出項目**: Topic が保存するのは見出し・分類・所属 Claim だけです。Topic の本文（所属 Claim の本文をつないだもの）・根拠（所属 Claim の根拠）・関わる Entity（所属 Claim を共有する Entity）はいずれも読取り時に導きます。Claim にないことは Topic の本文に入りません。
- **0 件の許容**: Claim は 0 件以上の Topic に属し、Topic に属さない Claim も検索・取得の対象です。Entity が 0 件でも Topic・Claim・根拠は成り立ちます。

### Entity・Claim・Topicの関係

[知識グラフ構築パイプラインとAPI部品](knowledge-pipeline.md#llm-3段階リファレンス) の例から作られる記録の一部です。

```mermaid
flowchart LR
    T1["Topic<br/>監視ツールBの導入計画"] -->|所属| C1["Claim c1<br/>資産番号MON-042の監視ツールBの導入は計画中…"]
    T1 -->|所属| C2["Claim c2<br/>検証環境では、明日から資産番号MON-042の監視ツールBを使う"]
    C1 -->|根拠| M1["Memory m1"]
    C2 -->|根拠| M3["Memory m3"]
    C2 -->|根拠| M1
    E1["Entity B（組1）"] -->|関連・適用対象| C1
    E1 -->|関連・適用対象| C2
    E2["Entity 田中（組1）"] -->|関連| C1
    E3["Entity B（比較元）"] -->|関連・適用対象| C4["Claim<br/>資産番号MON-042のBは社内向けの監視ツール…"]
    E1 -->|所属| P["共通プロフィール B"]
    E3 -->|所属| P
    E4["Entity B（名前だけが一致）"] -->|所属| P2["共通プロフィール B（別の対象）"]
```

- **Topic の所属順と組の独立性**: `topic_member` は Topic と Claim の組だけを持ちます。所属 Claim は抽出した順（Claim の行番号順）に読み、`contents` の応答に並んだ順は使いません（プロンプトが順序を指定していないため）。Topic は組ごとに独立しており、別組に同じ対象の Entity が出ても Topic や Claim は統合しません。抽出時の Entity も残るため、共通プロフィールができた後も元の呼称で検索できます。
- **Entity と Claim の関係**: 「関連」と、その一部の「適用対象」の 2 つを `entity_claim.is_target` で区別します。
  - **関連**: その Entity についての主張、識別や説明の根拠になる主張、行為者・承認者・受信者などとして関わる主張。
  - **適用対象**: その Claim の位置付けと適用期間がその Entity に当てはまるもの。
  - 関係は Entity と一緒に公開し、書き換えません。Topic と Entity は所属 Claim の共有で結び付きます。

### Claimの根拠

Claim は解釈に使った Memory をすべて根拠（`claim_evidence`）に持ちます。主張そのものの発言だけでなく、必要な質問・回答・識別の文脈・相対時間の基準も含め、それぞれを独立の証拠とは数えません。根拠は入力に入れた Memory の範囲（Memory ID と Unicode スカラー値の範囲）で引用順に保持し、丸ごと入れた場合は範囲全体になります。

- 解釈に使った Memory をすべて入れる規則はプロンプトの指示です。
- 保存時に `core` が検証するのは、根拠が 1 件以上あり、その回の入力の Memory を重複なく指し、同じ Scope で範囲が本文長に収まることです（表をまたぐ検証のため `CHECK` ではなく Rust で確かめます）。
- 根拠は忘却の範囲を決めます（消す Memory を 1 つでも根拠に持つ Claim は消えます）。

### 共通プロフィールの設計

Entity が同じ対象であることは共通プロフィールへの所属（`entity_profile`・`entity_profile_member`・`entity_profile_name`、[entity_profiles.rs](../../crates/memnive-core/src/entity_profiles.rs)）で表します。

- **1 Entity = 1 所属・非統合**: 公開時に自分だけが所属するプロフィールを持ち、同一性判断で既存の 1 つへ移るか留まります。プロフィール同士は統合しません（別々にできたプロフィールは後から両方に当たる Entity が来ても分かれたままです）。移るのは判定を受けた比較元 Entity だけで、誤判断の影響を 1 件に留めます。
- **判断の 2 値と方針**: 判断は「同一」か「同一と確認できない」かの 2 値で、「別対象」の記録は持ちません。名前が合えば別対象と示す事実が文面にない限り同一とし、名前が合わなければ固有識別子の一致か同一の明記があるときだけ同一にします。共通プロフィールは検索候補を広げる材料であり、順位は本文一致と Vector の近さでも決まり最終結果は原文にたどれるため、厳密さよりまとまりを優先します（説明のない同名の別対象が 1 つにまとまることがあります）。
- **保持する属性と名前の非一意性**: プロフィールが持つのは名前と作った Entity だけです（説明は持ちません）。同名の別対象は同名の別プロフィールになります。プロフィールを読むときは名前に加えて作った Entity の説明を都度読んで返し、メンバーの Entity ID も返すため呼び出し側が別名を導けます。
- **名前の出典制限**: LLM が提案する新しい名前は、比較元の名前・説明・Claim 本文にそのまま現れる文字列に限ります（候補側にしかない呼び方が入り、候補 Memory の忘却後も残るのを防ぐため）。
- **作った Entity の離脱と引き継ぎ**: 名前を作った Entity が忘却または別プロフィールへ移動したときは、残ったメンバーのうち行番号が最小の Entity が引き継ぎ、その Entity の名前を新しい名前にします。メンバーが残らなければプロフィールはそこで閉じます。
- **記録期間と知識の字句索引**: 所属と名前は `known_from`・`known_to` の記録期間を持ち、移動・改名時は古い版を閉じて新しい版を足します。プロフィールの名前は版ごとに `knowledge_fts` に入れ、閉じた名前も記録時点検索のために残し、名前を作った Entity を消すとき（忘却・作り直し・Scope 削除）だけ索引から外します（公開時に Entity 1 件あたり 1 行、改名ごとに 1 行増えます）。

同一性判断の入力組み立てと保存時の所属・名前遷移の詳細は [知識グラフ構築パイプラインとAPI部品](knowledge-pipeline.md#3-同一性判断entity) を参照してください。

---

## 時間軸と位置付け

### 4つの時間軸と解決規則

| 軸 | 意味 | 持つ場所 |
| --- | --- | --- |
| 適用期間 | 内容がどの期間に当てはまるか | Claim の `claim_time`（`valid_from`・`valid_to`） |
| 発生時刻 | 出来事が起きた日や時間帯 | Claim の `claim_time`（`occurred_from`・`occurred_to`、なければ行なし） |
| 記録期間 | システムが記録として持っていた期間 | `known_from`・`known_to` |
| 発言日時 | 原文がいつ言われたか | Memory の `occurred_at`（抽出の読む順と検索の期間・並び順では、なければ `saved_at` で代用） |

- **期間の表現**: 期間は開始を含み終わりを含まない半開区間 `[start, end)` です。
  - 適用期間の境界は不明（`unknown`）・無期限（`unbounded`）・絶対（日付か日時）・相対（基準 Memory からの日数）の 4 種を区別します。
  - 発生時刻は根拠内の基準 Memory と、時刻に解決できる絶対の開始・終わり（開始 < 終わり）を持ちます。
  - 絶対と相対の境界は保存時に解決した UTC 時刻（`resolved_at`）も持ちます。
- **タイムゾーン解決の規則**:
  - LLM 入力の `observedAt` は Memory の `saved_time_zone` による時差なし現地時刻です（発言日時がなければ `null`）。
  - 相対境界は基準 Memory の発言日時を `saved_time_zone` の日付に直して日数を足し、その日の 0 時に解決します（発言日時がなければ未解決のまま保存し、`saved_at` では代用しません）。
  - LLM が返す時差なしの日付・日時は、適用期間の絶対境界なら根拠先頭の Memory、発生時刻なら指定された基準 Memory の `saved_time_zone` で解決します（日付のみはその日の 0 時）。原文に別タイムゾーンの指定があれば Claim 本文に残し、保存境界は `saved_time_zone` の解決値を使います。
  - 現地時刻が重複する（DST 終了）ときは早い方、存在しない（DST 開始で飛ぶ）ときは飛んだ区間の終わりの時刻を使います。
  - 1 日未満の相対表現（「2 時間後」など）は本文に残し境界にはしません。
  - Claim・Memory とも書き換えないため、解決済み時刻や発言日時を後から変えません。
- **位置付け（`position`）**: `asserted`・`proposed`・`planned`・`approved`・`performed`・`withdrawn`・`unconfirmed` の 7 つ、または分類できなければなし（`null`）です。

### 記録時点の履歴と単調性

| 記録 | 持つ時刻 | 意味 |
| --- | --- | --- |
| Claim・Topic・Entity | `known_from` | 公開した時刻。`NULL` は抽出途中の非公開記録。閉じません |
| 共通プロフィールの所属と名前 | `known_from`・`known_to` | 記録期間。移動時と改名時に閉じます |

- **単調性**: 記録時刻を付ける書込み（保存・公開・判断・失効など）は、同一トランザクションで `core_state.last_write_at` を進めます。システムの時計が戻っていても直前の値の 1 ミリ秒後以降の時刻で書くため、固定した記録時点以下の時刻で後から公開や失効が記録されることはありません。
- Vector の保存や Scope 名・別名の更新など記録時刻を付けない書込みは `last_write_at` を進めません。復元では元 DB と写しの大きい方を引き継ぎます。
- 記録時点（`known_at`）を指定した読取りの可視性規則は [検索・読取り設計](search.md#記録時点) を参照してください。忘却と作り直しで消した記録は過去の記録時点でも戻りません。

---

## Memoryの保存

### Scope

Scope は ID・名前・別名（git remote・表示名・取込みラベル）・プロジェクトパスを持ち、`create_scope`・`update_scope`・`list_scopes` で管理します（[scope.rs](../../crates/memnive-core/src/scope.rs)）。
- 別名は「種類と値の組」で一意です（同じ文字列でも別種類なら併用できます）。
- プロジェクトパス（1〜4,096 字）は Environment ごとに持ち、「Environment とパスの組」で一意です。同じパスが別の端末では別のプロジェクトを指しうるためです。`update_scope` は指定した Environment の分だけを入れ替え、ほかの Environment のパスは残します。使用中の組は `ScopeConflict`、知らない Environment は `Invalid` で拒みます。パスから Scope を探す操作は持たず、呼び出し側が `list_scopes` の結果から探します。
- 知らない Scope ID や削除中（名前が `NULL`）の Scope ID は `UnknownScope` で拒みます（`save_many` はその入力だけを不正として飛ばします。読取り続き要求での例外は [検索・読取り設計](search.md#読取りの操作) を参照）。

### Environment

Environment は Memory を保存した端末の OS 環境です（[environment.rs](../../crates/memnive-core/src/environment.rs)）。Scope を分けず、Memory に付けます。使うのは読取りの絞り込みと表示だけで、忘却・Scope の削除・作り直し・LLM の入力・同一性判断・Vector は Environment で分岐しません。

- **ID**: 呼び出し側が渡す 16 バイトです。`core` は中身を解釈しません。既定の Environment は持たず、保存では必ず指定します。
- **`register_environment`**: ID と端末情報（端末名・OS・OS の版、各 1〜64 字）を受け取ります。行がなければ作ります。最新の端末情報と同じなら何も書かず、違えばその時刻からの履歴を 1 行足します。
- **`list_environments`**: すべての Environment を、端末情報の履歴（古い順）と、最後に Memory を保存した時刻付きで返します。この時刻は読むときに索引から求め、Memory がなければ `None` です。削除中の Scope の Memory は数えません。
- **削除の操作はありません。** Memory をすべて忘却しても、Environment と端末情報の履歴は残ります。
- **知識への転記**: Claim・Topic・Entity は、公開のときに、抽出のまとまりの Memory の Environment を受け継ぎます。1 つの会話の Memory は必ず 1 つの Environment に属するため（下の保存の検査）、まとまりの Environment は 1 つに決まります。共通プロフィールは Environment をまたいでまとまります。

### 保存の入力

`save` の入力（`SaveInput`）は Scope ID・Environment ID・タイムゾーン・話者・本文・発言日時・Source タグ・会話 ID・重複判定キーの 9 項目で、Scope ID・Environment ID・本文以外は省略可能です（[memory.rs](../../crates/memnive-core/src/memory.rs)）。`core` が入力 ID・保存時刻（`saved_at`）を付与し、本文と字句索引を同一トランザクションで保存してコミット後に入力 ID を返します。

`save_observed_now` は `occurred_at` 省略時に保存時刻を補い、補った値を重複判定から除きます。`get_many` は指定 Scope 内の Memory を 1 回のスナップショットで重複なく返します（順不同、不在の ID は省略）。`conversation_summaries` は指定順に `list_conversations` と同じ会話概要を返し、Scope 内に Memory がない会話を省きます。

| 項目 | 制約 |
| --- | --- |
| 本文 | 1〜1,048,576 字（空白のみ可、分割しない） |
| 話者 | 1〜128 字 |
| Source タグ | 1〜500 字 |
| 発言日時 | UTC Unix ミリ秒で 0 以上 |
| Environment ID | 登録済みの Environment。知らない ID は `Invalid`（`save_many` はその入力だけを不正として飛ばす） |
| タイムゾーン | IANA の名前。省略時は `core` が動くマシンのゾーン。解釈できない値は `Invalid`。`saved_time_zone` として保存する |
| 会話 ID | 16 バイト。同一 Scope の既存入力 ID と同じ値は重複判定より先に拒否（会話 ID なしのまとまり ID との衝突を防ぐため）。同一 Scope の同じ会話 ID に別の Environment の Memory がある場合は、重複判定の後に同じ理由（`conversation_id`・`Reserved`）で拒否 |
| 重複判定キー | 任意のバイト列。DB にはキーの SHA-256 と保存内容ハッシュを保持 |

- 字数は Unicode スカラー値で数え、空文字列と NUL 文字を含む文字列は拒みます（スキーマにも同じ `CHECK` があります）。
- **重複判定**: 同一 Scope 内で照合します。同じキーで保存内容（話者・本文・発言日時・Source タグ・会話 ID）が一致すれば保存せず最初の入力 ID を返し、異なれば `Conflict` です。保存内容に Environment とタイムゾーンは含めません。同じキー・同じ内容の再送は、Environment が違っても重複として扱います（会話と Environment の検査は重複判定の後に行います）。別 Scope のキーとは照合しません。キーは Memory 行にあるため、忘却後に同じキーで再送すると新しい入力になります。
- `save_observed_now_reusing_conversation`（単件のみ）は `save_observed_now` と同様に保存しますが、同じキーの再送時は保存済みの会話 ID（`NULL` を含む）で内容を照合し、最初の入力 ID を返して元の会話を変更しません。キーは会話 ID なしでも Scope 内で一意にする必要があり、会話 ID の違いだけでは `Conflict` になりません。採用された会話 ID を後続保存に使う場合は `get` で確認します。予約済み入力 ID の検査は重複判定より先に行い、忘却や Scope 消去（`clear_scope`）でキーが外れると再送は新規保存になります。
- **一括保存（`save_many`）**: 1 トランザクションで保存し、入力ごとに保存・重複・競合・不正（理由付き、不明 Scope 含む）を返します。

### 長い本文の区切り

保存・字句検索・`get` は 1 件を分割せず 1 行で扱います。長さ上限がある用途（Vector と Claim 抽出）はその場で上限に合わせて区切ります（[text/split.rs](../../crates/memnive-core/src/text/split.rs)）。
公開 API の `first_piece` を使うと、上限に収まる先頭の 1 片を取得できます。`fits` は一度ある接頭辞を拒んだら、それより長い接頭辞もすべて拒む単調な判定にします。空文字列や先頭の 1 文字（Unicode スカラー値）も収まらない場合は `None` を返します。

- 境目は **空行（段落）→ 文 → 語 → 書記素 → 文字（Unicode スカラー）** の優先順で選び、片をつなぐと元の本文に戻ります。
- 文字で割るのは先頭の書記素 1 つだけで上限を超える場合に限り、分割されるのもその書記素のみです（1 文字も入らない上限でなければ任意の本文を区切れます）。
- 各片は入力 ID と文字範囲で指します。

---

## ライフサイクル概観

```mermaid
flowchart TD
    SAVE["1. save<br/>原文と字句索引を保存"]
    WAIT["呼び出し側が待機<br/>未処理 Memory の最後の保存時刻から待つ"]
    PLAN["2. plan<br/>Claim を抽出して非公開保存"]
    CONTENTS["3. contents<br/>組ごとに Topic・Entity を作成"]
    PUBLISH["4. 一括公開<br/>知識字句索引・単独プロフィール・同名候補"]
    VECTORS["5. run_vector_step<br/>Memory・Claim・Entity の Vector と候補の組"]
    ENTITY["6. entity<br/>候補プロフィール選択または新プロフィール命名"]
    SAVE --> WAIT --> PLAN --> CONTENTS --> PUBLISH
    PLAN -.->|残チャンク| PLAN
    CONTENTS -.->|残グループ| CONTENTS
    PUBLISH --> VECTORS --> ENTITY
    PUBLISH --> ENTITY
```

1. **保存（`save`）**: 保存直後から原文を字句検索できます。会話の未処理 Memory の最後の保存時刻から呼び出し側が指定した待ち時間が過ぎたまとまりが `plan` の対象になります。処理済み会話に発言が足されると、追加分が次の回で読まれます。
2. **Claim 抽出（`plan`）**: 同じ Scope・会話の未処理 Memory を発言日時（なければ保存時刻）と `row_id` 順に読み、初回貸出しで最大行番号と全チャンクを固定します。検証を通った Claim は非公開で保存されます。
3. **Topic・Entity 作成（`contents`）**: 抽出した Claim を上限ごとのグループ（組）に分けて送り、組ごとに Topic と Entity を作ります（原文は送りません）。
4. **一括公開**: 全グループの保存完了時（Claim が 0 件なら `contents` を呼ばず）に、まとまりの Claim・Topic・Entity をまとめて公開し、`knowledge_fts` と `extraction_done` を更新します。同時に各 Entity の単独プロフィールと、同名プロフィールとの候補の組（最大 5 件）を書きます。
5. **Vector 保存（`run_vector_step`）**: Memory・Claim・Entity の Vector を保存し、Entity の名前・説明の Vector 保存時に近いプロフィールとの候補の組（最大 5 件）を書きます（LLM 段階を進める場合の Vector 必須前提と `entity` 待ち制御は [知識グラフ構築パイプラインとAPI部品](knowledge-pipeline.md#パイプラインの全体像と3段階一覧) を参照）。
6. **同一性判断（`entity`）**: 候補の組のうち行番号が大きい比較元 Entity を、相手の所属プロフィールと比べて移動または命名します。

段階の順序はデータで決まるため呼び出し側はどの段階からでも処理できます。各段階の入出力・リース・バッチ・Vector・API 部品の詳細は [知識グラフ構築パイプラインとAPI部品](knowledge-pipeline.md) を参照してください。

---

## 忘却・変化と誤り・作り直し・Scopeの削除

### 忘却（`forget`）

`forget` は書込み Scope 内で指定された入力 ID の Memory と派生知識を 1 トランザクションで消します（[delete/forget.rs](../../crates/memnive-core/src/delete/forget.rs)）。該当 Scope にない ID は飛ばし、消した入力 ID を渡された順に 1 回ずつ返します。墓標は残さず、確定後にメモリ上の検索語 Vector キャッシュをすべて消去します（[検索・読取り設計](search.md#検索語の-vector-の使い回し)）。

| 消すもの | 範囲 |
| --- | --- |
| 原文 | 本文・字句索引・全接続先の Vector と失敗印・`extraction_done` |
| Claim | 消す Memory を根拠に 1 つでも持つ Claim のすべて（本文・根拠・時刻・Vector と失敗印・索引・Topic 所属・Entity 関係） |
| Entity | 消す Claim と同じ組の Entity のすべて（呼称・別名・説明・Vector と失敗印・索引・Claim 関係・候補の組） |
| 共通プロフィール | 消す Entity の所属（閉じた版も含む）と、消す Entity が作った名前（過去版も含む）とその索引。残存メンバーの所属は変えず、名前を作った Entity が消えた場合は最小行番号のメンバーが名前を引き継ぎます |
| Topic | 消す Claim と同じ組の Topic のすべて（行・所属・索引） |
| 進行中の抽出 | 消す Memory のまとまりで進行中の途中状態と、そのまとまりの非公開 Claim・Topic・Entity・組のすべて |

- **組の Topic・Entity を全削除する理由**: 組の Claim 全体から LLM が見出し・呼称・別名・説明を作るため、別の Claim の内容が写っている可能性があるためです。消す Memory を根拠に持たない同組の Claim は ID を保ちます。
- **残った Claim の作り直し**: Claim が残った組には `section_rebuild` の印を付け、原文は読み直さず残った Claim だけで `contents` を再実行します（全件が 1 回に収まらなければ札のみ返り作り直されません）。Claim が 0 件の組は組ごと消します。
- **リース・失敗印の扱い**: 影響したリースと連続失敗数を同一トランザクションで失効させ、次の貸出しで残存 Memory の範囲を再固定します。まとまりの `plan`・`contents` と影響組の `contents` の失敗印は解除します。
- **共有根拠を持つ残存原文**: 消した Claim が残存原文も根拠にしていた場合、その原文が抽出済みなら自動で知識に戻りません（原文は `find` で見つかります）。知識に戻すには会話の作り直しを使います。原文を残して Claim や Topic だけを忘れる操作や再生成抑止の印はありません。

### 変化と誤り

Memory は書き換えないため、内容の変化や誤りは新しい Memory を保存して積み重ねで表します。Claim の新旧関係は記録期間・適用期間・位置付けと根拠の発言日時から読む側が判断します。誤って保存した記録や消したい記録は `forget` で消し、Memory は正しいが LLM が誤った知識を作ったときは作り直しを使います。

### 作り直し

対象の知識を消してから最初から抽出し直し、新しい ID を付けます（[delete.rs](../../crates/memnive-core/src/delete.rs)）。作り直しの間はその会話の知識が検索に出ませんが、原文は `find`・`search` で引き続き検索できます。

| 操作 | 動き |
| --- | --- |
| `rebuild_conversation` | 会話（会話 ID なしは入力 ID）の Claim・Topic・Entity・共通プロフィール所属/名前・索引・Vector・組・`section_rebuild`・途中状態・抽出記録を 1 トランザクションで消し、`extraction_done` と `plan`・`contents` の失敗印を外して関連リースを失効させます。消した公開済み Topic 件数を返します |
| `rebuild_topic` | 指定 Topic が属する会話を同様に作り直し、消した公開済み Topic 件数を返します（Topic がなければ未取得） |
| `rebuild_conversations` | `list_conversations` で選んだ複数会話の知識を 1 回の書込みで消し、Memory は残します。重複 ID は 1 回だけ数え、Memory のない ID は飛ばし、対象会話数と消した公開済み Topic 件数を返します |
| `list_outdated_conversations` / `rebuild_outdated_conversation` | 古いプロンプトや受け入れない生成で抽出した会話を一覧し、書込み内で依然古いことを再確認してから作り直します |

古い会話の判定や Worker での段階的移行・中断再開手順は [知識グラフ構築パイプラインとAPI部品](knowledge-pipeline.md#プロンプト生成を変えたとき)、`list_conversations` の仕様は [検索・読取り設計](search.md#会話取得書き出し) を参照してください。

### Scopeの削除

| 操作 | 動き |
| --- | --- |
| `delete_scope` | Scope 名を `NULL` にして別名とプロジェクトパスを消し、当時の Memory 件数を返して戻ります。以降は原則 `UnknownScope` です。続きの要求では `find`・`related`・`profiles` は削除した Scope を空として扱い、`profile_history` は `None` を返します。`recent_conversations` は毎ページ確認し、`UnknownScope` を返します |
| `clear_scope` | 名前のない隠し Scope を作って原文と知識の持ち主を付け替え、途中状態・失敗印・抽出記録を最初の書込みで消し、当時の Memory 件数を返して戻ります。元の Scope は空のまま即座に使え、名前・別名・プロジェクトパス・LLM 使用量記録は残ります |

- どちらも最初の書込み確定後に検索語 Vector キャッシュを全消去し、中身を消す専用スレッドの完了は待ちません。
- **最初の書込みコスト**: 1 回の書込みの間だけ他書込みが待ちます。`delete_scope` は Memory 件数に比例、`clear_scope` は付け替え行数に比例します（合成データ：Memory 40,000・Claim 20,000・Entity 4,000・8 次元 Vector で `clear_scope` 応答約 0.46 秒・バックグラウンド消去完了約 10.8 秒、100,000 件で約 1.1 秒・約 34 秒）。
- **見えない扱い**: ID のみで記録を指す操作や Scope 横断集計は、名前のない隠し Scope の記録を存在しないものとして扱います。
- **見えなくなる時点とファイルから消える時点**:
  - 操作から見えなくなるのは最初の書込み確定時点です（専用スレッドが全文索引をまとめ終えるまで語が内部に残ることがありますが検索には出ません）。
  - ファイルから物理消去されるのは、専用スレッド（`db/sweeper.rs`）が消し終えて `wal_checkpoint(TRUNCATE)` が通った時点です。それ以前のバックアップには途中状態が残り、復元後に専用スレッドが続きから消します。
  - 専用スレッドの段階削除・`secure_delete`・WAL 切り詰めの物理詳細は [DBの設計](database.md#削除とファイル) を参照してください。

---

## 書き出しとバックアップ

### 書き出し（`export_memories`）

`export_memories` は Scope の Memory を全属性・全文・会話 ID 付きで `row_id` 順のページで返します。Claim・Topic・Entity・判断・Vector は返さず、取込み先で作り直します（JSONL の形を知識スキーマの変更から切り離すため）。公開版の間で `core` を上げるときは、JSONL を使わずに `Core::open` が DB を移行します（[DBの設計](database.md#スキーマ版と互換性)）。

- JSONL の行・ヘッダ・フッタ Hash は呼び出し側が作ります。取込み時は元の入力 ID から作った重複判定キーと会話 ID を付けて `save_many` に渡すと、再取込みで重複せず同じ会話単位で抽出されます。
- 忘却記録は運ばないため、取込み先に既存する原文・知識は元で忘却済みでも残ります。
- 取込みは新しい保存になるため、入力 ID・保存時刻は取込み先で付け直されます。タイムゾーンは、書き出した値が IANA の名前なら、呼び出し側が `time_zone` に渡して引き継げます（省くと取込み先のマシンのゾーンになり、日時境界の再解決結果が変わる場合があります）。
- 書き出す属性に Environment ID を含みます。取込み先にない Environment は、取込みの前に `register_environment` で登録します。端末情報を運ぶのは呼び出し側です。
- ページごとの読取りであり全ページ共通のスナップショットはありません（続き位置は直前ページの最大 `row_id` のみのため、途中の新規保存は後ページに入り、途中の忘却は入りません）。

### バックアップと復元

`backup` は開いたまま DB 全体の写しを 1 ファイルで作り、`Core::restore` は DB を閉じた状態で写しを戻します。

- 復元のたびにランダムな復元 ID（`restore_id`）を採番するため、復元前に配った `find`・`related`・`profiles`・`profile_history`・`recent_conversations` の cursor と `entity` 準備の札は `CursorExpired`／`Stale` で確実に失効します。
- 忘却記録を持たないため、復元するとバックアップ後に忘却した内容も戻ります。新しい版の `core` で作った写しは、古い `core` では復元できません（[DBの設計](database.md#スキーマ版と互換性)）。
- ファイル権限・スナップショット固定・整合性検証・WAL 処理の物理詳細は [DBの設計](database.md#バックアップと復元) を参照してください。

---

## 実装の入口

| 確認したい箇所 | 主な実装 |
| --- | --- |
| 公開 API 全体 | [lib.rs](../../crates/memnive-core/src/lib.rs) |
| スキーマ定義 | [schema.sql](../../crates/memnive-core/src/schema.sql)、[schema.rs](../../crates/memnive-core/src/schema.rs) |
| 接続・取消し・記録時刻 | [db.rs](../../crates/memnive-core/src/db.rs)、[db/open.rs](../../crates/memnive-core/src/db/open.rs)、[cancel.rs](../../crates/memnive-core/src/cancel.rs) |
| Scope・Environment と保存・本文分割 | [scope.rs](../../crates/memnive-core/src/scope.rs)、[environment.rs](../../crates/memnive-core/src/environment.rs)、[memory.rs](../../crates/memnive-core/src/memory.rs)、[text/split.rs](../../crates/memnive-core/src/text/split.rs) |
| 共通プロフィール | [entity_profiles.rs](../../crates/memnive-core/src/entity_profiles.rs) |
| 時間の境界とタイムゾーン | [model.rs](../../crates/memnive-core/src/model.rs)、[time/bounds.rs](../../crates/memnive-core/src/time/bounds.rs)、[time/zone.rs](../../crates/memnive-core/src/time/zone.rs) |
| 忘却・作り直し・Scope 削除 | [delete.rs](../../crates/memnive-core/src/delete.rs)、[delete/forget.rs](../../crates/memnive-core/src/delete/forget.rs)、[delete/records.rs](../../crates/memnive-core/src/delete/records.rs)、[delete/scopes.rs](../../crates/memnive-core/src/delete/scopes.rs)、[db/sweeper.rs](../../crates/memnive-core/src/db/sweeper.rs) |
| バックアップ・復元 | [db/backup.rs](../../crates/memnive-core/src/db/backup.rs)、[db/backup/windows.rs](../../crates/memnive-core/src/db/backup/windows.rs) |
