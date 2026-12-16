# Next-Generation Agent Investigation & Knowledge CLI (`kcli`) Specification (v1.0)

---

## 1. Design Principles and Confirmed Scope

This specification defines the architecture and implementation contract for `kcli`, an investigation and knowledge-management CLI for AI coding agents. While preserving token efficiency, full listing of remaining IDs to prevent redundant searches, next-step guidance, and strict read-only handling of target repositories and databases, `kcli` optimizes initial orientation turns, knowledge feedback loops, language agnosticism, and incremental index updates.

> [!IMPORTANT]
> **Core Architectural Principles**
> 1. **1-Turn Orientation & 5-Command System:** Five commands — **`brief` / `inspect` / `find` / `kb` / `sync`** — cover initial cross-cutting orientation, pinpoint deep dives, and knowledge upkeep in minimal turns.
> 2. **Language-, Architecture-, and Framework-Agnostic Core:** Combines Tree-sitter common symbol abstraction (with lexical fallback for unsupported languages), reference-graph topology inference, and declarative project profiles (`kcli.toml`) without hardcoding language or framework assumptions.
> 3. **Five Standard Data Adapters:** Git history (commits, PRs, release notes), source code, RDB schemas (`information_schema` + SQL migrations / release SQL), product documentation (HTML / Markdown), and knowledge bundles (OKF v0.3).
> 4. **Unrestricted Agent Knowledge Writes (Mechanism vs. Policy Separation):** Adopts **Open Knowledge Format (OKF) v0.3**. The CLI imposes no quarantine folders or approval locks, allowing agents to freely create, update, and anchor knowledge. Write permissions, hooks, and review gates are delegated to **each user's agent harness**.
> 5. **Stateless, Local-First, Future Server-Ready:** Eliminates implicit session-based omission so outputs are always idempotent. Runs locally as a fast single binary with zero external network calls, while isolating the `engine` layer so future index sync or self-hosted server (`serve`) modes can expose it directly.

---

## 2. System Architecture and Module Boundaries

`kcli` is implemented in **Rust**, enabling distribution as a **single static binary** with bundled SQLite (including FTS5) and Tree-sitter parsers, zero runtime dependencies, and millisecond-level one-shot startup.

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

### Module Responsibilities

| Module | Primary Responsibilities |
| --- | --- |
| `config` | Load `kcli.toml`, apply defaults, compile path exclusion rules (`globset`) and role classifiers |
| `store` | SQLite connection management (WAL, `busy_timeout`), exclusive locking (`flock`), migrations, custom tokenizer |
| `code_intel` | Tree-sitter 5-primitive extraction, lexical fallback, normalized symbol hashing, worktree / `--ref` blob resolution |
| `git_ingest` | Branch signature comparison, rebase-safe incremental commit ingestion, `patch_id` deduplication, release-note merging, ticket aggregation |
| `schema_ingest` | Live DB (`information_schema`) inspection for MySQL / PostgreSQL / SQLite, static SQL DDL parsing, unapplied-table detection |
| `doc_ingest` | Section splitting by HTML (`h2`–`h4`) and Markdown headings with normalized section hashing |
| `okf` | Lossless OKF v0.3 frontmatter read/write (preserving unknown keys), footnote anchor resolution, `index.md` / `log.md` sync, 4-layer staleness verification |
| `cooccur` | Ticket-vocabulary and changed-identifier co-occurrence counts, PMI scoring, automatic query expansion |
| `engine` | Transport-agnostic DTO orchestration for `brief` / `inspect` / `find` / `kb` / `sync` (exposed directly by future HTTP / MCP `serve` mode) |
| `format` | Token-budget control, path prefix stripping, shared subject-prefix compression, hit-count-based progressive degradation, `Next:` hint generation |

---

## 3. Configuration File Specification (`kcli.toml`)

Place `kcli.toml` at the repository root (or specify its path via the `KCLI_CONFIG` environment variable). When absent, `kcli` operates zero-config using Git history and code analysis alone.

