# ドキュメント一覧

`memnive-core` の設計・仕様・評価・設計案・判断記録をまとめたディレクトリです。

## 全体マップ

```mermaid
flowchart LR
    ARCH["design/architecture.md<br/>全体構成・データモデル・責務境界・ライフサイクル"]
    PIPE["design/knowledge-pipeline.md<br/>LLM 3段階・Vector・API部品・バッチ／移行手順"]
    SEARCH["design/search.md<br/>find・search・related・profiles・会話・記録時点"]
    DB["design/database.md<br/>SQLiteファイル・接続・実行計画・字句索引・物理削除"]
    DEC["decisions/over-engineering.md<br/>過剰実装と判断した指摘一覧"]
    LLMEVAL["evaluation/llm-evaluation.md<br/>LLM評価手順・モデル設定の根拠"]
    PTESTS["evaluation/prompt-tests.md<br/>プロンプト評価76項目一覧"]
    SEVAL["evaluation/search-and-embedding.md<br/>検索評価・Embedding閾値選定"]

    ARCH --> PIPE
    ARCH --> SEARCH
    ARCH --> DB
    PIPE --> DB
    PIPE --> LLMEVAL
    LLMEVAL --> PTESTS
    PIPE --> SEVAL
    SEARCH --> DB
    SEARCH --> SEVAL
    DB -.-> DEC
    SEARCH -.-> DEC
    PIPE -.-> DEC
```

## 目的別の読み方

- **初めて全体像を掴む**: [アーキテクチャとデータモデル](design/architecture.md) → [検索・読取り設計](design/search.md)
- **Worker や組み込みの呼び出し側を実装する**: [アーキテクチャとデータモデル（責務分担）](design/architecture.md#coreと呼び出し側workerの責務分担) → [知識グラフ構築パイプラインとAPI部品](design/knowledge-pipeline.md#apiクライアント部品)
- **検索・取得・記録時点を変更する**: [検索・読取り設計](design/search.md) → [DBの設計](design/database.md) → [検索・Embedding 評価ガイド](evaluation/search-and-embedding.md)
- **知識グラフ構築の LLM 呼出し・プロンプト・Vector を変更する**: [知識グラフ構築パイプラインとAPI部品](design/knowledge-pipeline.md) → [LLM 評価とモデル設定](evaluation/llm-evaluation.md) → [プロンプトのテスト項目一覧](evaluation/prompt-tests.md)
- **SQLite スキーマ・索引・物理削除・バックアップを変更する**: [DBの設計](design/database.md) → [過剰実装と判断した指摘一覧](decisions/over-engineering.md)
- **今後の拡張案・レビュー時の前提を確認する**: [設計案](#設計案proposals) / [判断記録](#判断記録decisions)

---

## 現行設計（`design/`）

現在の `memnive-core` の仕様と設計の正本（4 文書）です。

| ドキュメント | 主な対象読者 | 扱う内容 |
| --- | --- | --- |
| [アーキテクチャとデータモデル](design/architecture.md) | 全体・保存・呼び出し側（Worker）の開発者 | 全体構成、`core` と呼び出し側の責務分担、用語と保存単位、共通プロフィールモデル、時間軸と記録時点の単調性、保存・忘却・作り直し・Scope 削除・書き出しのライフサイクル |
| [知識グラフ構築パイプラインとAPI部品](design/knowledge-pipeline.md) | LLM・プロンプト・Vector・API 部品の開発者 | LLM 3 段階（`plan`・`contents`・`entity`）の入出力・検証・保存、リース・バッチ・状態表・失敗印・使用量、Vector と候補組、HTTP API 部品（`Generator`/`BatchGenerator`/`Embedder`）、バッチ再開・モデル変更移行手順 |
| [検索・読取り設計](design/search.md) | 検索・読取り処理の開発者 | `find`・`search`・`has_knowledge`・`related`・`profiles`・`profile_history`・会話読取り・`get`・`get_knowledge`・`export_memories`、6 チャネル RRF と原文片単位並べ替え、意味の下限・クエリキャッシュ、知識条件、記録時点、Vector／LLM なし時の挙動 |
| [DBの設計](design/database.md) | DB・スキーマ・削除処理の開発者 | SQLite ファイル・排他ロック・権限・スキーマ検証、接続と耐久性、索引と実行計画の工夫、字句索引（UAX #29・IPADIC・NFKC_Casefold）、Vector 物理格納、`secure_delete`・Sweeper・WAL 切り詰め、バックアップと復元 |

## 評価・モデル設定（`evaluation/`）

実 LLM・検索評価データを用いた評価基準・手順と、モデル設定値・閾値の根拠です（3 文書）。

| ドキュメント | 主な対象読者 | 扱う内容 |
| --- | --- | --- |
| [LLM 評価とモデル設定](evaluation/llm-evaluation.md) | プロンプト・モデル設定を見直す開発者 | `gpt-6-luna`・`claude-haiku-5-5` の effort・入出力上限を決めた評価経緯、判定の決まり、`prompt_eval` の実行手順と記録形式、未決事項 |
| [プロンプトのテスト項目一覧](evaluation/prompt-tests.md) | プロンプトの仕様・ケースを編集する開発者 | 3 段階・76 項目（101 入力）の評価仕様表、指示文の行との対応、入れなかった候補（テストコード [prompt_cases.rs](../crates/memnive-core/src/llm/tests/prompt_cases.rs) がこの表を参照します） |
| [検索・Embedding 評価ガイド](evaluation/search-and-embedding.md) | 検索順位・Embedding 接続先を調整する開発者 | 32 問の検索評価（`search_eval`・`search-cases/`）、手元 DB 評価（`search_db`）、Embedding 3 モデル比較の要点と閾値選定（検索 `min_similarity`・Entity 候補 `entity_min_similarity`） |

## 設計案（`proposals/`）

未実装の設計案や検討中の拡張方針です。実装された内容は `design/` の該当文書へ反映します。

| ドキュメント | ステータス | 扱う内容 |
| --- | --- | --- |
| [複数の環境での記憶の参照（Environment）と PostgreSQL の保存先の設計](proposals/environment-and-postgresql-backend.md) | Environment は実装済み。PostgreSQL は将来の拡張 | Memory に付ける Environment のスキーマと操作、読取りでの絞り込み、1 台の Worker の保存先としての PostgreSQL の方針、採らなかった案 |
| [Claim 抽出の粒度調整と Entity ノイズ抑止の修正・検証方針](proposals/claim-granularity-and-entity-noise.md) | 路線 1 で方針合意済み（未実装・プロンプト評価前） | 全 23 件の実測分布と費用対効果比較に基づく路線 1 の採用判断、`plan.txt`（純増 ≤200 B 制約）の改訂方針、実測ゲート（案 A・`contents.txt`）と `prompt_eval` 検証手順 |

## 判断記録（`decisions/`）

レビューで議論し、現時点では対応不要・先送りと合意した判断の記録です。

| ドキュメント | 位置付け | 扱う内容 |
| --- | --- | --- |
| [過剰実装と判断した指摘一覧](decisions/over-engineering.md) | 判断記録 | 共通の線引きと、DB・削除・SQL 実行計画・検索・LLM 連携で過剰実装／対応不要とした指摘と理由 |
