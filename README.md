# memnive-core

記憶・知識基盤を担う Rust コアライブラリです。  
SQLite データベースを単独で所有し、会話記録とそこから構築した知識グラフの保存・検索・忘却を提供します。

## 特徴

- **記憶と知識の一元管理** — 会話記録（Memory）と知識グラフ（Claim・Topic・Entity）を単一の SQLite DB で一貫して管理・忘却
- **ハイブリッド検索** — 全文検索・ベクトル検索・知識グラフの関係を組み合わせた検索と取得
- **差し替え可能な API 連携** — Embedding・LLM 呼出し用のトレイトと標準 HTTP クライアントを同梱

## クレート構成

| クレート | 役割 |
| --- | --- |
| [`crates/memnive-core`](crates/memnive-core) | コア本体（DB 管理・検索・知識グラフ・API クライアント） |
| [`crates/memnive-icu`](crates/memnive-icu) | 語の区切りを行う ICU クレート |

## 開発

Rust ツールチェーンは [`rust-toolchain.toml`](rust-toolchain.toml) で固定しています。

```sh
cargo build
cargo test -p memnive-core
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
```

動作確認・性能計測用のサンプルは [`crates/memnive-core/examples/`](crates/memnive-core/examples) にあります。

## ドキュメント

詳細な設計・仕様は [`docs/`](docs) を参照してください。

| ドキュメント | 概要 |
| --- | --- |
| [Memoryと知識グラフのアーキテクチャ](docs/memory-knowledge-graph-architecture.md) | データモデルと、保存から忘却・再構築までの流れ |
| [検索構造](docs/search-architecture.md) | `find`・`search`・取得の仕組みと記録時点の扱い |
| [知識グラフ構築時のLLM呼出し](docs/knowledge-graph-llm-execution.md) | 知識グラフ構築における LLM 呼出しの入出力と検証 |
| [EmbeddingとLLMのAPIの部品](docs/api-clients.md) | API クライアントの設計と対応モデルの考え方 |
| [生成モデルの設定の決め方](docs/llm-model-settings.md) | 段階ごとの effort・入力と出力の上限を決めた評価と経緯 |
| [DBの設計](docs/database.md) | SQLite のファイル・接続・スキーマ・削除・バックアップ設計 |
| [Workerの責務](docs/worker-responsibilities.md) | `core` の外で Worker が受け持つ責務 |
| [プロンプトのテスト項目](docs/prompt-tests.md) | 実 LLM を用いたプロンプト評価の基準と手順 |
