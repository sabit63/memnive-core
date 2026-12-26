# memnive-core

> SQLite-backed memory and knowledge graph core library in Rust.

記憶・知識基盤を担う Rust コアライブラリです。  
SQLite データベースを単独で所有し、会話記録とそこから構築した知識グラフの保存・検索・忘却を提供します。Memnive 本体および [`psynive-core`](https://github.com/sabit63/psynive-core) の記憶基盤として使われます。

## 特徴

- **記憶と知識の一元管理** — 会話記録（Memory）と知識グラフ（Claim・Topic・Entity）を単一の SQLite DB で一貫して管理・忘却
- **ハイブリッド検索** — 全文検索・ベクトル検索・知識グラフの関係を組み合わせた検索と取得
- **差し替え可能な API 連携** — Embedding・LLM 呼出し用のトレイトと標準 HTTP クライアントを同梱

## クレート構成

| クレート | 役割 |
| --- | --- |
| [`crates/memnive-core`](crates/memnive-core) | コア本体（DB 管理・検索・知識グラフ・API クライアント） |
| [`crates/memnive-ipadic`](crates/memnive-ipadic) | 日本語の形態素解析を行う IPADIC（Lindera）クレート |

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

詳細な設計・仕様・評価・判断記録の全体一覧は [`docs/README.md`](docs/README.md) を参照してください。

### 現行設計（`docs/design/`）

| ドキュメント | 概要 |
| --- | --- |
| [アーキテクチャとデータモデル](docs/design/architecture.md) | 全体構成、呼び出し側（Worker）との責務境界、データモデル・時間軸、保存から忘却・作り直し・書き出しまでのライフサイクル |
| [知識グラフ構築パイプラインとAPI部品](docs/design/knowledge-pipeline.md) | LLM 3 段階（`plan`・`contents`・`entity`）の入出力と検証、リース／バッチ、Vector、API クライアント部品、移行手順 |
| [検索・読取り設計](docs/design/search.md) | `find`・`search`・`related`・`profiles`・`profile_history`・会話・取得の仕組みと記録時点の扱い |
| [DBの設計](docs/design/database.md) | SQLite のファイル・接続・スキーマ・実行計画・字句索引・物理削除・バックアップ設計 |

### 評価・判断記録

| ドキュメント | 概要 |
| --- | --- |
| [LLM 評価とモデル設定](docs/evaluation/llm-evaluation.md) | `prompt_eval` の判定基準・実行手順、モデル固定設定（effort・上限）の評価根拠と未決事項 |
| [プロンプトのテスト項目一覧](docs/evaluation/prompt-tests.md) | 3 段階・76 項目（101 入力）のプロンプト評価仕様と指示文対応表 |
| [検索・Embedding 評価ガイド](docs/evaluation/search-and-embedding.md) | 32 問の検索評価（`search_eval`）、実 DB 評価（`search_db`）、Embedding モデル別閾値選定 |
| [判断記録](docs/decisions/over-engineering.md) | 過剰実装と判断したレビュー指摘の一覧 |

## ライセンス

[MIT License](LICENSE-MIT) または [Apache License, Version 2.0](LICENSE-APACHE) のいずれかを選択できます。`crates/memnive-ipadic` に同梱する辞書データの権利表示は [`crates/memnive-ipadic/vendor/NOTICE.txt`](crates/memnive-ipadic/vendor/NOTICE.txt) を参照してください。
