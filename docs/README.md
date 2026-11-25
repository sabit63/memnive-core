# ドキュメント一覧

`memnive-core` の設計・仕様・評価・設計案・判断記録をまとめたディレクトリです。

## 全体マップ

```mermaid
flowchart LR
    MKG["design/memory-and-knowledge-graph.md<br/>データモデル・保存・忘却・再構築"]
    SEARCH["design/search.md<br/>find・search・related・取得・記録時点"]
    LLM["design/llm-execution.md<br/>4段階のLLM呼出し・入出力・検証"]
    DB["design/database.md<br/>SQLiteファイル・接続・索引・削除"]
    API["design/api-clients.md<br/>Embedding / LLM API部品"]
    WORKER["design/worker-responsibilities.md<br/>coreの外でWorkerが持つ責務"]
    SETTINGS["evaluation/llm-model-settings.md<br/>effort・上限の評価と経緯"]
    TESTS["evaluation/prompt-tests.md<br/>プロンプト評価項目と手順"]

    MKG --> SEARCH
    MKG --> LLM
    MKG --> DB
    LLM --> API
    LLM --> TESTS
    API --> SETTINGS
    WORKER --> MKG
    WORKER --> SEARCH
    WORKER --> LLM
    WORKER --> API
```

## 目的別の読み方

- **初めて全体像を掴む**: [Memoryと知識グラフのアーキテクチャ](design/memory-and-knowledge-graph.md) → [検索構造](design/search.md) → [Workerの責務](design/worker-responsibilities.md)
- **検索・取得・記録時点を変更する**: [検索構造](design/search.md) → [DBの設計](design/database.md) → [検索ランキングの評価データと使い方](evaluation/search-tests.md)
- **知識グラフ構築のLLM呼出し・プロンプトを変更する**: [知識グラフ構築時のLLM呼出し](design/llm-execution.md) → [プロンプトのテスト項目](evaluation/prompt-tests.md) → [生成モデルの設定の決め方](evaluation/llm-model-settings.md)
- **SQLiteスキーマ・索引・削除・バックアップを変更する**: [DBの設計](design/database.md) → [過剰実装と判断した指摘一覧](design/over-engineering.md)
- **Workerや組み込みの呼び出し側を実装する**: [Workerの責務](design/worker-responsibilities.md) → [EmbeddingとLLMのAPIの部品](design/api-clients.md)
- **今後の拡張案・レビュー時の前提を確認する**: [設計案](#設計案proposals) / [判断記録](#判断記録)

---

## 現行設計（`design/`）

現在の `memnive-core` の仕様と設計の正本です。

| ドキュメント | 主な対象読者 | 扱う内容 |
| --- | --- | --- |
| [Memoryと知識グラフのアーキテクチャ](design/memory-and-knowledge-graph.md) | 知識グラフ・保存処理の開発者 | 全体構成、用語と保存単位、保存から公開・Vector・判断・忘却・再構築・Scope削除までのライフサイクル |
| [検索構造](design/search.md) | 検索・読取り処理の開発者 | `find`・`search`・`related`・`get`・`get_knowledge`・`export_memories`、RRF（IDF・訂正伝播・区間重なり・時間順位）と意味の下限、知識の条件、記録時点・記録区間、Vector/LLMなし時の挙動 |
| [知識グラフ構築時のLLM呼出し](design/llm-execution.md) | プロンプト・LLM連携の開発者 | 4段階（`plan`・`contents`・`entity`・`claim`）の呼出し手順、準備の札と指紋、入力Markdown・出力Schema・検証・保存・作り直し |
| [DBの設計](design/database.md) | DB・スキーマ・削除処理の開発者 | SQLiteのファイル・排他ロック・スキーマ検証、接続と耐久性、索引と実行計画の工夫、字句索引、secure-delete、バックアップと復元 |
| [EmbeddingとLLMのAPIの部品](design/api-clients.md) | APIクライアント利用者・拡張者 | `Generator` / `Embedder` トレイトと `HttpGenerator` / `HttpEmbedder` の設計、対応モデルの考え方、要求・通信・取消しの規則 |
| [Workerの責務](design/worker-responsibilities.md) | Worker・組み込み側の開発者 | `core` の外で呼び出し側が受け持つ責務（認可・Scope解決・伏字化・読取り入口・LLM/Vector実行・モデル変更時の移行・JSONL入出力） |

## 評価・モデル設定（`evaluation/`）

実 LLM を用いたプロンプト評価の基準・手順と、モデル設定値の根拠です。

| ドキュメント | 主な対象読者 | 扱う内容 |
| --- | --- | --- |
| [生成モデルの設定の決め方](evaluation/llm-model-settings.md) | モデル設定を見直す開発者 | `gpt-6-luna` と `claude-haiku-5-5` の段階ごとの effort・入力上限・出力上限を決めた評価結果と経緯、未決事項 |
| [プロンプトのテスト項目](evaluation/prompt-tests.md) | プロンプトを修正・評価する開発者 | 4段階・79項目の評価基準、指示文の行との対応、`prompt_eval` の実行手順（テストコード [prompt_cases.rs](../crates/memnive-core/src/llm/tests/prompt_cases.rs) がこの表を参照します） |
| [検索ランキングの評価データと使い方](evaluation/search-tests.md) | 検索順位を変更・評価する開発者 | 41問の検索評価データ（`search-cases/`）・事前計算 Vector キャッシュの仕組み、`search_eval` の実行・再生成・検証手順と Phase 0〜4 の比較結果 |
| [Entity 候補の類似度下限を決める](evaluation/entity-thresholds.md) | Embedding 接続先の設定を選ぶ開発者 | モデルと次元別の参考値、実際の保存 API を使う検証手順 |

## 設計案（`proposals/`）

未実装の設計案や検討中の拡張方針です。実装された内容は `design/` の該当文書へ反映します。

| ドキュメント | ステータス | 扱う内容 |
| --- | --- | --- |
| [`plan` と `contents` をバッチで送る（設計案）](proposals/batch-requests.md) | 設計案（未実装） | 費用削減のための `BatchGenerator`・札の直列化・一覧カーソル・使用量記録と Worker 手順 |
| [サーバークライアント型時系列知識グラフへの拡張設計](proposals/client-server-temporal-knowledge-graph.md) | 設計検討中 | 複数環境の記憶をサーバー経由で横断参照するアーキテクチャ、同期契約、SQLite / PostgreSQL バックエンド方針 |
| [時間を扱う検索方式と RRF の順位（設計案）](proposals/temporal-search-ranking.md) | Phase 0〜4 実装済み（残タスク整理済み） | Phase 0〜4 の要約と不採用理由（現行仕様は [検索構造](design/search.md)）。残タスクは `changes_between`（先送り）と、`firstHit` 未達で残る `hyb-03` の継続検証。訂正順位と Entity 候補の下限は実装済み |

## 判断記録

レビューで議論し、現時点では対応不要・先送りと合意した判断の記録です。

| ドキュメント | 位置付け | 扱う内容 |
| --- | --- | --- |
| [過剰実装と判断した指摘一覧](design/over-engineering.md) | 判断記録 | 共通の線引きと、DB・削除・SQL実行計画・検索・LLM連携で過剰実装／対応不要とした指摘と理由 |
