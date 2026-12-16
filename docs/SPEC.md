# 次世代エージェント向け調査・知識基盤 CLI (`kcli`) 詳細設計書（v1.0）

---

## 1. 設計方針と確定スコープ

本仕様書は、AI コーディングエージェント向けの調査・知識蓄積 CLI `kcli` のアーキテクチャおよび実装仕様を定める。「省トークン・残りID全列挙による再検索抑止・次の一手案内・対象リポジトリ／DB非改変」の原則を守りつつ、初動調査の往復数・知識蓄積サイクル・言語非依存性・インデックス更新速度を最適化する。

> [!IMPORTANT]
> **コアアーキテクチャ原則**
> 1. **初動1往復主義と5コマンド体系:** **`brief` / `inspect` / `find` / `kb` / `sync`** の5コマンド体系により、初動の横断把握からピンポイント深掘り・知識還元までを最小往復で完結させる。
> 2. **言語・アーキテクチャ・FW非依存のコア:** Tree-sitter 共通シンボル抽象（未対応言語は字句フォールバック）＋ 参照グラフトポロジ推定 ＋ 宣言的プロファイル（`kcli.toml`）により、特定言語やフレームワークの前提をハードコードしない。
> 3. **対象データアダプタ:** Git履歴（コミット・PR・リリース説明）、ソースコード、RDBスキーマ（`information_schema` ＋ SQLマイグレーション／リリースSQL）、製品文書（HTML / Markdown）、および知識バンドル（OKF v0.3）の5領域を標準対象とする。
> 4. **エージェントによる自由な知識書き込み（メカニズムとポリシーの分離）:** 知識フォーマットに **Open Knowledge Format (OKF) v0.3** を採用する。CLI 側は隔離フォルダや承認ロックなどの書き込み制限を一切設けず、エージェントが自由に知識を作成・更新・アンカー付与できる仕組みを提供する。書き込み許可・フック実行・レビュー強制などの制御は**各ユーザーのエージェントハーネス側**に委ねる。
> 5. **完全ステートレス・ローカル完結・将来サーバー化対応:** セッション記憶による暗黙省略を廃止し常に冪等な出力を返す。外部通信ゼロでローカル単一バイナリとして高速動作しつつ、Engine 層を分離して将来のインデックス同期やセルフホストサーバー化（`serve`）に対応する。

---

## 2. システム全体構成とモジュール分割

実装言語には、SQLite（FTS5込み）と Tree-sitter 各言語パーサを外部依存ゼロの**単一静的バイナリ**として配布でき、ワンショット起動が数ミリ秒で完了する **Rust** を採用する。

```mermaid
flowchart TB
    subgraph Harness["User's Agent Harness (Policy Layer)"]
        Agent["Coding Agent / Human"]
        Perm["Harness Permissions & Hooks (Read / PostToolUse)"]
    end

    subgraph CLI_Bin["kcli Single Binary (Mechanism Layer)"]
        Cmd["cli: Arg Parser & Exit Code Controller"]
        subgraph Core["engine: Transport-Agnostic Core"]
            Brief["Briefing Pipeline (1-Shot Vertical Slice)"]
            Inspect["Entity Inspector & Blame Analyzer"]
            Finder["Faceted Search & Hotspot Aggregator"]
            KB["OKF v0.3 Manager & Pinpoint Verifier"]
        end
        subgraph Indexer["ingest: Incremental Sync & Parsers"]
            GitIng["git_ingest: Rev-Walk / Patch-ID / Ancestor Reconciler"]
            CodeIng["code_intel: Tree-sitter Pack + Lexical Fallback"]
            DbIng["schema_ingest: MySQL/PG/SQLite + SQL DDL Parser"]
            DocIng["doc_ingest: HTML (h2-h4) & Markdown Sectioner"]
            PmiIng["cooccur: Natural-Language <-> Identifier PMI Builder"]
        end
        Store["store: SQLite WAL + Custom CJK/Ident Tokenizer + flock"]
    end

    subgraph Disk["Workspace & Local Cache"]
        Repo[("Target Git Repo & Local DB (Read-Only)")]
        OKF["knowledge/ (OKF v0.3 Bundle: Read/Write)"]
        Cache[(".git/kcli/index.sqlite (Disposable Cache)")]
        Toml["kcli.toml (Project Profile)"]
    end

    Agent --> Perm --> Cmd
    Agent -- "Direct File Edit (optional)" --> OKF
    Cmd --> Core
    Core --> Store
    Core --> CodeIng
    Core --> KB
    Indexer --> Store
    GitIng --> Repo
    CodeIng --> Repo
    DbIng --> Repo
    DocIng --> Repo
    KB <--> OKF
    Store <--> Cache
    Toml --> Core
    Toml --> Indexer
```

### モジュール責務一覧

| モジュール | 主な責務 |
| --- | --- |
| `config` | `kcli.toml` の読み込み、デフォルト値補完、除外パス（`globset`）・ロール分類ルールのコンパイル |
| `store` | SQLite 接続管理（WAL、`busy_timeout`）、排他ロック（`flock`）、マイグレーション、カスタムトークナイザ |
| `code_intel` | Tree-sitter による5プリミティブ抽出、字句フォールバック、正規化シンボルハッシュ算出、作業ツリー／`--ref` Blob 解決 |
| `git_ingest` | ブランチ署名判定、リベース安全な差分コミット取り込み、`patch_id` 重複排除、リリース説明マージ、チケット集計 |
| `schema_ingest` | Live DB（MySQL / PostgreSQL / SQLite）の `information_schema` 取得、SQL DDL 静的解析、未適用テーブル検出 |
| `doc_ingest` | HTML（`h2`〜`h4`）および Markdown 見出し単位のセクション分割と正規化ハッシュ算出 |
| `okf` | OKF v0.3 フロントマターのロスレス読み書き（未知キー保持）、脚注アンカー解決、`index.md` / `log.md` 更新、4層鮮度検査 |
| `cooccur` | チケット語彙と変更識別子トークンの共起頻度・PMI 算出、クエリ自動拡張 |
| `engine` | `brief` / `inspect` / `find` / `kb` / `sync` の入出力DTO処理（将来の HTTP / MCP `serve` モードはこの層を直接公開する） |
| `format` | トークン予算制御、パス短縮、件名共通接頭辞圧縮、ヒット数に応じた段階的縮退、「次の一手」文字列生成 |