```toml
[project]
name = "app-server"
# Index path (relative to repo root; placing under .git/ keeps the working tree clean)
index_path = ".git/kcli/index.sqlite"
# OKF v0.3 bundle directory (paths outside the repo are also allowed)
okf_bundle = "knowledge"

[paths]
# Total exclusion globs (vendor, generated, secrets — never read by any command)
exclude = ["vendor/**", "node_modules/**", "**/generated/**", "secrets/**"]
# Frequently occurring directory prefixes stripped from display paths
strip_prefixes = ["src/", "internal/app/"]

[roles.code]
# Optional architectural role labels (used for brief headings and ranking; auto-inferred via Caller IDF if omitted)
entrypoint = ["**/handler/**", "**/controller/**", "**/batch/**", "**/cmd/**"]
test       = ["**/*_test.*", "**/tests/**", "**/*.spec.*"]

[roles.data]
# Optional table role labels (e.g. separating master/reference tables from user state tables)
master = ["mst_*", "master_*"]
state  = ["user_*", "account_*"]

[history]
# Regex patterns for ticket ID extraction (capture group 1 is the ID; unmatched commits become pr:<num> or commit:<7-hex>)
ticket_patterns = ["(?i)\\b([A-Z][A-Z0-9_]+-\\d+)\\b"]
pr_merge_pattern = "(?i)(?:Merge pull request #|\\(#)(\\d+)\\)?"
parent_ticket_pattern = "(?i)parent(?:_ticket)?:\\s*([A-Z][A-Z0-9_]+-\\d+)"
# Boilerplate noise stripped from titles (e.g. environment tags)
strip_title_patterns = ["^\\[(?:STG|DEV|PROD)\\]\\s*"]
# Release-note sources (later branches override earlier ones)
release_branches = ["origin/main", "origin/staging", "origin/develop"]
release_notes_glob = "releases/**/*.md"
# Globs treated as doc-only changes (no code changes)
doc_only_globs = ["releases/**", "docs/**", "**/*.md"]
# Optional downstream integration branch monitored alongside HEAD during `kb check`
downstream_branch = "origin/develop"

[[schemas]]
# driver: "mysql" | "postgres" | "sqlite" | "ddl_only"
driver = "mysql"
dsn_env = "KCLI_DB_DSN"              # If unset or unreachable, warns and falls back to migrations_dir DDL
migrations_dir = "db/migrations"     # Static parser for CREATE / ALTER / DROP / RENAME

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

## 4. Physical Data Model, Concurrency, and Tokenization (`index.sqlite`)

### 4.1 Connection Pragmas and Concurrent Execution Control

Because agents run parallel subagents, concurrent tool calls, and read hooks simultaneously, `kcli` is designed to avoid `SQLITE_BUSY` failures:

- **SQLite PRAGMAs:**
  ```sql
  PRAGMA journal_mode = WAL;
  PRAGMA synchronous = NORMAL;
  PRAGMA temp_store = MEMORY;
  PRAGMA mmap_size = 268435456; -- 256MB
  PRAGMA busy_timeout = 5000;
  PRAGMA foreign_keys = ON;
  ```
- **Incremental Sync Locking (Non-Blocking Read / Single-Writer Sync):**
  1. On startup, only if `refs_signature` (hash of Git branch tips) or `okf_mtime_signature` changed, attempt a non-blocking `flock(LOCK_EX | LOCK_NB)` on `.git/kcli/index.lock`.
  2. Only the process that acquires the lock runs the incremental index update transaction.
  3. If another process holds the lock (`EWOULDBLOCK`), wait up to 3,000 ms for it to finish; if still busy, read the latest committed WAL snapshot and answer the query immediately (prepending `[info: index sync in progress]`).

### 4.2 Physical SQLite DDL

```sql
-- 1. Index metadata & branch tips
CREATE TABLE index_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE indexed_refs (
    ref_name   TEXT PRIMARY KEY,
    tip_sha    TEXT NOT NULL
);

-- 2. Commit & ticket history
CREATE TABLE commits (
    commit_sha      TEXT PRIMARY KEY,
    patch_id        TEXT NOT NULL,          -- Normalized diff hash (for cherry-pick / reapply detection)
    ticket_id       TEXT NOT NULL,          -- Real ticket ID or pr:<num> / commit:<short_sha>
    author_date     TEXT NOT NULL,          -- ISO 8601 (YYYY-MM-DDTHH:MM:SSZ)
    subject         TEXT NOT NULL,
    body            TEXT NOT NULL,
    pr_number       TEXT,
    commit_kind     TEXT NOT NULL,          -- 'code' | 'doc_only' | 'revert' | 'reapply'
    is_reachable    INTEGER NOT NULL DEFAULT 1,
    changed_files   INTEGER NOT NULL DEFAULT 0,
    overflow_funcs  INTEGER NOT NULL DEFAULT 0 -- Count of functions exceeding the 60-function cap
);
CREATE INDEX idx_commits_ticket ON commits(ticket_id, author_date);
CREATE INDEX idx_commits_patch  ON commits(patch_id);

CREATE TABLE commit_files (
    commit_sha  TEXT NOT NULL REFERENCES commits(commit_sha) ON DELETE CASCADE,
    file_path   TEXT NOT NULL,
    change_type TEXT NOT NULL,              -- 'A' | 'M' | 'D' | 'R'
    is_sql_doc  INTEGER NOT NULL DEFAULT 0, -- Release-note attached SQL, etc.
    PRIMARY KEY (commit_sha, file_path)
);
CREATE INDEX idx_commit_files_path ON commit_files(file_path);

