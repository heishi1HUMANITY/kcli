# kcli ガードレール運用ガイド

本リポジトリの AI 開発ガードレールは [AgentHarnessKit](https://github.com/heishi1HUMANITY/AgentHarnessKit) をベースに構成されています。

---

## 1. ディレクトリ構成と `.agent-harness/` 隔離規約

AgentHarnessKit のインストーラおよび診断ツール（`kit.py diagnose` / `kit.py status` / `kit.py upgrade-plan`）は、`.agent-harness/` 配下に以下の3要素のみが存在することを前提としています。

| パス | 役割 | 編集方針 |
| --- | --- | --- |
| `.agent-harness/verify.py` | 標準検証ランナー（JSON Receipt を標準出力、ログを標準エラーへ出力） | **手編集禁止**（AgentHarnessKit `templates/verify.py` のまま維持） |
| `.agent-harness/checks.json` | 検証ゲート（v2 スキーマ）で実行するコマンド定義 | 承認済みコマンドのみ登録 |
| `.agent-harness/kit/` | ポータブルなスキルバンドル・スキーマ群（Markdown / JSON のみ） | `kit.py bundle --apply` 経由で管理 |

**重要:** プロジェクト固有のポリシー・境界ルール・検証スクリプト・テストは `.agent-harness/` には置かず、以下に分離配置しています（`.agent-harness/` に別ファイルを置くと `unknown_entries` として `incomplete_install` 扱いになります）。

- `docs/guardrails/boundary-rules.json`: [`docs/SPEC.md`](../SPEC.md) §2 の11モジュール階層に基づく Rust 依存境界ルール
- `docs/guardrails/team-policy.json`: 現在の必須チェックとスキップ禁止ポリシー（[`team-policy.schema.json`](../../.agent-harness/kit/schemas/team-policy.schema.json) 準拠）
- `docs/guardrails/ci-policy.json`: CI 保護対象サーフェス定義（[`ci-policy.schema.json`](../../.agent-harness/kit/schemas/ci-policy.schema.json) 準拠）
- `docs/guardrails/ticket-flow.json`: Issue 駆動開発用の宣言的ワークフロー設定（[`ticket-flow-config.schema.json`](../../.agent-harness/kit/schemas/ticket-flow-config.schema.json) 準拠）
- `docs/guardrails/rust-phase-checks.template.json` / `rust-phase-policy.template.json`: Issue #1（`Cargo.toml` 導入時）に昇格させるためのテンプレート
- `scripts/guardrails/check_spec_invariants.py`: 設計・構成不変条件および Phase 1 昇格ゲート検査
- `scripts/guardrails/check_rust_boundaries.py`: Rust モジュール依存境界・`std::process::exit` 検査
- `tests/guardrails/test_guardrails.py`: 上記チェッカーの陽性・陰性フィクスチャ単体テスト
- `.github/workflows/harness-gate.yml`: PR / `main` push で `verify.py` を実行する最小 CI ゲート

---

## 2. 日常の検証コマンド

プロジェクトルートから実行します（検査対象の作業ツリー内に一時ファイルや Receipt を書き出さないでください）。

```bash
# 基本ゲート実行（Receipt はリポジトリ外に保存）
python3 .agent-harness/verify.py > /tmp/kcli-receipt.json

# チームポリシーを明示適用して実行
python3 .agent-harness/verify.py --policy docs/guardrails/team-policy.json > /tmp/kcli-receipt-policy.json

# 単体テストのみ個別実行
python3 -m unittest discover -s tests/guardrails -v
```

外部の `AgentHarnessKit` チェックアウト（`<KIT>`）を用いた診断・状態確認・アップグレード確認:

```bash
python3 "<KIT>/tools/kit.py" diagnose .
python3 "<KIT>/tools/kit.py" status . --receipt /tmp/kcli-receipt.json
python3 "<KIT>/tools/kit.py" upgrade-plan . --plan-out /tmp/kcli-upgrade-plan.json
```

---

## 3. Phase 1 昇格手順（Issue #1 で `Cargo.toml` を導入するとき）

`scripts/guardrails/check_spec_invariants.py` は **Fail-Closed の Phase 1 昇格ガード** を備えています。`Cargo.toml` がリポジトリに存在する状態で `.agent-harness/checks.json` が事前フェーズのままの場合、`spec-invariants` は即座に `FAIL`（終了コード `1`）になります。

Issue #1 で Rust プロジェクト骨格を導入する際は、同一 PR / コミット内で以下を実施してください。

1. `docs/guardrails/rust-phase-checks.template.json` を `.agent-harness/checks.json` へ反映する（`rust-fmt`, `rust-clippy`, `rust-test`, `rust-boundaries` を有効化）。
2. `docs/guardrails/rust-phase-policy.template.json` を `docs/guardrails/team-policy.json` へ反映する。
3. `.github/workflows/harness-gate.yml` に Rust ツールチェーン導入ステップ（例: SHA ピン留めした `dtolnay/rust-toolchain` 等）を追加する。
4. 全モジュールが `src/` に揃うまで未実装モジュール用の `require_modules_present` や暫定許可が必要になる場合は、`docs/guardrails/boundary-rules.json` の変更内容を独立レビュー対象として明示する。

---

## 4. 保護対象サーフェスと人間の判断（Human Ownership）

以下は開発中のエージェントが独断で緩和・変更してはならない保護対象（`docs/guardrails/ci-policy.json`）です。

- **検証ランナー・設定・ポリシー:** `.agent-harness/verify.py`, `.agent-harness/checks.json`, `docs/guardrails/*.json`
- **テストスキップ・期待値変更:** `skip_policy: "allow_partial"` への緩和や、既存の失敗テスト・期待値の書き換え
- **ネットワーク依存禁止例外:** `Cargo.toml` に `reqwest` / `ureq` / `hyper` 等の HTTP クライアント系クレートを追加する場合は、設計変更合意のうえ該当行に `# guardrail-allow: <理由>` コメントを付与する
- **GitHub リポジトリ設定と CI ポリシー境界:**
  - `main` ブランチ保護および `harness-gate` の必須チェック指定はオーナーが GitHub 上で設定します。
  - 信頼境界を強固にする場合、CI 上の `verify.py --policy` には PR ワークスペース内のファイルではなく、保護された `main` ブランチや外部ストアから `$RUNNER_TEMP` へ取得したチームポリシーを渡してください（`ci-policy.json` 自体は `verify.py --policy` に渡さないこと）。

---

## 5. Issue 駆動開発と独立レビュー

AgentHarnessKit の `ticket_flow.py` を使う場合は、`docs/guardrails/ticket-flow.json` を設定ファイルとして渡します。

```bash
# 次の着手可能 Issue を確認
python3 "<KIT>/tools/ticket_flow.py" next --config docs/guardrails/ticket-flow.json --github

# 設計/実装の独立レビュー用パケットをリポジトリ外へ生成・検証
python3 "<KIT>/tools/ticket_flow.py" packet --repo-root . --base main --issue 1 --criteria "<acceptance criteria>" --out /tmp/kcli-packet.json
python3 "<KIT>/tools/ticket_flow.py" packet-check --packet /tmp/kcli-packet.json --repo-root . --base main
python3 "<KIT>/tools/ticket_flow.py" review verify --repo-root . --config docs/guardrails/ticket-flow.json --out /tmp/kcli-checks.json
```

---

## 6. ロールバック手順

本ガードレール導入を取り消す場合は、`git` で追加ファイルを戻すか、外部 `<KIT>` から以下を実行します（`--apply` なしはプレビューのみ）。

```bash
python3 "<KIT>/tools/kit.py" recover . --plan /tmp/install-plan.json
```