---

## 3. 設定ファイル仕様（`kcli.toml`）

リポジトリルート（または環境変数 `KCLI_CONFIG` 指定パス）に配置する。ファイルが存在しない場合でも Git とコード解析のみでゼロコンフィグ動作する。

```toml
[project]
name = "app-server"
# インデックス保存先（相対パスはリポジトリ基準。作業ツリーを汚さない .git/ 配下等を推奨）
index_path = ".git/kcli/index.sqlite"
# OKF v0.3 バンドルのディレクトリ（リポジトリ外パスも指定可）
okf_bundle = "knowledge"

[paths]
# 完全除外パス（他人のコード、自動生成物、機密・閲覧禁止ファイル — いかなるコマンドでも読まない）
exclude = ["vendor/**", "node_modules/**", "**/generated/**", "secrets/**"]
# 表示時に省略する頻出ディレクトリ接頭辞
strip_prefixes = ["src/", "internal/app/"]

[roles.code]
# 任意のアーキテクチャ役割ラベル（brief の見出しと優先度に利用。未定義時は参照グラフの Caller IDF で自動推定）
entrypoint = ["**/handler/**", "**/controller/**", "**/batch/**", "**/cmd/**"]
test       = ["**/*_test.*", "**/tests/**", "**/*.spec.*"]

[roles.data]
# テーブル名に対する任意の役割ラベル（例: マスタ系とステート系の分離）
master = ["mst_*", "master_*"]
state  = ["user_*", "account_*"]

[history]
# チケットID抽出用正規表現（キャプチャグループ1をIDとする。一致しないコミットは pr:<番号> または commit:<7桁SHA> として登録）
ticket_patterns = ["(?i)\\b([A-Z][A-Z0-9_]+-\\d+)\\b"]
pr_merge_pattern = "(?i)(?:Merge pull request #|\\(#)(\\d+)\\)?"
parent_ticket_pattern = "(?i)parent(?:_ticket)?:\\s*([A-Z][A-Z0-9_]+-\\d+)"
# 題から除去する定型ノイズ（環境名タグ等の正規表現）
strip_title_patterns = ["^\\[(?:STG|DEV|PROD)\\]\\s*"]
# リリース説明ファイル（後ろに書いたブランチの内容を優先して上書き）
release_branches = ["origin/main", "origin/staging", "origin/develop"]
release_notes_glob = "releases/**/*.md"
# 「コード変更なし（説明のみ）」とみなすファイルパターン
doc_only_globs = ["releases/**", "docs/**", "**/*.md"]
# 鮮度チェック（kb check）時に HEAD に加えて先行変更を監視する最下流統合ブランチ（任意）
downstream_branch = "origin/develop"

[[schemas]]
# driver: "mysql" | "postgres" | "sqlite" | "ddl_only"
driver = "mysql"
dsn_env = "KCLI_DB_DSN"              # 未設定・接続失敗時は警告を出し migrations_dir のDDL解析結果を使用
migrations_dir = "db/migrations"     # CREATE / ALTER / DROP / RENAME を静的解析

[[docs]]
name = "help"
glob = "public/help/**/*.{html,md}"
split_headings = ["h2", "h3", "h4"]

[limits]
default_list_limit = 20
tail_ids_limit = 100
max_okf_concept_chars = 9000
max_indexed_ticket_body_chars = 20000
max_commit_functions_tracked = 60
```

---

## 4. 物理データモデルと排他・トークナイズ設計（`index.sqlite`）

### 4.1 接続プラグマと並列実行時の排他制御

エージェントは複数のサブエージェントや並列ツール呼び出し、Read フックを同時に走らせるため、`SQLITE_BUSY` による失敗を起こさない設計とする。

- **SQLite PRAGMA 設定:**
  ```sql
  PRAGMA journal_mode = WAL;
  PRAGMA synchronous = NORMAL;
  PRAGMA temp_store = MEMORY;
  PRAGMA mmap_size = 268435456; -- 256MB
  PRAGMA busy_timeout = 5000;
  PRAGMA foreign_keys = ON;
  ```
- **差分更新ロック規約（Non-Blocking Read / Single-Writer Sync）:**
  1. コマンド起動時、`refs_signature`（Git ブランチ先端群のハッシュ）または `okf_mtime_signature` に変化がある場合のみ `.git/kcli/index.lock` に対して非ブロッキング `flock(LOCK_EX | LOCK_NB)` を試行する。
  2. ロック取得に成功したプロセスのみが差分インデックス更新トランザクションを実行する。
  3. 他プロセスが更新中（`EWOULDBLOCK`）の場合、最大 3,000ms 共有待機し、タイムアウトしても完了しなければ直前のコミット済み WAL スナップショットを読んで即座にクエリに応答する（冒頭1行に `[info: index sync in progress]` を添える）。

### 4.2 物理 SQLite DDL

