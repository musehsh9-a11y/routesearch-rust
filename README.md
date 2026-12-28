# rsfare — RouteSearch エンジン Rust 移植

TypeScript エンジン（`api/src/fare.ts` ほか、ブランチ `fix/precompute-r2`）の
Rust 移植。事前計算（全 2,649 起点 × 2,649 宛先 × 5 車種）を高速に回すため。

## 要件と達成状況

- 現行 TS エンジンと完全一致（近似なし）。検証:
  - テストベクタ rerun1 6,605 件（ordinary）: source/fares/distance_km/passed 全一致
  - TS エンジン対照 ランダム 600 ペア × 5 車種 = 3,000 件: breakdown 含め全一致
    （結果は PROGRESS.md 参照）
  - meta.bin は TS 生成物とバイト一致。Rust 生成シャードを TS の
    `decodeRecord` で復元し、エンジン出力と 1,000 レコード一致
- 入力は現行 JSON データ形式のまま（`api/data` の kv_meta + kv_shards 形式、
  および assemble 済み形式の両対応）
- 出力はシャード形式 v1（meta.bin + shard-%05d.bin + manifest-*.jsonl）
- 起点単位で並列・再開可能（manifest + サイズ確認で完了済み起点をスキップ）
- 依存は serde_json（preserve_order）と indexmap のみ

## ビルド（Mac / Apple Silicon）

```sh
cargo build --release
```

## 事前計算の実行

```sh
./target/release/rsfare precompute \
  --data-dir /path/to/api/data \
  --out-dir /path/to/out \
  --parallel 10
```

- 途中停止しても同じコマンドで再開できる（完了済み起点はスキップ）
- 複数マシン/プロセスに分ける場合は `--worker-id N --workers M`
  （起点インデックスを M 分割）。manifest は worker×1000+thread ごとに分かれる
- `--origins ID,ID,...` で起点を限定、`--shard-range A-B` で範囲指定も可

## その他のコマンド

```sh
# 1件照会
./target/release/rsfare fare --data-dir <data> <from> <to> <class>

# 標本バッチ照会（入力JSONL: {"from":..,"to":..,"class":"ordinary"}、class省略可）
./target/release/rsfare fare-batch --data-dir <data> --input sample.jsonl --out result.jsonl --parallel 4

# テストベクタ検証
./target/release/rsfare verify-vectors --data-dir <data> --vectors <jsonl> --parallel 4

# 1起点の実測
./target/release/rsfare bench-origin --data-dir <data> --origin TOMEI-01
```

## 移植方針・判断点

- TS の構造をそのまま写す（fare/graph/fixed/engine/types/shard 対応）。
  数値は全て f64（JS double）。Map/Set の挿入順は indexmap +
  serde_json preserve_order で再現。Math.round 互換の丸め。
  ヒープの同点処理は TS と同一アルゴリズム。
- departure=null（割引条件判定なし）専用。holidays.ts の出発日時条件は
  未移植（事前計算は departure=null のみのため）。fares の
  midnight/holiday スロット自体は公表値・合成規則から計算する。
- 答え不変の高速化（TS と結果同一、検証済み）:
  1. 静的構造（region_of / portal_adj / flat_members / net_node_sets /
     同一視成分 / terminal nets）を一度だけ構築して共有
  2. leg_fare 結果のスレッドローカルキャッシュ
  3. kv_chain 探索木の共有: TS は宛先ごとに探索するが、宛先が最初に
     pop される時点の prev 木は全探索の prev 木と一致し、中断条件
     （MAX_POPS=8000 / MAX_RELAX=1,500,000）も宛先非依存に再現できる。
     キーは (from, 車種, mode, bPrimeAware, pair_nets_of の構成)。
     pair_nets_of は宛先が属する非ポータルネットで変わるため構成を
     キーに含める
  4. Dijkstra スクラッチ（dist/prev/stamp/heap）のスレッドローカル再利用
  5. Yen/Dijkstra の枝刈り: 宛先までの正確な距離 h（逆向き Dijkstra、
     キャッシュ）と h に沿う貪欲歩行の実行可能経路コスト ub を使い、
     nd + h(v) > ub + 1e-6 の緩和だけ捨てる。最適経路の prev 鎖に乗る
     緩和は捨てられないため dist/prev/経路は不変
  6. 隣接 CSR 化、参照専用マップの Fx ハッシャ化（反復順に依存しない
     箇所のみ）、kv_explore 緩和のインライン化、effective_node の
     スレッドローカル表キャッシュ
- 既知の注意点:
  - extraStrings のソートは JS の UTF-16 順と Rust のバイト順が
    BMP 内では一致する前提（実データで meta.bin バイト一致を確認済み）
  - candidate/shortest キャッシュの上限クリア（60,000 / 100,000）は
    TS と同じ閾値。スレッド間で共有（Mutex）
  - 座標キー生成（fixed.rs の String(number) 相当）は実データで
    一致確認済みだが、浮動小数点の文字列表現が変わるデータでは要確認

## エンジンフラグ（ablation用、2026-12-28）

2026-12-27〜28 の変更群を個別に ON/OFF できる。指定方法は
CLI `--flags name=on,other=off`（全コマンド共通、`all=off` で
一括）または環境変数 `RSFARE_FLAG_<大文字名>=on|off`（CLI優先）。
起動時に stderr へ `flags: ...` を出し、precompute の manifest
にも記録して異なるフラグの結果を再利用しない。

| フラグ | 既定 | 内容 |
|---|---|---|
| `etc_priority` | **OFF** | 経路選択。ON=ETC→通常→距離（7e194d8）、OFF=通常優先（7e194d8以前の意味論）。ユーザー決定で既定OFF |
| `dir_verdict` | ON | 方向判定3値化（4ae05b5）。OFF=peer符号→経路符号→無条件可の旧判定（近似） |
| `structural_guard` | ON | 射影guard＋構造規則A/B（bad0fe7） |
| `route_positions` | ON | ノード×路線位置表 M:route_positions（af68d76） |
| `final_rescue` | ON | banned再試行の最終段救済＋範囲絞り込み（f0f863b/86fd497）。通常探索が無回答のときだけ呼ぶ |
| `physical_check` | ON | 全段の物理検査（再訪/Uターン/ns/restricted_pair） |
| `lawler` | ON | Yen法のLawler改良（6844d73）。OFF=古典的Yen |

その他の高速化（Fx化・intern・evict・LegEvaluator共有・LTO等）は
出力不変前提だが証明済み不変ではなく、フラグでは切れない。
スロット生成はデータ側の変更でフラグ対象外。詳細は `src/flags.rs`。
