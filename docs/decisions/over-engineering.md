# 過剰実装と判断した指摘一覧

- **基準コミット**: 初回基準 `92a4b2e`（2026-11-23 作成、以降の後続レビュー判断を追記・更新）
- **位置づけ**: 2026-11-22〜2026-11-23 の包括レビュー・Entity 同一性判断レビューおよび後続レビューで挙がった項目のうち、**現時点では過剰実装・対応不要・先送り妥当と合意した指摘**をまとめた専用ドキュメントです。
- **運用方針**: 今後のレビューや改修で、同じ前提のまま同種の指摘が繰り返されるのを防ぐための判断記録として使います。想定データ規模・運用形態・脅威モデルなどの前提が変わった項目のみ再検討します。

## 目次

- [判断の前提（共通の線引き）](#判断の前提共通の線引き)
- [1. DB・ファイル・復元・並行性](#1-dbファイル復元並行性)
- [2. Scope 削除・忘却](#2-scope-削除忘却)
- [3. SQL 実行計画・索引・状態表](#3-sql-実行計画索引状態表)
- [4. 検索・`find`・テキスト処理](#4-検索findテキスト処理)
- [5. LLM 連携・Entity 同一性判断・API クライアント・使用量](#5-llm-連携entity-同一性判断api-クライアント使用量)
- [6. 過去レビューで見送り後に解消・対象外となった項目（参考）](#6-過去レビューで見送り後に解消対象外となった項目参考)

---

## 判断の前提（共通の線引き）

1. **単一プロセス所有・本人権限のローカル専用フォルダ**: 同一ユーザ空間内でのレース攻撃や、外部ツールで手動改ざんされた DB は脅威モデル外とする（[アーキテクチャとデータモデル](../design/architecture.md#coreと呼び出し側workerの責務分担)、[DBの設計](../design/database.md#dbを開く)）。
2. **`core` と Worker の責務分離**: 認証・認可・秘密鍵管理・cursor 署名・スケジューリングは Worker 側が受け持ち、`core` に持ち込まない（[アーキテクチャとデータモデル](../design/architecture.md#全体構成と責務の境界)）。
3. **状態表・Job 表・重複列を安易に増やさない**: 未処理はデータ表から判定する設計を基本とし、`scope_id` の複製や管理用の状態列は実測負荷と保守コストを比べて割に合う場合のみ導入する。
4. **実測に基づく最適化**: 低頻度操作や定常負荷が軽微な箇所への先回り最適化・マイクロ最適化は避け、実データや計測でボトルネックが確認されてから着手する（[検索・読取り設計](../design/search.md#思い出すsearch)）。
5. **極小エッジケースや見た目揃えのための複雑化を避ける**: 既存層で保護済みである点、実害がほぼない点、またはスキーマ・プロンプト指紋への波及が大きい変更は入れない。

---

## 1. DB・ファイル・復元・並行性

| 項目 | 箇所 | 過剰／対応不要と判断した理由 |
| --- | --- | --- |
| 隣接ファイル（`.lock`/`-wal`/`-shm`）の symlink 検査と `O_NOFOLLOW` による TOCTOU 対策 | [db/open.rs](../../crates/memnive-core/src/db/open.rs)（`reject_symlink`）, [db/backup.rs](../../crates/memnive-core/src/db/backup.rs)（`reject_destination`） | [アーキテクチャとデータモデル](../design/architecture.md#coreと呼び出し側workerの責務分担) で DB フォルダ自体を本人権限に限定する前提のため、同一ユーザ空間内でのレース攻撃は脅威モデル外。誤設定防止としては現行の DB パス検査で十分（強いて言えば `backup` の `try_exists()` を `symlink_metadata` にする 1 行修正のみ任意）。 |
| 壊れた既存 DB 上への `Core::restore` 強制上書きオプション追加 | [db/backup.rs](../../crates/memnive-core/src/db/backup.rs)（`Core::restore`）, [DBの設計](../design/database.md#バックアップと復元) | `restore_id` 導入により既存 DB を退避してから復元しても旧 `find` cursor は確実に失効する。`core` の DB か確かめずに上書きする API を足しても退避と結果が同じであり、API 面を増やすだけになる。 |
| 外部 `ALTER` 等による DDL クォート揺れの吸収、および定義・`secure-delete` 以外の任意行内容検査 | [db/open.rs](../../crates/memnive-core/src/db/open.rs)（`require_schema`）, [DBの設計](../design/database.md#スキーマと-fts5-の検証) | 外部からスキーマや行を手動改ざんした DB はサポート対象外であり、厳格に拒む方が安全。スキーマ版と定義の完全一致、FTS5 `secure-delete` の検査で十分。公開後に初めて移行を入れるとき、`ALTER TABLE` が残す DDL の揺れと合わせて比べ方を見直す（[DBの設計](../design/database.md#スキーマ版と互換性)）。 |
| `delete_seq` 更新への RAII ガード追加 | [db.rs](../../crates/memnive-core/src/db.rs)（`Core::write_with`） | `COMMIT` が通常のエラーを返しても 2 回目の加算は必ず実行される。未加算になり得るのは `execute_batch("COMMIT")` がパニックする経路のみで実害がほぼない。 |
| `Cancel` への待ち手登録・起床機構の追加（`lease` / `raised` の 20ms ポーリング、`sweeper` の 1ms 待機廃止）および `transport()` のリトライ化 | [db.rs](../../crates/memnive-core/src/db.rs)（`Connections::lease`）, [cancel.rs](../../crates/memnive-core/src/cancel.rs)（`Cancel`）, [api/transport.rs](../../crates/memnive-core/src/api/transport.rs)（`transport`, `raised`）, [db/sweeper.rs](../../crates/memnive-core/src/db/sweeper.rs)（`run`） | `Cancel` に待ち手登録を持たせると状態管理が複雑になる。20ms ポーリングは同時待機数・LLM 呼出し規模で CPU 誤差未満、`sweeper` の 1ms 待機も Scope 削除と前景書込みが重なる瞬間だけのため実害がない。ランタイム／TLS クライアント構築失敗は環境異常でありリトライしても復旧しない。 |
| `update_scope` の別名削除での `mark_deleted()` 呼出し | [scope.rs](../../crates/memnive-core/src/scope.rs)（`Core::update_scope`） | Scope 名や別名は Memory 本文のような厳密忘却対象ではなく、次の削除または DB クローズ時に WAL は切り詰められる（Scope 名上書きも同様に呼ばない）。 |
| FTS5 削除後の `merge(-1)` と `PRAGMA secure_delete = ON` への追加細工 | [delete.rs](../../crates/memnive-core/src/delete.rs), [delete/scopes.rs](../../crates/memnive-core/src/delete/scopes.rs)（`merge_indexes`）, [schema.sql](../../crates/memnive-core/src/schema.sql)（`memory_fts`, `knowledge_fts`） | `secure-delete`・段階 `merge`・`wal_checkpoint(TRUNCATE)` の組み合わせで FTS5 の `t_data`/`t_idx` 実データから削除トークンは完全に消去されており、追加の対策は不要。 |

---

## 2. Scope 削除・忘却

| 項目 | 箇所 | 過剰／対応不要と判断した理由 |
| --- | --- | --- |
| `clear_scope` の O(1) 化（内部パーティション ID の導入） | [delete/scopes.rs](../../crates/memnive-core/src/delete/scopes.rs)（`Core::clear_scope`） | `clear_scope` は低頻度操作であり、これを O(1) にするためだけに全テーブルの外部キー・クエリ構造を複雑にするのは割に合わない（行数比例である事実は [アーキテクチャとデータモデル](../design/architecture.md#scopeの削除) に明記済み）。 |
| Scope 削除の `merge_indexes` に状態列や空 Scope 判定を追加 | [delete/scopes.rs](../../crates/memnive-core/src/delete/scopes.rs)（`merge_indexes`） | 「隠し Scope 行のみで再開可能にし、余計な状態を持たない」設計意図に照らすと、空 Scope 削除時や他 Scope 書込み中の余分なマージを避けるためだけに状態列を増やすのは過剰。 |
| `purge_batch` の `memory_input` 削除直後に `if remaining == 0` の早期 return を追加 | [delete/scopes.rs](../../crates/memnive-core/src/delete/scopes.rs)（`purge_batch`） | `remaining == 0` のまま `section` の `LIMIT 0` が 1 回走るだけで実害も書込みもなく、分岐追加のメリットが薄い。 |

---

## 3. SQL 実行計画・索引・状態表

Core は DB の所有者として `llm_request`、`llm_batch`、`llm_retry_count` を保持します。Worker は実行時機を決め、これらの記録を使って送信・回収・削除を再開します。

| 項目 | 箇所 | 過剰／対応不要と判断した理由 |
| --- | --- | --- |
| `plan` の未処理判定・`missing_vector_chunks` の既処理行スキップ用状態表・状態列の導入 | [llm/extraction.rs](../../crates/memnive-core/src/llm/extraction.rs)（`list`）, [vector/storage.rs](../../crates/memnive-core/src/vector/storage.rs)（`missing_vector_chunks`） | 「未処理は元データから判定し、リースは貸出し時に作る」中核設計を崩してまで今変えるべきではない。数十万行規模で実測ボトルネックになってから部分索引やカーソルを検討すればよい。 |
| `bulk vectors` 時の `Stage::Entity` 一覧走査向け専用 SQL・キャッシュ・準備状態表の追加 | [llm/entity.rs](../../crates/memnive-core/src/llm/entity.rs)（`list`, `ready_matches`） | `hot_entity` 500 件の実測で `steady` 合計 26.2 ms（最大 0.348 ms）、`bulk` 585.1 ms（最大 10.488 ms）、`bulk vectors` 3,305.8 ms（最大 22.290 ms）。読取り専用であり、直列の 500 回 LLM 呼出し時間に比べて十分小さいため、準備と共通の `ready_matches` を分岐させたり状態表を足したりするのは割に合わない。 |
| `section_rebuild` への `scope_id` 列と `(scope_id, section_row_id)` 索引の追加 | [llm/extraction.rs](../../crates/memnive-core/src/llm/extraction.rs)（`SECTION_REBUILDS_SQL`） | 印を書くのは忘却時のみで `contents` が進めば消える。別 Scope に 5 万件あっても一覧 1 回 2〜3 ms（読取り接続上）であり、印がなければ 0 行走査。`section.scope_id` を二重管理すると忘却と `clear_scope` で整合維持コストが増えるため過剰。 |
| `search::semantic`・`vector::load_peers` の `target_id` 単位走査解消のための `*_vector` 表への `scope_id` 複製・索引追加 | [search/candidates.rs](../../crates/memnive-core/src/search/candidates.rs)（`semantic`）, [vector/storage.rs](../../crates/memnive-core/src/vector/storage.rs)（`load_peers`） | `*_vector` 表に `scope_id` を複製・索引追加すると、`clear_scope` の付け替えや忘却時の整合・書込みコストが増える。多数 Scope での実測ボトルネックが出るまでは現状維持が妥当。 |
| `export_memories` 向けの `memory_input(scope_id)` 索引または `CAST(scope_id AS BLOB)` 式索引の追加 | [memory.rs](../../crates/memnive-core/src/memory.rs)（`Core::export_memories`）, [DBの設計](../design/database.md#実行計画の固定) | `memory_input(scope_id)` は他の読取り 16 件の実行計画を変えて悪化させる。式索引も Memory 保存ごとの索引書込みが増え「書出しだけが同じ式を使う」暗黙制約がコードから見えにくいため、`NOT INDEXED` で十分。 |
| `entity_candidate` の `OR` 削除を分割 | [delete/records.rs](../../crates/memnive-core/src/delete/records.rs)（`delete_entity_rows`） | SQLite 3.54.0 の `EXPLAIN QUERY PLAN` で両側索引を使う `MULTI-INDEX OR` になることを確認済みのため、書き換える必要がない。 |
| `find`・`related` の Claim 検索時の相関サブクエリ展開の最適化 | [cursor.rs](../../crates/memnive-core/src/cursor.rs)（`ordered_by`）, [find/query.rs](../../crates/memnive-core/src/find/query.rs), [related.rs](../../crates/memnive-core/src/related.rs)（`page_sql`） | SQLite のフラット化で `at` の相関サブクエリが複数回展開されるが、`find` の既定対象は Memory のみ、`related` で Claim が並ぶのは 1 つの記録の 1 歩先だけであり、実測上の問題が出るまで触る必要はない。 |
| 全 SQL の実行計画を一括・機械的に検査する仕組みの導入 | テスト基盤全般 | Scope 単位で一覧を回すのが正しいクエリも混在しており機械的に線を引けない。重要なクエリだけ個別の計画回帰テストを置く現行方針で十分。 |

---

## 4. 検索・`find`・テキスト処理

| 項目 | 箇所 | 過剰／対応不要と判断した理由 |
| --- | --- | --- |
| `find` の cursor への HMAC 署名・暗号化導入 | [find/cursor.rs](../../crates/memnive-core/src/find/cursor.rs)（`Cursor`）, [cursor.rs](../../crates/memnive-core/src/cursor.rs) | `core` は秘密鍵も認可も持たない設計であり、cursor 署名を `core` に入れるのは責務逸脱。ローカル個人利用では `row_id`・`memory_max` の露出も実害が薄く、外部公開 API に流す場合は Worker 側で署名する責務分離で足りる。 |
| `best_lexical_match` / `first_match` の 1 パス化 | [text/lexical.rs](../../crates/memnive-core/src/text/lexical.rs)（`best_lexical_match`, `first_match`）, [find/query.rs](../../crates/memnive-core/src/find/query.rs) | 重複する `chars().collect()` は事実だが、実データの大半は短い会話文。[検索・読取り設計](../design/search.md#思い出すsearch) の方針どおり、`perf` や実運用で問題化してから着手するのが妥当。 |
| `related` の並べ方を、続きの位置から索引で読み始められる順（種類と `row_id` の順など）に変える | [related.rs](../../crates/memnive-core/src/related.rs)（`page_sql`） | 各ページで 1 歩先を全件並べ直すので、全ページを読む時間は 1 歩先の数の 2 乗になる（プロフィール 20,000 の Entity から 20 件ずつ約 9.9 秒）。それでも 1 ページは約 11 ms、Topic だけなら約 0.01 ms で、重いのは大きなプロフィールのメンバーを全部読むときだけ。`find` と同じ時刻の順を保ち、実データで問題になってから変える（2026-11-24 にユーザーが判断。変えるときは cursor を作り直す）。[計測値](../design/search.md#related-の計測値) |
| `search::conditions::valid` の `ValidPeriodMode::Overlap`＋片側 `Unknown` の扱い変更 | [search/conditions.rs](../../crates/memnive-core/src/search/conditions.rs)（`valid`）, [search/tests.rs](../../crates/memnive-core/src/search/tests.rs) | スキーマが `valid_from >= valid_to` を許容しているため、片端が `Unknown` のまま確定一致（`Matching`）にしない現行仕様は論理的に整合しておりテスト済み。 |
| 字句索引の規則を変えたときの索引の作り直し（再索引） | [text/index.rs](../../crates/memnive-core/src/text/index.rs)（`RULES_VERSION`）, [db/open.rs](../../crates/memnive-core/src/db/open.rs)（`require_schema`） | 公開前は移行を持たない方針。規則の版が違う DB は開くときと復元するときに拒むだけにし、DB を作り直してもらう。作り直しには長い書込み・キャンセル・`secure-delete` の扱いが要る（2026-11-24 にユーザーが判断）。公開後は、規則を変えたリリースで再索引による移行を実装する（2026-12-10 にユーザーが判断。[DBの設計](../design/database.md#スキーマ版と互換性)）。 |
| 検索で FTS5 が返した記録を解析し直す回数・量を減らす（日本語） | [text/lexical.rs](../../crates/memnive-core/src/text/lexical.rs), [search/candidates.rs](../../crates/memnive-core/src/search/candidates.rs) | 一致した記録を文ごとに解析し直すため、日本語では IPADIC の分だけ延びる（`perf search-loop lexical-common` の `PERF_JAPANESE`、よくある語の字句検索が Memory 8,000 件で ASCII の 45 ms に対して 188 ms、40,000 件で 291 ms に対して 985 ms。2026-12-27 に計測）。同じ日に、解析の中の正規化（`NFKC_Casefold`）を、変わらない文字列はまとめて判定する形に直した。結果は変えず、日本語の解析だけ約 25% 短くなった（直す前は 262 ms と 1,305 ms）。解析し直す構造は変えていない。[検索・読取り設計](../design/search.md#思い出すsearch) の「全件採点」の方針どおり、実データで遅いと分かってから上限や解析結果の保存を考える（2026-11-24 にユーザーが判断）。 |
| FTS5 の表の一覧を 1 つの定数にまとめる | [db/open.rs](../../crates/memnive-core/src/db/open.rs), [db/sweeper.rs](../../crates/memnive-core/src/db/sweeper.rs), [delete/scopes.rs](../../crates/memnive-core/src/delete/scopes.rs) | 3 か所に `memory_fts` と `knowledge_fts` が並ぶが、表を増やす予定がない。増やすときにまとめる。 |
| 符号と `unicode61` の約束を `fts5vocab` で直接確かめるテスト | [text/index.rs](../../crates/memnive-core/src/text/index.rs) | トークナイザーは表の定義の文に入っていて、変えると `SchemaMismatch` になる。MATCH を通す今のテストで足りる。 |
| IPADIC の辞書を圧縮して組み込み、最初の解析で展開する | [crates/memnive-ipadic](../../crates/memnive-ipadic) | 組み込む量は約 15.5 MB から約 5.7 MB になるが、展開に約 63 ms かかり、メモリが 15.5 MB 増える。使わない詳細を除いた辞書で足りる（2026-11-24 にユーザーが判断）。 |
| ファイルのパスや URL を分けずに 1 語として索引に入れる | [text/words.rs](../../crates/memnive-core/src/text/words.rs) | 一致は語全体が同じときだけなので、まったく同じ文字列で書いたときしか見つからない（絶対パスと相対パス、行番号の `:309`、`http` と `https` の違いで外れる）。部品に分けても `find` の AND と `search` の文ごとの採点で十分に絞れる。代わりに `.`・`_`・`:` でつながった語の部分も索引に入れる（2026-11-25 にユーザーが判断）。[字句索引の設計](../design/database.md#字句索引) |
| 語の途中の一致（文字 n-gram）・表記ゆれ（正規化形を持つ辞書）・英語の語幹化 | [text/words.rs](../../crates/memnive-core/src/text/words.rs) | n-gram は誤ヒットと索引の大きさ、表記ゆれは SudachiDict など大きな辞書（Lindera 版で 131 MB の zip）、語幹化は Porter のまとめすぎ（`organ`・`univers`）が代償になる。意味検索（Vector）で補える。[字句索引の設計](../design/database.md#字句索引)（2026-11-24 にユーザーが判断）。 |
| タイ語・ラオ語・クメール語・ビルマ語を語に区切る（ICU4C の辞書、ICU4X の LSTM） | [text/unicode.rs](../../crates/memnive-core/src/text/unicode.rs) | この 4 言語は 1〜2 文字の断片になり、字句検索には使えない。区切るには同梱の ICU4C（C++ のビルド、`unsafe` の FFI、4MB のデータ）を持ち続けるか、ICU4X の区切りにする必要があり、後者は結合文字で終わる語を落とし、NFD のかなで日本語の語が変わった。主な対象は日本語と英語で、意味検索（Vector）は影響を受けない。[字句索引の設計](../design/database.md#字句索引)（2026-11-25 にユーザーが判断）。 |
| 検索語の Vector を得てから本検索を始めるまでの間に、`delete_vectors` と同じ接続先の再登録が終わったことを見分ける | [search.rs](../../crates/memnive-core/src/search.rs)（`Core::search_with_options`）, [search/candidates.rs](../../crates/memnive-core/src/search/candidates.rs) | 本検索は接続先の登録の有無しか確かめないので、この間に削除と再登録の両方が終わると、前のモデルの検索語と新しいモデルの Vector を比べる。起きるのは 1 回の検索の途中で両方が終わったときだけで、Worker は要求を 1 本のスレッドで順に処理するので、検索の途中に `delete_vectors` は走らない。直すときは、事前の読取りで `core_state.vector_deletions` を覚え、本検索の読取りで違っていたら検索語の Vector を使わない（2026-11-30 にユーザーが判断）。 |

---

## 5. LLM 連携・Entity 同一性判断・API クライアント・使用量

| 項目 | 箇所 | 過剰／対応不要と判断した理由 |
| --- | --- | --- |
| `NAME_MATCHES` 右枝の `CROSS JOIN` 順変更（`entity` を `entity_profile` より前へ） | [llm/entity/candidates.rs](../../crates/memnive-core/src/llm/entity/candidates.rs)（`NAME_MATCHES`） | バイトコード上は `NOT EXISTS` が `e.name_key <> ?2` より先に走るが、通常プロフィールでは先頭メンバー 1 行目で即終了するため実測影響が微小。 |
| プロンプト変更で既存プロフィールから離脱した直後の `write_renamed_candidates` で、離脱元プロフィールを除外する処理 | [llm/entity.rs](../../crates/memnive-core/src/llm/entity.rs)（`write_renamed_candidates`） | 離脱元の別メンバーと組が 1 回作られ得るが、次回判定で `rename_singleton` が変化なしとなり必ず停止する。プロンプト変更時の稀な条件のためだけに `NAME_MATCHES` へ除外条件を増やすのは過剰。 |
| 要求なしの `entity` 札でも新規候補組の到着だけで `matches_ticket` を不一致にする | [llm/entity.rs](../../crates/memnive-core/src/llm/entity.rs)（`matches_ticket`）, [llm.rs](../../crates/memnive-core/src/llm.rs)（`failure_target`） | 元の比較結果は保存できる一方、失敗印を付ける前に `failure_target` が札の `newest_pair_row_id` と現在値を照合する。要求なしの札でも値が変わっていれば失敗印を付けないため、保存時の判定を広げる必要はない。 |
| `input.rs` のメンバー簡易 ID（`eN`）の出力順への振り直し | [llm/entity/input.rs](../../crates/memnive-core/src/llm/entity/input.rs)（`render`） | 応答は `eN` を参照せず一意性だけで十分。予算計算後に振り直すと桁上がり（`e9` → `e10`）で上限計算を複雑にするだけ（仕様書側の表現整合で対応済み）。 |
| `entity.schema.json` の `name` への `"pattern": "^[^\\u0000]*$"` 追加 | [entity.schema.json](../../crates/memnive-core/src/llm/prompts/entity.schema.json), [llm/entity.rs](../../crates/memnive-core/src/llm/entity.rs)（`validate_response`） | Rust 側で NUL 文字を確実に拒否している。Schema を変えるとプロンプト指紋が変わり既存 `entity_candidate` が全件再比較になるため不要。 |
| `name_key`（旧 `normalize_name`）および `grounding_chars` での語末シグマ `ς` → `σ` 統一・追加 Unicode 正規化 | [llm/entity.rs](../../crates/memnive-core/src/llm/entity.rs)（`name_key`）, [llm/contents.rs](../../crates/memnive-core/src/llm/contents.rs)（`grounding_chars`） | `name_key` は候補抽出の補助ルールで漏れても Vector 候補で拾え、`grounding_chars` も無根拠な 1 文字出力等の抑止が目的。ICU 連携や特殊フォールディングの導入は過剰。 |
| `HttpEmbedder::embed` 先頭への早期キャンセル確認追加 | [api/embedding.rs](../../crates/memnive-core/src/api/embedding.rs)（`HttpEmbedder::embed_batches`） | `post_json` が送信前にキャンセルを確認するため HTTP 送信は既に防がれており、`HttpGenerator::generate` との見た目揃えのためだけに手を入れる実益が薄い。 |
| `record_llm_usage` の `call_id` 重複時の Scope・入力再検証 | [usage.rs](../../crates/memnive-core/src/usage.rs)（`Core::record_llm_usage`） | `CallId` は呼出し単位の UUIDv4 前提であり、別 Scope への誤再送を検知する仕様要求もない。 |
| 応答を断った理由（`LlmRejection`）を再試行の回数と一緒に DB に残し、失敗の印から一連の理由を取り出せるようにする | [llm/step.rs](../../crates/memnive-core/src/llm/step.rs), [llm/request.rs](../../crates/memnive-core/src/llm/request.rs), [知識グラフ構築パイプラインとAPI部品](../design/knowledge-pipeline.md#失敗の印と断った理由) | 個別の検証理由（`LlmRejection`）は戻り値だけで返す（2026-12-02 にユーザーが判断）。理由が欠けるのは、回数を数えた後に `run_llm_step` が取消しなどのエラーで終わったときだけ。なお、後続対応（`da6ed33`）で失敗の印（`llm_failure.reason`）へ停止理由コード（`INPUT_TOO_LARGE`・`INVALID_RESPONSE`・`INPUT_REJECTED`）と `llm_failure_summary` は追加したが、各試行の `LlmRejection` 履歴までは DB に保存しない方針は維持している。 |

---

## 6. 過去レビューで見送り後に解消・対象外となった項目（参考）

過去のレビューで一度は「対応不要／先送り」としたものの、その後の変更で解消または対象自体が消滅した項目です。

| 項目 | 経過 |
| --- | --- |
| `claim_peers` の `OR` を `UNION ALL` に分割 | [search/relations.rs](../../crates/memnive-core/src/search/relations.rs) に `claim_peers` は現存せず、対象外。 |
| `Stage::Claim` の `claim_candidate` 全走査および `SELECT DISTINCT` → `GROUP BY` 変更 | 2026-11-23 の再検討（2 万 Claim・20 万組で空一覧約 160 ms）を受け、`92a4b2e` で `claim_candidate(scope_id, judged_fingerprint, source_claim_row_id)` 索引を導入し解消済み。（※検討当時は `claim` の段階があったが現行では廃止） |
| `profile::list` 向けの状態表・状態列追加、`entity_peers` の `UNION ALL` 分割 | `2f06248` の共通プロフィール導入により `profile` 段階は廃止、`entity_peers` は `profile_members` に置換済み。 |
| `LlmTimeBoundary::Absolute` の内部 doc コメント修正 | 軽微な 1 行修正として `841c5b4` で対応済み。 |
| `Stage::Claim` の先頭候補超過時スキップ対応 | `d2481d3` で `claim` の段階を廃止し、対象のコードがなくなった。 |