```sql
-- 1. インデックス状態・ブランチ先端管理
CREATE TABLE index_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE indexed_refs (
    ref_name   TEXT PRIMARY KEY,
    tip_sha    TEXT NOT NULL
);

-- 2. コミット・チケット履歴
CREATE TABLE commits (
    commit_sha      TEXT PRIMARY KEY,
    patch_id        TEXT NOT NULL,          -- 正規化diffハッシュ（cherry-pick / 再適用判定用）
    ticket_id       TEXT NOT NULL,          -- 実チケットID または pr:<num> / commit:<short_sha>
    author_date     TEXT NOT NULL,          -- ISO 8601 (YYYY-MM-DDTHH:MM:SSZ)
    subject         TEXT NOT NULL,
    body            TEXT NOT NULL,
    pr_number       TEXT,
    commit_kind     TEXT NOT NULL,          -- 'code' | 'doc_only' | 'revert' | 'reapply'
    is_reachable    INTEGER NOT NULL DEFAULT 1,
    changed_files   INTEGER NOT NULL DEFAULT 0,
    overflow_funcs  INTEGER NOT NULL DEFAULT 0 -- 60関数を超えた場合の超過関数数
);
CREATE INDEX idx_commits_ticket ON commits(ticket_id, author_date);
CREATE INDEX idx_commits_patch  ON commits(patch_id);

CREATE TABLE commit_files (
    commit_sha  TEXT NOT NULL REFERENCES commits(commit_sha) ON DELETE CASCADE,
    file_path   TEXT NOT NULL,
    change_type TEXT NOT NULL,              -- 'A' | 'M' | 'D' | 'R'
    is_sql_doc  INTEGER NOT NULL DEFAULT 0, -- リリース説明添付SQL等
    PRIMARY KEY (commit_sha, file_path)
);
CREATE INDEX idx_commit_files_path ON commit_files(file_path);

CREATE TABLE commit_symbols (
    commit_sha      TEXT NOT NULL REFERENCES commits(commit_sha) ON DELETE CASCADE,
    file_path       TEXT NOT NULL,
    symbol_qname    TEXT NOT NULL,          -- Container.Callable または Callable
    symbol_name     TEXT NOT NULL,
    change_kind     TEXT NOT NULL,          -- 'add' | 'mod' | 'del' | 'rename'
    added_lines     INTEGER NOT NULL,       -- コメント・空行・括弧のみを除いた実質追加行
    deleted_lines   INTEGER NOT NULL,       -- 実質削除行
    PRIMARY KEY (commit_sha, file_path, symbol_qname)
);
CREATE INDEX idx_commit_symbols_name ON commit_symbols(symbol_name);
CREATE INDEX idx_commit_symbols_qname ON commit_symbols(file_path, symbol_qname);

CREATE TABLE tickets (
    ticket_id           TEXT PRIMARY KEY,
    is_synthetic        INTEGER NOT NULL DEFAULT 0, -- 0: 正規チケット, 1: pr:/commit:
    title               TEXT NOT NULL,              -- 最大220字・重複/環境タグ整理済み
    summary             TEXT NOT NULL DEFAULT '',   -- 最大300字（リリース説明由来）
    search_body         TEXT NOT NULL DEFAULT '',   -- 最大20,000字
    parent_ticket_id    TEXT,
    release_targets     TEXT NOT NULL DEFAULT '',   -- カンマ区切り
    pr_numbers          TEXT NOT NULL DEFAULT '',
    first_date          TEXT NOT NULL,
    last_date           TEXT NOT NULL,
    code_commit_count   INTEGER NOT NULL DEFAULT 0,
    other_commit_count  INTEGER NOT NULL DEFAULT 0,
    total_effective_loc INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_tickets_parent ON tickets(parent_ticket_id);
CREATE INDEX idx_tickets_last_date ON tickets(last_date DESC);

-- 3. コード解析キャッシュ（Git Blob SHA 単位の不変キャッシュ ＋ 作業ツリー stat マップ）
CREATE TABLE blob_meta (
    blob_sha        TEXT PRIMARY KEY,
    lang            TEXT NOT NULL,
    parser_ver      INTEGER NOT NULL
);

CREATE TABLE worktree_stat_cache (
    file_path       TEXT PRIMARY KEY,
    mtime_ns        INTEGER NOT NULL,
    byte_size       INTEGER NOT NULL,
    blob_sha        TEXT NOT NULL
);

CREATE TABLE blob_symbols (
    blob_sha        TEXT NOT NULL REFERENCES blob_meta(blob_sha) ON DELETE CASCADE,
    symbol_qname    TEXT NOT NULL,
    symbol_name     TEXT NOT NULL,
    kind            TEXT NOT NULL,          -- 'container' | 'callable' | 'value'
    start_line      INTEGER NOT NULL,
    doc_start_line  INTEGER NOT NULL,       -- 直前ドキュメントコメントを含む開始行
    end_line        INTEGER NOT NULL,
    signature       TEXT NOT NULL,
    norm_ast_hash   TEXT NOT NULL,          -- 16桁hex（正規化トークンSHA-256先頭64bit）
    PRIMARY KEY (blob_sha, symbol_qname, start_line)
);
CREATE INDEX idx_blob_symbols_name ON blob_symbols(symbol_name);

CREATE TABLE blob_refs (
    blob_sha            TEXT NOT NULL REFERENCES blob_meta(blob_sha) ON DELETE CASCADE,
    target_name         TEXT NOT NULL,
    target_lower        TEXT NOT NULL,
    enclosing_qname     TEXT NOT NULL DEFAULT '', -- 関数外（トップレベル）は空文字
    line_no             INTEGER NOT NULL,
    is_definition       INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_blob_refs_target ON blob_refs(blob_sha, target_name);
CREATE INDEX idx_blob_refs_lower  ON blob_refs(blob_sha, target_lower);

-- 4. DBスキーマ・DDL変更履歴
CREATE TABLE db_tables (
    table_name      TEXT PRIMARY KEY,
    role_label      TEXT NOT NULL DEFAULT '',   -- 'master' | 'state' | ''
    source_state    TEXT NOT NULL,              -- 'live' | 'migration_only' | 'ddl_fallback'
    table_comment   TEXT NOT NULL DEFAULT '',
    ref_file_count  INTEGER NOT NULL DEFAULT 0,
    norm_schema_hash TEXT NOT NULL
);

CREATE TABLE db_columns (
    table_name      TEXT NOT NULL REFERENCES db_tables(table_name) ON DELETE CASCADE,
    ordinal_pos     INTEGER NOT NULL,
    column_name     TEXT NOT NULL,
    column_type     TEXT NOT NULL,
    is_nullable     INTEGER NOT NULL,
    key_kind        TEXT NOT NULL DEFAULT '',   -- 'PRI' | 'UNI' | 'MUL' | ''
    default_val     TEXT,
    column_comment  TEXT NOT NULL DEFAULT '',
    norm_col_hash   TEXT NOT NULL,
    PRIMARY KEY (table_name, column_name)
);

CREATE TABLE ddl_events (
    table_name      TEXT NOT NULL,
    op_kind         TEXT NOT NULL,              -- 'CREATE' | 'ALTER' | 'DROP' | 'RENAME'
    source_path     TEXT NOT NULL,              -- マイグレーションまたはリリースSQLパス
    ticket_id       TEXT,
    commit_sha      TEXT,
    event_date      TEXT
);
CREATE INDEX idx_ddl_events_table ON ddl_events(table_name);

-- 5. 製品文書（ヘルプHTML / Markdown）セクションキャッシュ
CREATE TABLE doc_sections (
    section_id      TEXT PRIMARY KEY,           -- '<rel_path>#<heading_slug>'
    doc_name        TEXT NOT NULL,
    file_path       TEXT NOT NULL,
    heading_path    TEXT NOT NULL,              -- 'h2題 > h3題 > h4題'
    start_line      INTEGER NOT NULL,
    end_line        INTEGER NOT NULL,
    body_text       TEXT NOT NULL,
    norm_sec_hash   TEXT NOT NULL
);

-- 6. OKF v0.3 バンドル索引
CREATE TABLE okf_concepts (
    concept_id      TEXT PRIMARY KEY,           -- バンドル相対パス（.md 除く）
    file_path       TEXT NOT NULL,
    mtime_ns        INTEGER NOT NULL,
    concept_type    TEXT NOT NULL,
    title           TEXT NOT NULL,
    description     TEXT NOT NULL DEFAULT '',
    status          TEXT NOT NULL DEFAULT 'stable',
    superseded_by   TEXT,
    trust_tier      TEXT NOT NULL,              -- 'human_verified' | 'machine_verified' | 'unverified'
    generated_by    TEXT,
    generated_at    TEXT,
    verified_at     TEXT,
    stale_after     TEXT,
    tags_text       TEXT NOT NULL DEFAULT '',
    aliases_text    TEXT NOT NULL DEFAULT '',
    body_text       TEXT NOT NULL,
    char_count      INTEGER NOT NULL
);

CREATE TABLE okf_sources (
    concept_id      TEXT NOT NULL REFERENCES okf_concepts(concept_id) ON DELETE CASCADE,
    source_id       TEXT NOT NULL,
    resource_uri    TEXT NOT NULL,
    title           TEXT NOT NULL DEFAULT '',
    recorded_hash   TEXT,
    recorded_commit TEXT,
    cited_lines     TEXT NOT NULL DEFAULT '',   -- 本文中で [^source_id] を参照している行・見出しJSON
    PRIMARY KEY (concept_id, source_id)
);

CREATE TABLE okf_links (
    from_concept_id TEXT NOT NULL,
    to_concept_id   TEXT NOT NULL,
    PRIMARY KEY (from_concept_id, to_concept_id)
);

CREATE TABLE alias_groups (
    term_lower      TEXT NOT NULL,
    group_id        TEXT NOT NULL,
    source_concept  TEXT,
    PRIMARY KEY (term_lower, group_id)
);

-- 7. 自然言語 <-> コード識別子 自動共起辞書（PMI）
CREATE TABLE term_identifier_pmi (
    nl_term         TEXT NOT NULL,
    ident_token     TEXT NOT NULL,
    co_ticket_count INTEGER NOT NULL,
    pmi_score       REAL NOT NULL,
    PRIMARY KEY (nl_term, ident_token)
);
CREATE INDEX idx_pmi_lookup ON term_identifier_pmi(nl_term, pmi_score DESC);

-- 8. 統合 FTS5 全文検索テーブル（事前トークナイズ列を使用）
CREATE VIRTUAL TABLE fts_all USING fts5(
    entity_kind UNINDEXED,  -- 'okf' | 'ticket' | 'db_table' | 'db_col' | 'doc'
    entity_id   UNINDEXED,
    title_tok,              -- 重み 8.0
    alias_tok,              -- 重み 6.0 (tags / aliases / table_name)
    summary_tok,            -- 重み 4.0 (description / summary / comments)
    symbol_tok,             -- 重み 3.0 (changed symbols / files / columns)
    body_tok,               -- 重み 1.0
    tokenize = 'unicode61 tokenchars ''_'''
);
```

