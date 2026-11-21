# memnive-core

Memniveの `core` です。SQLiteのDBの唯一の持ち主として、会話記録と、そこから作った知識（Claim・Topic・Entity）を保存し、字句検索（FTS5）・意味検索（Vector）・取得・削除を提供します。Workerと組み込み側はSQLiteに触れず、`core` の操作だけを使います。

設計書は、memniveのリポジトリの `docs/sqlite-fts5-core-design.md` にあります。

## 構成

- `crates/memnive-core/`: `core` 本体。
- `crates/memnive-icu/`: 語の区切りに使うICU。memniveの `crates/memnive-icu/` の写しです。

## 開発

Rustは `rust-toolchain.toml` の版を使います。

```sh
cargo build
cargo test -p memnive-core
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
```