CREATE TABLE commit_symbols (
    commit_sha      TEXT NOT NULL REFERENCES commits(commit_sha) ON DELETE CASCADE,
    file_path       TEXT NOT NULL,
    symbol_qname    TEXT NOT NULL,          -- Container.Callable or Callable
    symbol_name     TEXT NOT NULL,
    change_kind     TEXT NOT NULL,          -- 'add' | 'mod' | 'del' | 'rename'
    added_lines     INTEGER NOT NULL,       -- Effective added lines (excluding comments/blanks/braces-only)
    deleted_lines   INTEGER NOT NULL,       -- Effective deleted lines
    PRIMARY KEY (commit_sha, file_path, symbol_qname)
);
CREATE INDEX idx_commit_symbols_name ON commit_symbols(symbol_name);
CREATE INDEX idx_commit_symbols_qname ON commit_symbols(file_path, symbol_qname);

CREATE TABLE tickets (
    ticket_id           TEXT PRIMARY KEY,
    is_synthetic        INTEGER NOT NULL DEFAULT 0, -- 0: real ticket, 1: pr:/commit:
    title               TEXT NOT NULL,              -- Up to 220 chars, deduplicated & env-tag stripped
    summary             TEXT NOT NULL DEFAULT '',   -- Up to 300 chars (from release notes)
    search_body         TEXT NOT NULL DEFAULT '',   -- Up to 20,000 chars
    parent_ticket_id    TEXT,
    release_targets     TEXT NOT NULL DEFAULT '',   -- Comma-separated
    pr_numbers          TEXT NOT NULL DEFAULT '',
    first_date          TEXT NOT NULL,
    last_date           TEXT NOT NULL,
    code_commit_count   INTEGER NOT NULL DEFAULT 0,
    other_commit_count  INTEGER NOT NULL DEFAULT 0,
    total_effective_loc INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_tickets_parent ON tickets(parent_ticket_id);
CREATE INDEX idx_tickets_last_date ON tickets(last_date DESC);

-- 3. Code analysis cache (immutable per Git Blob SHA + worktree stat map)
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
    doc_start_line  INTEGER NOT NULL,       -- Start line including preceding doc comment
    end_line        INTEGER NOT NULL,
    signature       TEXT NOT NULL,
    norm_ast_hash   TEXT NOT NULL,          -- 16-hex (first 64 bits of normalized token SHA-256)
    PRIMARY KEY (blob_sha, symbol_qname, start_line)
);
CREATE INDEX idx_blob_symbols_name ON blob_symbols(symbol_name);

CREATE TABLE blob_refs (
    blob_sha            TEXT NOT NULL REFERENCES blob_meta(blob_sha) ON DELETE CASCADE,
    target_name         TEXT NOT NULL,
    target_lower        TEXT NOT NULL,
    enclosing_qname     TEXT NOT NULL DEFAULT '', -- Empty string for top-level references
    line_no             INTEGER NOT NULL,
    is_definition       INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_blob_refs_target ON blob_refs(blob_sha, target_name);
CREATE INDEX idx_blob_refs_lower  ON blob_refs(blob_sha, target_lower);

-- 4. DB schema & DDL change history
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
    source_path     TEXT NOT NULL,              -- Migration or release SQL path
    ticket_id       TEXT,
    commit_sha      TEXT,
    event_date      TEXT
);
CREATE INDEX idx_ddl_events_table ON ddl_events(table_name);

-- 5. Product documentation (HTML / Markdown) section cache
CREATE TABLE doc_sections (
    section_id      TEXT PRIMARY KEY,           -- '<rel_path>#<heading_slug>'
    doc_name        TEXT NOT NULL,
    file_path       TEXT NOT NULL,
    heading_path    TEXT NOT NULL,              -- 'h2 title > h3 title > h4 title'
    start_line      INTEGER NOT NULL,
    end_line        INTEGER NOT NULL,
    body_text       TEXT NOT NULL,
    norm_sec_hash   TEXT NOT NULL
);