### 4.3 日本語・識別子ハイブリッドトークナイズ仕様（2文字熟語漏れ防止）

標準の SQLite `trigram` トークナイザは3文字未満の日本語（例：「石」「天井」「課金」）でインデックスが効かず、また外部形態素辞書（数十MB）は単一バイナリの軽量性を損なう。そのため、`fts_all` 格納時およびクエリ時に以下の軽量決定論トークナイザを通す。

1. **ASCII / 識別子トークン:**
   `camelCase`, `PascalCase`, `snake_case`, 数字境界で分割し、小文字化した「構成単語」と「元の連結語」を両方出力する。
   - 例: `ExpireExchangePoints` → `expire`, `exchange`, `points`, `expireexchangepoints`
2. **日本語（CJK）トークン:**
   漢字・カタカナの連続文字列（および3文字以上のひらがな連続）を抽出し、**1文字の場合は unigram、2文字以上の場合は隣接 bi-gram 列**に変換する。
   - 登録時: `期間限定天井` → `期間`, `間限`, `限定`, `定天`, `天井`
   - 検索時: 検索語 `天井` → `"天井"`、`期限切れ` → フレーズ `"期限 限切 切れ"` に変換して FTS5 に投げることで、辞書ゼロで1文字〜長文まで高速・漏れなく一致させる。
3. **`=word`（英単語境界一致）および大文字小文字区別:**
   FTS5 で候補を高速抽出した後、メモリ上で元文字列に対して単語境界（前後が ASCII 英数字・`_` でないこと）または大文字小文字一致のポストフィルタを適用する。

---

## 5. 全コマンドの厳密な入出力・終了コード仕様

### 5.1 終了コード規約（全コマンド共通）

エージェントの Bash 実行ハーネスが「検索結果0件」を「コマンド異常終了」と誤認しないよう、終了コードを明確に分離する。

| 終了コード | 意味 | 発生するケース |
| --- | --- | --- |
| **`0`** | **正常完了** | 検索完了（**ヒット0件の場合も含む**）、`kb check` で全対象が新鮮、`kb` 書き込み成功、`sync` 完了 |
| **`1`** | **鮮度切れ・検証警告** | `kb check` において鮮度切れアンカー、存在しない参照、または規約警告が検出された場合のみ |
| **`2`** | **引数・設定・実行エラー** | 不正なフラグ、`kcli.toml` 構文エラー、対象 Git リポジトリ不在、ファイル書き込み権限エラー等 |

