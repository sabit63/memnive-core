# Entity 候補の類似度下限を決める

Entity の名前・説明を保存するときの既定値は **0.80** です。呼び出し側は Embedding 接続先ごとに `SaveVectorsOptions::entity_min_similarity` を指定できます。値は `(cosine + 1) / 2` の尺度で、有限な `0.0..=1.0` を受け付け、下限と同じスコアも候補に含めます。検索時の `QueryVector::min_similarity` は独立した設定です。[候補を選ぶ仕様](../design/memory-and-knowledge-graph.md#候補の組と固定する理由)

## モデルと出力次元ごとの参考値

2026-11-26 にローカルの3モデルで実測しました。下表の参考値は、同梱の正解9件を元のケースと背景を加えたケースの両方で保持できた、**試した3値のうち最も高い値**です。新しい接続先では既定の `0.80` と参考値を比較してください。次元数は測定条件を識別するために併記しています。同じモデルで次元数だけを変えた場合は未検証です。モデルのリビジョン、量子化、入力への接頭辞、出力次元を変えたときも再測定してください。

| ローカルのモデル ID | 実測した出力次元 | Entity の参考値 | 0.80 | 0.85 | 0.90 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `text-embedding-bge-m3` | 1024 | **0.85** | 9 / 18 | 9 / 15 | 7 / 11 |
| `text-embedding-granite-embedding-107m-multilingual` | 384 | **0.90** | 9 / 54 | 9 / 32 | 9 / 15 |
| `text-embedding-embeddinggemma-300m-qat` | 768 | **0.90** | 9 / 41 | 9 / 17 | 9 / 13 |

各セルは背景を加えた9ケースでの「正解プロフィールが候補に残った件数 / 候補プロフィールの延べ件数」です。たとえば BGE-M3 の `9 / 18` は、比較候補18件に正解9件すべてが含まれたことを表します。`0.90` では「北星K2 → K2」と「汀羽さん → 汀羽紗月」が落ちました。測定対象は同一性判断の前に保存される候補で、本番での誤結合率や LLM 費用は未測定です。

## 同梱ケースで検証する

1. OpenAI 互換の Embedding サーバーに対象モデルを用意し、リポジトリのルートで次を実行します。モデルを替える場合は `MEMNIVE_EMBEDDING_MODEL` を替えます。認証が必要な接続先には `MEMNIVE_EMBEDDING_API_KEY` を環境変数で渡せます。

   ```sh
   MEMNIVE_EMBEDDING_URL=http://127.0.0.1:5455/v1 \
   MEMNIVE_EMBEDDING_MODEL=text-embedding-bge-m3 \
   cargo test --locked -p memnive-core --lib measure_entity_candidate_thresholds -- --ignored --nocapture
   ```

2. 出力の `model` と `dimensions` を確認します。`original` は同梱20ケース（正解の結合先あり9件、なし11件）です。`background` は正解のある9ケースに、別ケースの背景プロフィールを8件ずつ追加します。背景には、結合先のないケースの先頭候補を名前の重複を除いて出現順に使います。元の比較対象は延べ25件、背景込みの9ケースでは延べ85件です。[同梱データ](../../crates/memnive-core/prompt-cases/entity.json)
3. 各下限の `retained`（候補に残った正解数）、`missed`（取りこぼしたケース ID）、`candidates`（候補総数）を比較します。評価コードは名前・説明を個別に埋め込み、ケースと下限ごとに新しい DB を作り、既存プロフィールの後に比較元を保存します。同名一致と名前・説明の Vector 候補を合わせ、同じプロフィールを1回と数えます。既定値の `original` は全モデルで `retained=9/9`、候補総数は表の順に24・25・25件です。[検証コード](../../crates/memnive-core/src/llm/tests/entity_threshold.rs)
4. 運用値を選ぶときは、実際に扱う略称・別言語表記の同一 Entity と、同名・別対象の例を含む別のデータでも比較します。上位5件が競合する数の背景プロフィールを入れ、必要な正解が残る値の中で比較候補数を見て選びます。既存 DB の保存済み Vector は再保存しても `AlreadySaved` になるため、下限ごとに同じ入力から評価用 DB を作ります。

## Core に渡す

```rust
use memnive_core::SaveVectorsOptions;

let options = SaveVectorsOptions { entity_min_similarity: Some(0.85) };
let outcomes = core.save_vectors_with_options(&target, &subjects, options, &cancel)?;
```

3引数の `save_vectors` と `SaveVectorsOptions::default()` はどちらも `0.80` を使います。変更した値は、その呼び出しで新しく保存する Entity の名前・説明に適用されます。既存の候補の組は保持されます。Worker 本体の接続先設定への組み込みは別リポジトリでの作業です。