-- 6. OKF v0.3 bundle index
CREATE TABLE okf_concepts (
    concept_id      TEXT PRIMARY KEY,           -- Bundle-relative path without .md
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
    cited_lines     TEXT NOT NULL DEFAULT '',   -- JSON of headings/lines citing [^source_id] in body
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

-- 7. Natural-language <-> code-identifier co-occurrence dictionary (PMI)
CREATE TABLE term_identifier_pmi (
    nl_term         TEXT NOT NULL,
    ident_token     TEXT NOT NULL,
    co_ticket_count INTEGER NOT NULL,
    pmi_score       REAL NOT NULL,
    PRIMARY KEY (nl_term, ident_token)
);
CREATE INDEX idx_pmi_lookup ON term_identifier_pmi(nl_term, pmi_score DESC);

-- 8. Unified FTS5 full-text search table (pre-tokenized columns)
CREATE VIRTUAL TABLE fts_all USING fts5(
    entity_kind UNINDEXED,  -- 'okf' | 'ticket' | 'db_table' | 'db_col' | 'doc'
    entity_id   UNINDEXED,
    title_tok,              -- Weight 8.0
    alias_tok,              -- Weight 6.0 (tags / aliases / table_name)
    summary_tok,            -- Weight 4.0 (description / summary / comments)
    symbol_tok,             -- Weight 3.0 (changed symbols / files / columns)
    body_tok,               -- Weight 1.0
    tokenize = 'unicode61 tokenchars ''_'''
);
```

### 4.3 Hybrid CJK & Identifier Tokenization (Preventing Short-Compound Misses)

SQLite's built-in `trigram` tokenizer misses CJK terms shorter than 3 characters, while shipping an external morphological dictionary (tens of MB) would bloat the single binary. Instead, `kcli` applies a lightweight deterministic pre-tokenizer on both indexing and querying of `fts_all`:

1. **ASCII / Identifier Tokens:**
   Splits on `camelCase`, `PascalCase`, `snake_case`, and digit boundaries, emitting both the lowercased constituent words and the original concatenated token.
   - Example: `ExpireRewardPoints` → `expire`, `reward`, `points`, `expirerewardpoints`
2. **CJK Tokens:**
   Extracts contiguous CJK runs (Han/Kanji, Katakana, and Hiragana runs of 3+ chars) and emits a **unigram for 1-character terms** or **adjacent bigrams for 2+ character terms** (plus unigrams so 1-char queries still match longer compounds).
   - At query time, a 2-character CJK term becomes a single bigram token and a 3+ character CJK term becomes a quoted bigram phrase for FTS5, achieving dictionary-free recall from single characters to long compounds.
3. **`=word` (Word-Boundary Match) & Case Sensitivity:**
   After fast candidate retrieval via FTS5, an in-memory post-filter enforces ASCII word boundaries (not adjacent to `[A-Za-z0-9_]`) or exact case matching against the original text.

---

## 5. Command I/O and Exit Code Specification

### 5.1 Exit Code Convention (All Commands)

Exit codes are strictly separated so an agent's shell harness never mistakes "zero search hits" for a command failure:

| Exit Code | Meaning | When It Occurs |
| --- | --- | --- |
| **`0`** | **Success** | Search completed (**including 0 hits**), `kb check` found all targets fresh, `kb` write succeeded, or `sync` completed |
| **`1`** | **Staleness / Validation Warning** | Only when `kb check` detects stale anchors, missing references, or OKF convention warnings |
| **`2`** | **Argument / Config / Runtime Error** | Invalid flags, `kcli.toml` syntax error, missing Git repository, file write permission error, etc. |

### 5.2 Shared Query Syntax

| Syntax | Semantics |
| --- | --- |
| `termA termB` | Space-separated terms are combined with AND |
| `'termA\|termB'` | Pipe-separated terms are combined with OR |
| `=word` | Word-boundary match (not adjacent to ASCII alphanumeric or `_`) |
| `query1 // query2` | Execute multiple queries in a single invocation (`find`); IDs already shown in detail by an earlier query are listed by ID only in subsequent queries |
| Alias & PMI Expansion | `alias_groups` (OKF definitions) expand across all searches (disable with `--exact`). `term_identifier_pmi` (history co-occurrence) expands automatically in `brief` with decayed weight |

---

### 5.3 Detailed Command Reference

#### (1) No Arguments (`kcli`)
Prints a concise overview (within 25 lines) showing all 5 command syntaxes, query syntax, current repository name, OKF concept count, and index status, then exits with code `0`.

---

#### (2) `kcli brief <terms...> [options]` — 1-Turn Vertical Briefing

**Options:**
- `--exact`: Disable automatic alias and PMI identifier expansion
- `--ref <rev>`: Evaluate code and product docs at the specified branch/commit
- `--limit <N>`: Scale per-section display limits (default: 3–5 items per section, ~60–80 lines total)
- `--json`: Structured JSON output for programmatic / server integration

**Ranking & Vertical-Slice Pipeline:**
1. **Query Expansion:** Expands input terms $Q$ with OKF alias groups (weight $1.0$) and up to 5 identifier tokens with `co_ticket_count >= 3` and $\text{PMI} \ge 2.5$ (weight $0.4$).
2. **Four Sections:**
   - **`[OKF Knowledge]` (up to 4):** Top BM25 hits in `fts_all (entity_kind='okf')`. Runs lightweight on-the-fly anchor verification and prints badges (`[FRESH|human-verified]`, `[FRESH|draft]`, `[STALE: <source_id> changed in <ticket>]`) with a one-line `description`.
   - **`[Entrypoints & Core Code]` (up to 6):** Collects symbols from the working tree (or `--ref`) that (a) match query/expanded terms by name or (b) are frequently changed in top matching tickets. Ranks them with:
     $$\text{Score}(s) = \text{NameMatch}(s) + 2.0 \cdot \ln(1 + \text{MatchedTickets}(s)) \cdot \text{IDF}_{\text{caller}}(s)$$
     where $\text{IDF}_{\text{caller}}(s) = \ln\left(\frac{N_{\text{files}}}{1 + \text{CallerFiles}(s)}\right)$ automatically dampens ubiquitous loggers and helpers. Outputs up to 2 `entrypoint` symbols and up to 4 core `callable`/`value` symbols (excluding or demoting `test` roles) with line ranges, plus 1 co-changed symbol if it changes alongside the top core function in $\ge 50\%$ of commits (minimum 3).
   - **`[Data Schema]` (up to 5):** Outputs matching tables (by name, comment, columns, or DDL/SQL appearances in top tickets) with `role_label` (`master`, `state`, etc.), relevant columns, and referencing file count (prints `[warn: DB offline, showing migration DDL]` if running in DDL fallback mode).
   - **`[Key History]` (up to 3 Core + up to 3 Recent + remaining IDs):**
     - **Core (foundational specs):** Top by $\text{BM25} \times \ln(2 + \text{total\_effective\_loc})$.
     - **Recent (latest changes):** Most recent `last_date` among matching tickets not already in Core.
     - Remaining matching tickets are listed inline as `(+N more: ID1 ID2 ...)`.
3. **Trailing `Next:` Line:** Suggests a single `kcli inspect ...` command combining the top OKF concept, core symbol, and table. When 0 hits are found, suggests next steps such as removing `--exact` or running `find --in refs --part`.

**Example Output:**
```text
=== BRIEF: "points expire" (expanded: reward_point, credit_expiry | --exact to disable) ===

[OKF Knowledge] (2 hits)
* [FRESH|human-verified] features/loyalty-points-expiry — Reward point expiration conversion
  Summary: End-of-period batch converts expiring reward points to fallback_voucher_id and sends email notice
* [STALE: code changed in PROJ-4812] glossary/billing-and-points — Points & billing terminology

[Entrypoints & Core Code] (top 4 of 11 symbols)
* [entrypoint] handler/loyalty_batch.go:28-64 :: LoyaltyBatchHandler.RunExpire
* [core]       service/point_expiry.go:85-162 :: PointExpiryService.ExpireRewardPoints (changed in 9 tickets)
* [core]       service/notification.go:40-98  :: NotificationService.SendExpiryNotice (co-changed 6/9)
* [value]      domain/loyalty/types.go:14-32  :: ExpirePolicy (enum)

[Data Schema] (master: 1, state: 2)
* [master] mst_campaigns (cols: id, end_at, expire_days, fallback_voucher_id) — refs: 14 files
* [state]  user_reward_points (cols: user_id, campaign_id, point, expired_at) — refs: 8 files
* [state]  user_notifications (cols: id, user_id, channel_type, template_id, reason_code) — refs: 31 files

[Key History] (core: 2, recent: 2 | +14 more: PROJ-4102 PROJ-3980 PROJ-3511 ...)
* [core]   PROJ-2100 (2025-08-14) Implement reward-point expiration and voucher conversion [PointExpiryService.ExpireRewardPoints, mst_campaigns]
* [core]   PROJ-3150 (2026-02-03) Support shared reward points across campaigns [PointExpiryService.ExpireRewardPoints, user_reward_points]
* [recent] PROJ-4812 (2026-11-28) Fix grace-period check during maintenance window [LoyaltyBatchHandler.RunExpire]
* [recent] commit:9a4f1c2 (2026-12-10) refactor: split batch lock acquisition [LoyaltyBatchHandler.RunExpire]

Next: `kcli inspect features/loyalty-points-expiry service/point_expiry.go::ExpireRewardPoints mst_campaigns`
```

---

#### (3) `kcli inspect <targets...> [options]` — Auto-Classified Deep Dive

Accepts multiple space-separated targets in a single call (e.g., `kcli inspect features/loyalty-points-expiry PointExpiryService.ExpireRewardPoints mst_campaigns PROJ-2100`).

**Options:**
- `--ref <rev>`: Read code, blame, and docs at the specified Git ref
- `--full`: Disable truncation limits (80 lines for functions, 3,000 chars for ticket bodies, doc section previews)
- `--grep <term>`: Filter symbol body or file outline to matching lines (±2 context lines)
- `--why`: Expand symbol line-blame summary from the default top 3 commits to detailed mode (up to 15 commits + 5 related ticket summaries)

**Target Auto-Classification Priority (can be forced with explicit prefixes `okf:`, `ticket:`, `commit:`, `db:`, `sym:`, `file:`, `doc:`):**
1. Exact match on `okf_concepts.concept_id` or `knowledge/`-relative path → **OKF Concept Detail**
2. Match on `tickets.ticket_id` → **Ticket Detail** (when 2+ ticket IDs are passed, automatically switches to **multi-ticket comparison mode**, compressing each ticket to top 4 code commits + 15 key changed functions)
3. 7–40 hex characters matching a Git commit → **Commit Detail** (changed functions, effective LOC delta, linked ticket)
4. Exact match on `db_tables.table_name` → **DB Table Detail**
5. `<path>:<start>-<end>` format → **Source Line Range (with line numbers)**
6. `<path>::<symbol>` format or bare symbol name → **Code Symbol Detail**
   - Functions/methods: preceding doc comment + body (if >80 lines, first 40 lines + summarized signatures/control blocks), 1-hop Callers (up to 5, prioritizing entrypoints), 1-hop Callees (up to 5), top 3 blame tickets (uncommitted lines labeled `UNCOMMITTED (N lines)`), and OKF concepts citing this symbol in `sources[]`.
   - Classes/structs/constants/enums: definition lines, member list, and key references (definitions marked `[def]`).
7. Existing file path (including partial path / class-name resolution; lists candidates if ambiguous) → **File Symbol Outline (with line ranges)**
8. No match: suggests up to 5 closest candidates across symbols, tables, OKF concepts, and file paths via edit distance / substring match.

---

#### (4) `kcli find <terms...> [options]` — Faceted Search & Aggregation

**Options:**
- `--in <tickets|refs|symbols|db|docs|okf>`: Target facet (if omitted, prints hit counts and top 3 hits per facet)
- `--agg`: Used with `--in tickets`. Aggregates Top 10 changed files, Top 10 changed functions, Top 10 referenced SQL/DDL tables, and Top 5 co-changed file pairs, each with up to 3 representative ticket IDs
- `-n <count>`: Number of detailed rows to display (default: 20)
- `--all`: Remove the 100-item cap on remaining ID lists and child tickets
- `--since YYYY-MM-DD`: Filter tickets updated on or after the date (`tickets`)
- `--not <term>`: Exclude results matching the term (supports `|` and aliases; repeatable)
- `--no-files`: Exclude changed file paths from ticket search, matching title/summary/body only (`tickets`)
- `--funcs`: Include changed function names and commit SHAs in ticket search (`tickets`; when omitted and `--funcs` would yield extra hits, appends `(+M hits with --funcs)`)
- `--part`: Use substring match instead of whole-identifier match (`refs`, `symbols`)
- `--lines`: Always print matching source lines even when hits >= 16 (`refs`)
- `-i` / `--ignore-case`: Case-insensitive matching for `refs` / `symbols`
- `--sort <relevance|recent>`: Ticket ordering (default: `recent`; `relevance` sorts by BM25)
- `--ref <rev>` / `--exact` / `--full`

**`--in tickets` 1-Line Format:**
`<ID> (<last_date>) <title> [— <summary (omitted if redundant)>] {<up to 2 functions prioritized by query-match -> other -> test, or up to 3 files if no functions>}`
Followed by `Remaining (K): ID_21 ID_22 ...` below the top `-n` items.

**`--in refs` 3-Tier Progressive Degradation:**
- 1–15 hits: `<path>:<line> [<EnclosingSymbol>] <trimmed source line>`
- 16–150 hits: one line per file `<path>: <FuncA>(12, 45), <FuncB>(88)`
- 151+ hits: one line per file `<path>: <FuncA>×8, <FuncB>×3`

---

#### (5) `kcli kb <subcommand>` — OKF v0.3 Knowledge Management & Staleness Verification

Agents can maintain knowledge in either of two ways (choosing whichever fits the user's harness permissions and hooks):
- **Mode A (Native File Edit + `kb anchor`):** Directly create/edit `knowledge/**/*.md` using file-editing tools, then run `kcli kb anchor` to compute anchor hashes and sync `index.md` / `log.md`.
- **Mode B (One-Shot CLI `kb write` / `kb alias`):** Create/update OKF files, compute anchor hashes, and refresh indexes in a single shell command.

| Subcommand | Arguments & Options | Behavior |
| --- | --- | --- |
| **`kb check [concept...]`** | `--quiet-ok`, `--ref <rev>` | Runs OKF v0.3 schema validation and 4-layer staleness checks on specified concepts (or the entire bundle). Exits `1` if issues are found. With `--quiet-ok`, suppresses output for fresh files. |
| **`kb write <concept-id>`** | `--type <T>` (required on create), `--title <S>`, `--desc <S>`, `--tags <t1,t2>`, `--aliases <a1,a2>`, `--source <id=uri>...`, `--status <S>`, `--by <actor>`, `--body <text>` (reads stdin if omitted) | Creates or updates an OKF v0.3 file. Losslessly preserves unknown frontmatter keys on update. Records `generated: { by, at }`, computes normalized hashes for `sources[]`, and syncs `index.md` and `log.md`. |
| **`kb anchor [concept...]`** | `--discover`, `--refresh-hashes` | Scans existing Markdown files. `--discover` resolves unregistered backtick/link references to real symbols/tables and adds `sources[]` and footnotes. `--refresh-hashes` refreshes `x-kcli-hash` to current code/DB hashes and resyncs `index.md`. |
| **`kb alias <concept-id> <terms...>`** | `--remove` | Adds (or removes) deduplicated domain terms/synonyms in `x-kcli-aliases`, immediately updating SQLite `alias_groups` and FTS5. |
| **`kb verify <concept-id>`** | `--by <human:id \| process:id>` | Appends a timestamped verification entry to `verified[]` and updates `sources[]` hashes to current values. |
| **`kb deprecate <concept-id>`** | `--superseded-by <new-id>` | Sets `status: deprecated` (and optional `superseded_by`), updating `index.md` and `log.md`. |
| **`kb pack <out.tar.gz>`** / **`kb import <src>`** | `--check` | Packages an OKF bundle into a tarball for sharing, or imports a directory/archive and optionally runs `kb check` against the current repository. |

---

#### (6) `kcli sync [--full] [--status] [--migrate-legacy]` — Index Management & Migration
- Normally unnecessary to run manually because every query command runs millisecond-level incremental sync automatically.
- `kcli sync --full`: Discards `index.sqlite` and rebuilds all history, schemas, blob caches, and the PMI dictionary from scratch.
- `kcli sync --status`: Displays diagnostics (indexed commits, tickets, cached blobs, DB connection state, OKF concept count).
- `kcli sync --migrate-legacy`: Converts legacy glossaries, synonym files, and feature notes into an OKF v0.3 bundle.

---

## 6. Core Algorithm Specifications

### 6.1 Rebase- and Branch-Deletion-Safe Incremental Git Indexing

1. Run `git for-each-ref refs/heads refs/remotes --format="%(refname) %(objectname)"` and compare against `indexed_refs`. If identical, **skip in 0 ms**.
2. For changed refs:
   - **Fast-forward (`old_tip` is an ancestor of `new_tip`):** Extract only new commits via `git rev-list <new_tip> --not <all_old_tips>`.
   - **Rebase / Force-push / Branch deletion (`old_tip` is not an ancestor or disappeared):** Ingest new commits and mark unreachable existing commits with `is_reachable = 0`.
3. For each new commit, diff changed files against its parent (respecting `[paths].exclude`), compare parent vs. child `blob_symbols` (Tree-sitter parsing only uncached blobs), and record `Callable` / `Container` entries whose `norm_ast_hash` changed along with effective line deltas in `commit_symbols` (functions beyond 60 are counted in `overflow_funcs`).
4. Commit classification (`commit_kind`):
   - All changed files match `doc_only_globs` → `doc_only`
   - Subject starts with `Revert "..."` or inverse patch of parent → `revert`
   - Earlier commit in the same ticket has the same `patch_id` → `reapply` (deduplicates cherry-picks within a ticket)
   - Otherwise → `code`
5. **Affected-Ticket Re-Aggregation Only:** Recompute `tickets`, `fts_all`, and `term_identifier_pmi` entries only for `ticket_id`s whose commits were added or became unreachable. Typical post-commit updates complete in **50–200 ms**.

### 6.2 Normalized Symbol Hash (`norm_ast_hash`) Rules

To detect only semantically meaningful code changes across languages, compute a 64-bit hash from the symbol's byte-range AST (or text in lexical fallback):
1. Strip all comment nodes (line, block, and doc comments).
2. Normalize all whitespace, newlines, and indentation differences to a single separator.
3. Retain punctuation tokens (`{`, `}`, `(`, `)`, `;`, `,`) in the token stream while excluding comment-only, blank, and punctuation-only lines from `added_lines` / `deleted_lines`.
4. Hash the normalized token stream with SHA-256 and store the first 8 bytes as a 16-character lowercase hex string.

### 6.3 OKF v0.3 Frontmatter Example and 4-Layer Staleness Check (`kb check`)

```yaml
---
type: Feature
title: Reward Point Expiration Conversion
description: Converts expiring reward points into fallback vouchers and notifies users via email at period end
tags: [loyalty, batch, notification]
status: stable
generated:
  by: kcli/1.0
  at: 2026-12-16T04:00:00Z
verified:
  - by: human:reviewer
    at: 2026-12-16T04:30:00Z
x-kcli-aliases: [points_expiry, reward_point, credit_expiry]
sources:
  - id: expire-fn
    resource: code://service/point_expiry.go#PointExpiryService.ExpireRewardPoints
    title: Expired reward-point conversion logic
    x-kcli-hash: "8f3a19c2e4019b11"
    x-kcli-commit: "7b3e91a"
  - id: mst-table
    resource: db://mst_campaigns#id,end_at,expire_days,fallback_voucher_id
    title: Campaign master definition (expiry & fallback voucher columns)
    x-kcli-hash: "41b0e92a00c812f4"
  - id: origin-ticket
    resource: ticket://PROJ-2100
    title: Initial implementation ticket
---
```

Four logical URI schemes are supported in `sources[].resource` (standard `https://...` URLs are also allowed per OKF and excluded from hash checks):

| URI Scheme | Target and Hash Check |
| --- | --- |
| `code://<path>#<SymbolQName>` | `norm_ast_hash` of the target symbol in `<path>` (omit `#Symbol` for whole-file hash) |
| `db://<table>#<col1,col2,...>` | Concatenated `norm_col_hash` of the specified columns (or all columns if `#` is omitted) |
| `doc://<path>#<heading-slug>` | `norm_sec_hash` of the matching heading section in product docs |
| `ticket://<ticket-id>` | Immutable history reference (verified for ticket existence only) |

**`kb check` Verification Layers:**
1. **OKF Conformance:** Validates YAML frontmatter parsing, required `type` key, and reserved file (`index.md`, `log.md`) conventions.
2. **Explicit Anchor Verification (HEAD + `downstream_branch`):**
   - Computes the current hash of each `sources[]` entry in the working tree (or `--ref`) and compares against `x-kcli-hash`.
   - On mismatch, looks up commits/tickets that modified the target since `x-kcli-commit` (or `verified_at` / `generated_at`) and pinpoints **the exact heading and line numbers citing `[^<source_id>]`** in the body.
   - If `downstream_branch` (e.g., `origin/develop`) is configured in `kcli.toml`, emits an early `[UPSTREAM-CHANGED in origin/develop]` warning when the target already diverged downstream even if `HEAD` still matches.
3. **3-Way Missing-Resource Diagnosis:**
   When a referenced file or symbol is absent from the current tree, inspects `commit_files` / `commit_symbols` and other branches to distinguish: (1) exists on another branch `<branch>`, (2) deleted/renamed in commit `<sha>` (`<ticket>`), or (3) never existed in history (likely typo, with similar-name suggestions).
4. **Unanchored Reference & Size Checks:**
   Flags clear backtick code/table references in the body that are missing from `sources[]` if modified since `generated_at`, and warns if the concept exceeds `max_okf_concept_chars` (default 9,000 chars).

---

## 7. Harness Integration Reference and Migration Guide

### 7.1 Agent Harness Integration Pattern (Recommended)

Because `kcli` is a flat, policy-free binary, configure the following in your agent harness (Claude Code, Antigravity, Cursor, Codex, etc.):

1. **System Instructions / Skill (Minimal Template):**
   ```markdown
   ## Codebase Investigation and Knowledge Upkeep Rules
   - Before running ad-hoc `grep` searches in an unfamiliar area, always run `kcli brief "<feature or term>"` once to get a vertical map (OKF knowledge, entrypoint/core code, DB schema, and key history).
   - Use `kcli inspect <target1> <target2>...` to batch deep dives, and use `kcli find` only when exhaustive search or aggregation is needed.
   - Actively record and update newly discovered specs, edge cases, and term mappings in OKF files under `knowledge/` (using `kcli kb write`, or editing the file and running `kcli kb anchor`).
   ```
2. **Optional Harness Hooks:**
   - **Read Hook:** Run `kcli kb check <path> --quiet-ok` when reading `knowledge/**/*.md` and inject any stdout warnings into context (non-blocking if `kcli` is unavailable).
   - **Post-Edit Hook:** Automatically run `kcli kb anchor <path> --refresh-hashes` after editing `knowledge/**/*.md` to keep anchor hashes and `index.md` synchronized.
   - **Permissions:** Auto-approve `knowledge/**` and `kcli kb *` for autonomous upkeep, or require confirmation on `knowledge/**` edits for human-in-the-loop review.

### 7.2 Migrating from Legacy Scripts

1. **Create `kcli.toml`:** Port your exclusion globs, stripped path prefixes, ticket regexes, release-note paths, and DB connection env var into `kcli.toml`.
2. **Bulk Migration (`kcli sync --migrate-legacy`):**
   - Legacy synonym files + glossary tables → `knowledge/glossary/*.md` (`type: Domain Term`, `x-kcli-aliases`).
   - Legacy feature notes (with last-verified date, search keywords, and reference branch headers) → `knowledge/features/*.md` (`type: Feature`, `verified`, `tags`), automatically resolving file/symbol/table references into anchored `sources[]` (`x-kcli-hash`) and generating `index.md`.
3. **Full Index Build & Verification:** Run `kcli sync --full`, verify that a single `kcli brief` returns expected notes, core functions, tables, and key tickets for real past tasks, and cut over from legacy scripts.