### 5.2 検索クエリ共通文法

| 記法 | 解釈 |
| --- | --- |
| `語A 語B` | 空白区切りはすべて AND 条件 |
| `'語A\|語B'` | パイプ区切りは OR 条件 |
| `=word` | 前後が英数字・アンダースコアでない単語境界一致 |
| `クエリ1 // クエリ2` | 複数クエリを1回で連続実行（`find`）。先のクエリで詳細行を出した ID は後のクエリでは ID のみ列挙 |
| 同義語・共起展開 | `alias_groups`（OKF 定義）は全検索で自動展開（`--exact` で無効化）。`term_identifier_pmi`（履歴共起）は `brief` のみ減衰重み付きで自動展開 |

---

### 5.3 コマンド別詳細リファレンス

#### (1) 引数なし実行（`kcli`）
25行以内で全5コマンドの構文、検索記法、現在のリポジトリ名・OKF Concept数・最終インデックス状態を出力して終了コード `0` で抜ける。

---

#### (2) `kcli brief <語...> [options]` — 初動の縦串ブリーフィング

**オプション:**
- `--exact`: 同義語および共起識別子（PMI）への自動展開を行わない
- `--ref <rev>`: コードと製品文書を指定ブランチ／コミット時点で評価する
- `--limit <N>`: 各セクションの表示上限倍率を調整（既定: 各枠3〜5件、全体約60〜80行以内）
- `--json`: サーバー／プログラム連携用 JSON 出力

**ランキングと縦串構築アルゴリズム:**
1. **クエリ展開:** 入力語 $Q$ から OKF 同義語グループ（重み $1.0$）と、`co_ticket_count >= 3` かつ $\text{PMI} \ge 2.5$ の上位5個の識別子トークン（重み $0.4$）を展開する。
2. **4セクションの抽出:**
   - **`[OKF Knowledge]` (最大4件):** `fts_all (entity_kind='okf')` の BM25 上位。その場で対象 Concept のアンカー鮮度を軽量検証し、`[FRESH|human-verified]`, `[FRESH|draft]`, `[STALE: <source_id> changed in <ticket>]` のバッジと1行 `description` を出力。
   - **`[Entrypoints & Core Code]` (最大6件):** 作業ツリー（または `--ref`）のシンボルから、(a) クエリ語／展開識別子に名前が一致、または (b) 上位ヒットチケット群で変更頻度が高いシンボルを収集。以下のスコアで順位付けし、`entrypoint` ロールから最大2件、中核 `callable`/`value` から最大4件（テストロールは除外または末尾）を行範囲付きで出す：
     $$\text{Score}(s) = \text{NameMatch}(s) + 2.0 \cdot \ln(1 + \text{MatchedTickets}(s)) \cdot \text{IDF}_{\text{caller}}(s)$$
     ここで $\text{IDF}_{\text{caller}}(s) = \ln\left(\frac{N_{\text{files}}}{1 + \text{CallerFiles}(s)}\right)$ により、どこからでも呼ばれる汎用ロガーやユーティリティを自動的に減衰させる。さらに上位コア関数と高頻度（50%以上かつ3回以上）で同時変更される共起シンボルがあれば1件添える。
   - **`[Data Schema]` (最大5件):** テーブル名・コメント・列名一致および上位チケットの DDL/SQL 登場テーブルを `role_label`（`master`, `state` 等）付きで出力し、ヒット関連列と参照ファイル数を添える（DB未接続で DDL フォールバック中の場合は `[warn: DB offline, showing migration DDL]` を1行表示）。
   - **`[Key History]` (Core枠最大3件 ＋ Recent枠最大3件 ＋ 残りID列挙):**
     - **Core枠（仕様の本丸）:** $\text{BM25} \times \ln(2 + \text{total\_effective\_loc})$ 上位。
     - **Recent枠（直近の変更）:** Core枠を除いた一致チケットのうち `last_date` が新しい上位。
     - 残りの一致チケットは `(+N more: ID1 ID2 ...)` として列挙。
3. **末尾 `Next:` 行:** 上位ヒットした OKF Concept・中核関数・テーブルをまとめて深掘りする `kcli inspect ...` の実行例を1行で提示する。0件時は `--exact` 解除や `find --in refs --part` 等の次の一手を提示する。

**出力例:**
```text
=== BRIEF: "天井 期限切れ" (expanded: pity, exchange_point, expire | --exact to disable) ===

[OKF Knowledge] (2 hits)
* [FRESH|human-verified] features/gacha-pity — ガチャ天井（交換Pt）の期限切れ変換仕様
  Summary: 開催終了バッチで未使用Ptを overflow_item_id へ変換しメール配布する
* [STALE: code changed in PROJ-4812] glossary/currency-and-points — ポイント・通貨用語定義

[Entrypoints & Core Code] (top 4 of 11 symbols)
* [entrypoint] handler/lottery_batch.go:28-64 :: LotteryBatchHandler.RunExpire
* [core]       service/lottery_pity.go:85-162 :: PityService.ExpireExchangePoints (changed in 9 tickets)
* [core]       service/present_box.go:40-98   :: PresentService.GrantSystemMail (co-changed 6/9)
* [value]      domain/lottery/types.go:14-32  :: ExpirePolicy (enum)

[Data Schema] (master: 1, state: 2)
* [master] mst_lotteries (cols: id, close_at, pity_limit, overflow_item_id) — refs: 14 files
* [state]  user_lottery_points (cols: user_id, lottery_id, point, expired_at) — refs: 8 files
* [state]  user_presents (cols: id, user_id, item_type, item_id, reason_code) — refs: 31 files

[Key History] (core: 2, recent: 2 | +14 more: PROJ-4102 PROJ-3980 PROJ-3511 ...)
* [core]   PROJ-2100 (2025-08-14) ガチャ交換ポイント・期限切れ自動変換機能の実装 [PityService.ExpireExchangePoints, mst_lotteries]
* [core]   PROJ-3150 (2026-02-03) 複数筐体共通天井ポイント対応 [PityService.ExpireExchangePoints, user_lottery_points]
* [recent] PROJ-4812 (2026-11-28) メンテ延長時の交換期限グレース期間判定修正 [LotteryBatchHandler.RunExpire]
* [recent] commit:9a4f1c2 (2026-12-10) refactor: split batch lock acquisition [LotteryBatchHandler.RunExpire]

Next: `kcli inspect features/gacha-pity service/lottery_pity.go::ExpireExchangePoints mst_lotteries`
```

