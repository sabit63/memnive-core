# memnive-core

> SQLite-backed memory and knowledge graph core library in Rust.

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
| [`crates/memnive-ipadic`](crates/memnive-ipadic) | 日本語の形態素解析を行う IPADIC（Lindera）クレート |

## 導入（Git 依存）

GitHub で OSS として配布しています。`publish = false` で crates.io には公開していません。利用側の `Cargo.toml` に Git 依存を追加します。

```toml
[dependencies]
memnive-core = { git = "https://github.com/sabit63/memnive-core.git", rev = "<コミットハッシュ>" }
```

開発用の Rust ツールチェーンは [`rust-toolchain.toml`](rust-toolchain.toml) で固定しています。

## Quick Start

一時 DB に端末を登録し、Scope を作って Memory を保存・単語検索します。実行時に通信や API キーは不要です。

```rust
use memnive_core::{Cancel, Core, EnvironmentId, EnvironmentInfo, FindInput, SaveInput};
use std::time::{SystemTime, UNIX_EPOCH};

fn main() -> memnive_core::Result<()> {
    let cancel = Cancel::new();
    let environment_id = EnvironmentId::from_bytes([1; 16]);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "memnive-core-quickstart-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir(&dir)?;
    let core = Core::open(dir.join("core.db"))?;
    core.register_environment(environment_id, &EnvironmentInfo {
        name: "Laptop".into(),
        os: "Linux".into(),
        os_version: "6.8".into(),
    }, &cancel)?;
    let scope_id = core.create_scope("Notes", &[], &[], &cancel)?;
    core.save(&SaveInput {
        scope_id,
        environment_id,
        body: "Meet at the lighthouse.".into(),
        time_zone: Some("UTC".into()),
        speaker: None,
        occurred_at: None,
        source_tag: None,
        conversation_id: None,
        dedupe_key: None,
    }, &cancel)?;

    let page = core.find(&FindInput {
        scope_ids: vec![scope_id],
        words: Some("lighthouse".into()),
        ..Default::default()
    }, &cancel)?;
    assert_eq!(page.hits.len(), 1);

    drop(core);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
```

## 開発

```sh
cargo build
cargo test --locked --workspace
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
```

### 実行例

[`examples/`](crates/memnive-core/examples) の各例は `cargo run --locked -p memnive-core --example 名前` に表のオプションを追加して実行します。引数は `--` の後に渡します。

| 名前 | `--features testing` | 用途・前提 |
| --- | --- | --- |
| `live` | 不要 | 実際の有料 API で知識構築を確認。既定では `OPENAI_API_KEY` とローカルの Embedding API が必要 |
| `perf` | 必要 | 合成 DB で各操作の性能を計測 |
| `hot_entity` | 必要 | 全会話に同名の Entity が現れる場合の同一性判断を計測 |
| `search_eval` | 必要 | 同梱の計算済み Vector で検索順位をオフライン評価 |
| `search_db` | 必要 | Vector 接続先を登録済みの DB の写しと Embedding API で検索順位を評価 |
| `longmemeval` | 必要 | 外部の LongMemEval データセット（JSON）でセッション検索を評価 |

検索評価の引数と準備は [検索・Embedding 評価ガイド](docs/evaluation/search-and-embedding.md) を参照してください。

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
| [プロンプトのテスト項目一覧](docs/evaluation/prompt-tests.md) | 3 段階・89 項目（119 入力）のプロンプト評価仕様と指示文対応表 |
| [検索・Embedding 評価ガイド](docs/evaluation/search-and-embedding.md) | 32 問の検索評価（`search_eval`）、実 DB 評価（`search_db`）、Embedding モデル別閾値選定 |
| [判断記録](docs/decisions/over-engineering.md) | 過剰実装と判断したレビュー指摘の一覧 |

## ライセンス

[MIT License](LICENSE-MIT) または [Apache License, Version 2.0](LICENSE-APACHE) のいずれかを選択できます。`crates/memnive-ipadic` に同梱する辞書データの権利表示は [`crates/memnive-ipadic/vendor/NOTICE.txt`](crates/memnive-ipadic/vendor/NOTICE.txt) を参照してください。
