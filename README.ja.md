# kcli

[English](README.md) | **日本語**

AI コーディングエージェントが 1 往復でコードベースの全体像を把握し、**Open Knowledge Format (OKF) v0.3** 形式でプロジェクト知識を蓄積・鮮度検証できる、高速・オフライン動作の単一バイナリ CLI です。

---

## 特徴

- **初動 1 往復の縦串ブリーフィング (`kcli brief`):** 1 回のコマンド実行で、関連する OKF ナレッジ・起点/中核シンボル・DB テーブル・重要/直近チケット、およびコミット履歴から自動学習した自然言語 ↔ コード識別子の共起ブリッジをまとめて取得できます。
- **言語・フレームワーク非依存の解析:** Tree-sitter によるシンボル抽出（未対応言語は字句フォールバック）、Caller IDF による参照グラフ順位付け、任意の宣言的プロファイル（[`kcli.toml.example`](kcli.toml.example)）に対応しています。
- **OKF v0.3 ネイティブ & ピンポイント鮮度検証 (`kcli kb`):** ポータブルな Markdown 知識ファイルに `x-kcli-*` アンカーハッシュを記録し、参照先の関数や DB カラムが変わったときに `kb check` で該当箇所をピンポイントに警告します。
- **ローカル完結・依存ゼロ:** Rust + 同梱 SQLite（WAL / FTS5）による単一バイナリ。外部通信ゼロ、対象リポジトリ・DB に対して読み取り専用、リベース安全な差分同期で数十ミリ秒で応答します。
- **ハーネス非依存:** CLI 側に書き込み制限や隔離フォルダを持たず、権限管理やフック運用は各エージェントハーネス側に委ねます（[`templates/harness/`](templates/harness/) 参照）。

---

## クイックスタート

### ソースからビルド

```bash
cargo build --release
# バイナリは ./target/release/kcli に生成されます
```

Cargo の `bin` ディレクトリへインストールする場合:

```bash
cargo install --path .
```

### 基本的な使い方

任意の Git リポジトリ内でそのまま実行できます（ゼロコンフィグ動作。必要に応じて [`kcli.toml.example`](kcli.toml.example) を `kcli.toml` としてコピーして設定）。

```bash
# 1. 機能や用語の全体像を 1 往復で把握
kcli brief "checkout retry"

# 2. Concept・シンボル・ファイル・DB テーブル・チケットをまとめて深掘り
kcli inspect features/checkout src/order.rs::retry_payment orders PROJ-123

# 3. 軸を指定した網羅検索・ホットスポット集計
kcli find --in tickets --agg "checkout"
kcli find --in refs "retry_payment"

# 4. OKF v0.3 知識の記録と鮮度チェック
kcli kb write features/checkout --type Feature --title "Checkout Retry" --body "..."
kcli kb check
```

---

## コマンド一覧

| コマンド | 用途 |
| --- | --- |
| `kcli brief <語...>` | **初動把握:** OKF 知識・起点/中核コード・DB スキーマ・重要/直近履歴を 1 画面で要約 |
| `kcli inspect <対象...>` | **深掘り:** OKF Concept・シンボル・ファイル・DB テーブル・コミット・チケットを自動判別して詳細表示（1-hop Call Graph / Blame 統合） |
| `kcli find <語...>` | **検索・集計:** 軸別検索（`--in tickets\|refs\|symbols\|db\|docs\|okf`）およびホットスポット集計（`--agg`） |
| `kcli kb <subcommand>` | **知識管理:** 作成更新（`write`）、アンカー付与（`anchor`）、同義語管理（`alias`）、鮮度検証（`check`）、共有パック（`pack` / `import`） |
| `kcli sync [--full\|--status]` | **インデックス管理:** インデックス状態の診断やフル再構築（通常の差分同期はクエリ時に自動実行） |

---

## ドキュメント

- **詳細仕様書:** [`docs/SPEC.md`](docs/SPEC.md)
- **設定サンプル:** [`kcli.toml.example`](kcli.toml.example)
- **ハーネステンプレート:** [`templates/harness/README.md`](templates/harness/README.md)
- **エージェントガイド & ガードレール:** [`AGENTS.md`](AGENTS.md) / [`docs/guardrails/README.md`](docs/guardrails/README.md)

---

## ライセンス

[The Unlicense](LICENSE) のもと、パブリックドメインとして公開されています。