---

#### (3) `kcli inspect <対象...> [options]` — 種別自動判別の深掘り

1回の呼び出しで複数対象（例: `kcli inspect features/gacha PityService.Expire mst_lotteries PROJ-2100`）をスペース区切りで渡せる。

**オプション:**
- `--ref <rev>`: コード・Blame・文書を指定 Git Ref で読む
- `--full`: 関数の80行制限、チケット本文の3,000字制限、文書節の省略を解除して全文を出す
- `--grep <語>`: シンボル本体またはファイルアウトラインをその語（一致行±2行）で絞り込む
- `--why`: シンボル指定時、行別 Blame 集計を標準の上位3件から詳細モード（最大15コミット＋関連5チケット要点）に広げる

**対象の種別自動判別ルール（上から優先、明示接頭辞 `okf:`, `ticket:`, `commit:`, `db:`, `sym:`, `file:`, `doc:` で強制指定可）:**
1. `okf_concepts.concept_id` または `knowledge/` 相対パスに完全一致 → **OKF Concept 詳細**
2. `tickets.ticket_id` に一致 → **チケット詳細**（チケットIDが2件以上渡された場合は自動的に**複数チケット比較要点モード**に切り替わり、各チケットにつき実質コード変更コミット上位4件＋主要変更関数15件に圧縮表示）
3. 7〜40桁の16進数で Git Commit に一致 → **コミット詳細**（変更関数・実質増減行数・紐づくチケット）
4. `db_tables.table_name` に完全一致 → **DBテーブル詳細**
5. `<path>:<start>-<end>` 形式 → **ファイル指定行範囲のソースコード（行番号付き）**
6. `<path>::<symbol>` 形式、または単一シンボル名 → **コードシンボル詳細**
   - 関数／メソッド：直前コメント＋本体（80行超は先頭40行＋残りのシグネチャ／制御ブロック要約）、1-hop Callers（最大5件、entrypoint優先）、1-hop Callees（最大5件）、Blame上位3チケット（未コミット編集行は `UNCOMMITTED (N lines)` と明記）、このシンボルを `sources[]` に持つ OKF Concept 一覧。
   - クラス／構造体／定数／Enum：定義行とメンバ一覧、および主な参照箇所（定義行に `[def]` 印）。
7. 実在ファイルパス（部分パス・クラス名からの解決も含む、曖昧なら候補一覧） → **ファイル内シンボルアウトライン一覧（行範囲付き）**
8. いずれにも一致しない場合：全シンボル・テーブル・OKF・ファイル名から編集距離／部分一致で近い候補を最大5件挙げて案内する。

---

#### (4) `kcli find <語...> [options]` — 素材指定の網羅検索・集計

**オプション:**
- `--in <tickets|refs|symbols|db|docs|okf>`: 検索軸（省略時は各軸のヒット件数と上位3件ずつの横断一覧）
- `--agg`: `--in tickets` と併用。該当チケット群における「頻出変更ファイル Top 10」「頻出変更関数 Top 10」「関連 SQL/DDL テーブル Top 10」「共起変更ファイルペア Top 5」をそれぞれ代表チケットID 3件付きで集計する
- `-n <件数>`: 詳細行を出す件数（既定 20）
- `--all`: 残りID一覧や子チケットの上限（100件）を解除して全件出力
- `--since YYYY-MM-DD`: 指定日以降に更新があったチケットに限定（`tickets`）
- `--not <語>`: 指定語（`|` および同義語有効）を含む結果を除外（複数回指定可）
- `--no-files`: 変更ファイル名を検索対象から外し、題・概要・本文のみで検索（`tickets`）
- `--funcs`: 変更関数名とコミット SHA も検索対象に含める（`tickets`。未指定時に `--funcs` でヒットが増える場合は末尾に `(+M hits with --funcs)` と1行通知する）
- `--part`: 識別子の単語一致ではなく部分文字列一致にする（`refs`, `symbols`）
- `--lines`: ヒット件数が16件以上でも常に行のコード内容を出力する（`refs`）
- `-i` / `--ignore-case`: `refs` / `symbols` でも大文字小文字を区別しない
- `--sort <relevance|recent>`: チケット並び順（既定 `recent`、`relevance` で BM25 順）
- `--ref <rev>` / `--exact` / `--full`

**`--in tickets` の1行フォーマット:**
`<ID> (<最終作業日>) <題> [— <概要(題と重複なら省略)>] {<検索語一致関数→他関数→テストの順で最大2つ、関数なしならファイル最大3つ>}`
上位 `-n` 件の下に `Remaining (K): ID_21 ID_22 ...` を出力する。

**`--in refs` の3段階自動縮退フォーマット:**
- 1〜15件: `<path>:<line> [<EnclosingSymbol>] <トリム済みコード行>`
- 16〜150件: ファイルごとに1行 `<path>: <FuncA>(12, 45), <FuncB>(88)`
- 151件以上: ファイルごとに1行 `<path>: <FuncA>×8, <FuncB>×3`

---

#### (5) `kcli kb <subcommand>` — OKF v0.3 知識の自由な蓄積・アンカー管理・鮮度検証

エージェントは以下2通りのどちらでも自由に知識を蓄積・更新できる（ハーネス側の権限・フック設計に合わせて選択可能）。
- **方式A（ネイティブファイル編集 ＋ `kb anchor`）:** エージェント自身のファイル編集ツールで `knowledge/**/*.md` を直接作成・編集し、`kcli kb anchor` でアンカーハッシュ計算と `index.md` / `log.md` 同期を行う。
- **方式B（CLI一発書き込み `kb write` / `kb alias`）:** Bash コマンド1回で OKF ファイル生成・アンカー計算・目次更新まで完結させる。

| サブコマンド | 引数・オプション | 動作詳細 |
| --- | --- | --- |
| **`kb check [concept...]`** | `--quiet-ok`, `--ref <rev>` | 指定 Concept（省略時は全バンドル）の OKF v0.3 準拠チェックと4層鮮度検査を実行。問題があれば詳細を出し `exit 1`。`--quiet-ok` 指定時は異常なしファイルを無出力にする。 |
| **`kb write <concept-id>`** | `--type <T>` (新規時必須), `--title <S>`, `--desc <S>`, `--tags <t1,t2>`, `--aliases <a1,a2>`, `--source <id=uri>...`, `--status <S>`, `--by <actor>`, `--body <text>` (省略時は標準入力) | OKF v0.3 ファイルを新規作成または更新する。既存ファイル更新時は未知のフロントマターキーを完全保持する。`generated: { by, at }` を自動記録し、指定された `sources[]` の正規化ハッシュを即時計算、`index.md` と `log.md` を同期する。 |
| **`kb anchor [concept...]`** | `--discover`, `--refresh-hashes` | 既存 Markdown を走査する。`--discover` 時は本文中のバッククォート参照やリンクから未登録の実在シンボル／テーブルを特定して `sources[]` と脚注を自動補完する。`--refresh-hashes` 時は現在のコード／DBハッシュで `x-kcli-hash` を最新化し、`index.md` を再同期する。 |
| **`kb alias <concept-id> <語...>`** | `--remove` | 対象 Concept の `x-kcli-aliases` に同義語・企画用語を重複なく追加（または削除）し、即座に SQLite の `alias_groups` と FTS5 を更新する。 |
| **`kb verify <concept-id>`** | `--by <human:id \| process:id>` | 内容確認完了時に `verified[]` へ現在時刻の検証イベントを追記し、同時に `sources[]` のハッシュを現時点に更新する。 |
| **`kb deprecate <concept-id>`** | `--superseded-by <new-id>` | `status: deprecated`（および移行先 Concept）を設定し、`index.md` と `log.md` に反映する。 |
| **`kb pack <out.tar.gz>`** / **`kb import <src>`** | `--check` | ファイル手渡し共有用に OKF バンドルをパッケージ出力、または外部から受け取ったフォルダ／アーカイブを展開して現リポジトリに対する `kb check` を実行する。 |

---

#### (6) `kcli sync [--full] [--status] [--migrate-legacy]` — インデックス管理・移行
- 通常は各クエリコマンドの冒頭でミリ秒単位の差分同期が自動実行されるため手動実行は不要。
- `kcli sync --full`: `index.sqlite` を破棄して全履歴・全スキーマ・全 Blob キャッシュ・PMI 共起辞書をゼロから再構築する。
- `kcli sync --status`: インデックス済みコミット数、チケット数、キャッシュ Blob 数、DB接続状態、OKF Concept 数を診断表示する。
- `kcli sync --migrate-legacy`: 既存の用語集・同義語ファイル・旧形式機能メモから OKF v0.3 バンドルへの初期変換を行う。

---

## 6. コアアルゴリズム詳細仕様

### 6.1 リベース・ブランチ削除に強い差分 Git インデックス更新

1. `git for-each-ref refs/heads refs/remotes --format="%(refname) %(objectname)"` を取得し、`indexed_refs` テーブルと比較する。完全一致なら **0ms でスキップ**。
2. 変化した Ref について：
   - **純粋な前進（Fast-forward: `old_tip` が `new_tip` の祖先）:** `git rev-list <new_tip> --not <all_old_tips>` で新規コミットのみを抽出する。
   - **リベース／強制プッシュ／ブランチ削除（`old_tip` が非祖先または消滅）:** 新規コミットの取り込みに加え、`git rev-list` で到達不能になった既存コミットの `is_reachable = 0` をマークする。
3. 新規コミットごとに親コミットとの差分ファイルを取り、除外パスを除いた変更ファイルについて親 Blob と子 Blob の `blob_symbols` を比較（未キャッシュ Blob のみ Tree-sitter パース）し、`norm_ast_hash` が変化した `Callable` / `Container` と実質変更行数を `commit_symbols` に記録する（60関数を超えた分は `overflow_funcs` に件数のみ記録）。
4. コミット分類（`commit_kind`）：
   - 全変更ファイルが `doc_only_globs` に一致 → `doc_only`
   - 件名が `Revert "..."` または親と逆パッチ → `revert`
   - 同一チケット内に同じ `patch_id` の先行コミットが存在 → `reapply`（cherry-pick 重複も同一チケット内では1件に集約）
   - それ以外 → `code`
5. **影響チケットのみ再集計:** 今回コミットが追加または到達不能になった `ticket_id` だけを対象に、`tickets` 行、`fts_all` 行、および `term_identifier_pmi` カウントを差分更新する。これにより通常コミット後の更新は **50〜200ms 以内**で完了する。

### 6.2 正規化シンボルハッシュ（`norm_ast_hash`）の算出規則

言語に依存せず「意味のあるコード変更」だけを検知するため、対象シンボルの開始バイト〜終了バイトの AST（字句フォールバック時はテキスト）から以下の手順で 64bit ハッシュを作る。
1. コメントノード（行コメント・ブロックコメント・Docコメント）をすべて除外する。
2. 空白・改行・インデントの差異をすべて単一区切りに正規化する。
3. 単なる区切り括弧のみ（`{`, `}`, `(`, `)`, `;`, `,`）の変更はトークン列として保持しつつ、実質変更行数（`added_lines` / `deleted_lines`）のカウントからはコメント行・空行・括弧のみの行を除外する。
4. 正規化トークン列を SHA-256 ハッシュ化し、先頭 8 バイトを 16桁 hex 文字列として記録する。

### 6.3 OKF v0.3 フロントマター例と 4層鮮度チェック（`kb check`）

```yaml
---
type: Feature
title: ガチャ天井（交換ポイント）の期限切れ変換
description: 開催期間終了時に未使用の交換ポイントを共通アイテムへ変換しメール配布する仕様
tags: [gacha, batch, compensation]
status: stable
generated:
  by: kcli/1.0
  at: 2026-12-16T04:00:00Z
verified:
  - by: human:reviewer
    at: 2026-12-16T04:30:00Z
x-kcli-aliases: [天井, 交換Pt, pity, exchange_point]
sources:
  - id: expire-fn
    resource: code://service/lottery_pity.go#PityService.ExpireExchangePoints
    title: 期限切れポイント変換ロジック
    x-kcli-hash: "8f3a19c2e4019b11"
    x-kcli-commit: "7b3e91a"
  - id: mst-table
    resource: db://mst_lotteries#id,close_at,pity_limit,overflow_item_id
    title: ガチャマスタ定義（天井・変換先カラム）
    x-kcli-hash: "41b0e92a00c812f4"
  - id: origin-ticket
    resource: ticket://PROJ-2100
    title: 初期実装チケット
---
```

`sources[].resource` の標準論理 URI 形式は以下の4種とする（標準 URL `https://...` も OKF 仕様通り許容し、ハッシュ検査対象外とする）：

| URI 形式 | 対象とハッシュ検査内容 |
| --- | --- |
| `code://<path>#<SymbolQName>` | 指定ファイル内の対象シンボルの `norm_ast_hash`（ファイル全体の場合は `#Symbol` 省略可） |
| `db://<table>#<col1,col2,...>` | 指定テーブルの対象列群（`#` 省略時は全列）の `norm_col_hash` 連結ハッシュ |
| `doc://<path>#<heading-slug>` | 製品ヘルプ／文書内の該当見出しセクションの `norm_sec_hash` |
| `ticket://<ticket-id>` | 根拠チケットへの参照リンク（不変の履歴参照として扱い、チケット実在のみ確認） |

**`kb check` 実行時の検査順序と出力:**
1. **OKF 準拠検査:** YAML フロントマターのパース可否、`type` 必須キーの存在、予約ファイル（`index.md`, `log.md`）の構造規約を確認。
2. **明示アンカー検査（HEAD ＋ `downstream_branch`）:**
   - 作業ツリー（または `--ref`）で各 `sources[]` の現在ハッシュを計算し `x-kcli-hash` と比較する。
   - 不一致の場合、`x-kcli-commit`（なければ `verified_at` / `generated_at`）以降に対象シンボルまたはテーブルを変更したコミット・チケットを引き、**本文中で `[^<source_id>]` を引用している見出しと行番号**を特定して出力する。
   - `kcli.toml` に `downstream_branch`（例: `origin/develop`）が設定されている場合、手元 `HEAD` では一致していても下流統合ブランチ側で既にハッシュが変わっていれば `[UPSTREAM-CHANGED in origin/develop]` として事前警告する。
3. **消失リソースの3分類診断:**
   対象ファイルやシンボルが現ツリーにない場合、`commit_files` / `commit_symbols` と他ブランチ Tree を照会し、①「別ブランチ `<branch>` に存在」、②「コミット `<sha>` (`<ticket>`) で削除・リネーム」、③「全履歴に存在しない（タイポの可能性＋類似名候補）」を区別して出力する。
4. **未アンカー参照の補助検査とサイズ警告:**
   本文バッククォート内の明確なコード／テーブル参照で `sources[]` 未登録のものがあれば、`generated_at` 以降の変更有無を補助通知し、本文が `max_okf_concept_chars`（既定9,000字）を超えていれば分割を促す。

---

## 7. ハーネス統合リファレンスと移行手順

### 7.1 エージェントハーネスでの接続パターン（推奨構成）

CLI 自体は書き込み制限を持たないフラットな実行バイナリとし、各ユーザーのハーネス（Claude Code, Antigravity, Cursor, Codex 等）側で以下を設定する。

1. **システム指示／スキル（最小テンプレート）:**
   ```markdown
   ## コードベース調査と知識蓄積ルール
   - 新規箇所の調査を始める際は、個別に grep する前に必ず `kcli brief "<調査したい機能・用語>"` を1回実行して全体地図（OKF知識・起点コード・DB・重要履歴）を取得すること。
   - 深掘りは `kcli inspect <対象1> <対象2>...` でまとめて行い、網羅検索が必要な場合のみ `kcli find` を使うこと。
   - 調査で新たに判明した仕様・エッジケース・用語対応は `knowledge/` 配下の OKF ファイル（`kcli kb write` またはファイル編集＋`kcli kb anchor`）へ積極的に記録・更新すること。
   ```
2. **ハーネス側フック（任意）:**
   - **Read フック:** `knowledge/**/*.md` 読み込み時に `kcli kb check <path> --quiet-ok` を呼び、標準出力があればコンテキストへ注入（失敗や未導入でもブロックしない）。
   - **Post-Edit フック（任意）:** エージェントが `knowledge/**/*.md` を直接ファイル編集した直後に `kcli kb anchor <path> --refresh-hashes` を自動実行すれば、アンカーハッシュ更新と `index.md` 同期を意識せずとも常に整合が保たれる。
   - **権限制御（ハーネス側）:** 自動書き込みを許容するユーザーは `knowledge/**` と `kcli kb *` を自動承認にし、人間確認を挟みたいユーザーはハーネスの Permission 設定で `knowledge/**` への書き込み時のみ確認プロンプトを出す。

### 7.2 既存システムからのマイグレーション手順

1. **プロファイル作成:** 現行スクリプトの除外パス・短縮プレフィックス・チケット正規表現・リリース説明パス・DB接続環境変数を `kcli.toml` に記述する。
2. **一括データ移行（`kcli sync --migrate-legacy`）:**
   - 旧同義語ファイル＋用語集表 → `knowledge/glossary/*.md`（`type: Domain Term`, `x-kcli-aliases`）へ変換。
   - 旧機能メモ（冒頭3行「最終確認日・検索語・参照ブランチ」付き） → `knowledge/features/*.md`（`type: Feature`, `verified`, `tags`）へ変換し、本文中の明確なファイル・関数・テーブル参照を解決して初期 `sources[]`（`x-kcli-hash` 付き）と `index.md` を生成する。
3. **フルインデックス生成と検収:** `kcli sync --full` を実行し、過去の実タスクで `kcli brief` 1回の出力に期待するメモ・中核関数・テーブル・本丸チケットが揃うことを確認して旧スクリプト群から切り替える。
