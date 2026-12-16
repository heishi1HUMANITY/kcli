use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;

use kcli::code_intel::{resolve_file_at_ref, safe_resolve_worktree_path, sync_worktree_code};
use kcli::config::{sanitize_repo_rel_path, CompiledConfig, CompiledDocConfig};
use kcli::cooccur::{rebuild_pmi, MIN_CO_TICKET_COUNT};
use kcli::doc_ingest::{section_html, section_markdown, sync_docs};
use kcli::engine::ensure_index_fresh;
use kcli::git_ingest::sync_git_history;
use kcli::schema_ingest::{
    compute_norm_col_hash, compute_norm_schema_hash, parse_and_apply_sql_ddl_for_test,
    prepare_postgres_config_for_test, sync_schemas, validate_postgres_tls_connector_for_test,
    ColumnSpec, TableSpec, PG_COLUMNS_METADATA_SQL,
};
use kcli::store::tokenizer::encode_fts_term;
use kcli::store::Store;
use rusqlite::Connection;
use serde_json::Value;
use tempfile::TempDir;

fn kcli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_kcli")
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git executes");
    assert!(
        out.status.success(),
        "git {:?} failed: stdout={}, stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git_with_date(repo: &Path, args: &[&str], date_iso: &str) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .env("GIT_AUTHOR_DATE", date_iso)
        .env("GIT_COMMITTER_DATE", date_iso)
        .args(args)
        .output()
        .expect("git executes");
    assert!(
        out.status.success(),
        "git {:?} failed: stdout={}, stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_git_repo() -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    git(root, &["init", "-b", "main"]);
    git(root, &["config", "user.name", "kcli-test"]);
    git(root, &["config", "user.email", "kcli-test@example.com"]);
    dir
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(full, content).expect("write file");
}

#[test]
fn test_sql_ddl_multi_dialect_and_ddl_events_with_release_sql_docs() {
    let ddl_script = r#"
        -- Multi-dialect CREATE + ALTER + RENAME + DROP + COMMENT ON
        CREATE TABLE users (
            id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
            legacy VARCHAR(32) NULL,
            email VARCHAR(255) NOT NULL DEFAULT '' COMMENT 'raw mail'
        ) COMMENT='Core user accounts';

        ALTER TABLE users
            ADD COLUMN role_name VARCHAR(64) NOT NULL DEFAULT 'player',
            MODIFY COLUMN email TEXT NOT NULL,
            CHANGE COLUMN role_name user_role VARCHAR(128) NOT NULL DEFAULT 'guest',
            RENAME COLUMN user_role TO account_role,
            DROP COLUMN legacy;

        CREATE TABLE old_audit (
            id INT PRIMARY KEY
        );
        ALTER TABLE old_audit RENAME TO audit_log;

        CREATE TABLE temp_drop (id INT PRIMARY KEY);
        DROP TABLE IF EXISTS temp_drop;

        CREATE TABLE alpha (id INT PRIMARY KEY);
        CREATE TABLE beta (id INT PRIMARY KEY);
        RENAME TABLE alpha TO alpha_v2, beta TO beta_v2;

        COMMENT ON TABLE users IS 'Updated core user table';
        COMMENT ON COLUMN users.email IS 'Verified contact email';
    "#;

    let (tables, ops) = parse_and_apply_sql_ddl_for_test(ddl_script);
    let by_name: BTreeMap<String, TableSpec> = tables
        .into_iter()
        .map(|t| (t.table_name.to_ascii_lowercase(), t))
        .collect();

    assert!(by_name.contains_key("users"), "users table exists");
    assert!(
        by_name.contains_key("audit_log"),
        "renamed audit_log exists"
    );
    assert!(!by_name.contains_key("old_audit"), "old_audit was renamed");
    assert!(!by_name.contains_key("temp_drop"), "temp_drop was dropped");
    assert!(by_name.contains_key("alpha_v2"));
    assert!(by_name.contains_key("beta_v2"));
    assert!(!by_name.contains_key("alpha"));
    assert!(!by_name.contains_key("beta"));

    let users = &by_name["users"];
    assert_eq!(users.table_comment, "Updated core user table");
    let col_names: Vec<&str> = users
        .columns
        .iter()
        .map(|c| c.column_name.as_str())
        .collect();
    assert!(col_names.contains(&"id"));
    assert!(col_names.contains(&"email"));
    assert!(col_names.contains(&"account_role"));
    assert!(!col_names.contains(&"legacy"));
    assert!(!col_names.contains(&"role_name"));
    assert!(!col_names.contains(&"user_role"));

    let email_col = users
        .columns
        .iter()
        .find(|c| c.column_name == "email")
        .expect("email column");
    assert_eq!(email_col.column_comment, "Verified contact email");
    assert!(!email_col.is_nullable);

    let role_col = users
        .columns
        .iter()
        .find(|c| c.column_name == "account_role")
        .expect("account_role column");
    assert_eq!(role_col.default_val.as_deref(), Some("'guest'"));

    let op_set: BTreeSet<(String, String)> = ops
        .iter()
        .map(|(t, op)| (t.to_ascii_lowercase(), op.clone()))
        .collect();
    assert!(op_set.contains(&("users".to_string(), "CREATE".to_string())));
    assert!(op_set.contains(&("users".to_string(), "ALTER".to_string())));
    assert!(op_set.contains(&("temp_drop".to_string(), "DROP".to_string())));
    assert!(op_set.contains(&("audit_log".to_string(), "RENAME".to_string())));

    // Now test git commit metadata linkage (ticket_id, commit_sha, event_date) + is_sql_doc release SQL
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "ddl-events-test"

[history]
ticket_patterns = ['TICKET-\d+']
release_notes_glob = "release/**/*.sql"

[[schemas]]
driver = "mysql"
migrations_dir = "db/migrations"
"#,
    );
    git_with_date(root, &["add", "kcli.toml"], "2026-01-01T10:00:00+09:00");
    git_with_date(
        root,
        &["commit", "-m", "TICKET-100: config"],
        "2026-01-01T10:00:00+09:00",
    );

    write_file(
        root,
        "db/migrations/001_orders.sql",
        "CREATE TABLE orders (id BIGINT PRIMARY KEY, total_amount INT NOT NULL);\n",
    );
    git_with_date(
        root,
        &["add", "db/migrations/001_orders.sql"],
        "2026-01-02T12:00:00+09:00",
    );
    let c1_sha = {
        git_with_date(
            root,
            &["commit", "-m", "TICKET-101: create orders table"],
            "2026-01-02T12:00:00+09:00",
        );
        git(root, &["rev-parse", "HEAD"])
    };

    write_file(
        root,
        "db/migrations/002_alter_orders.sql",
        "ALTER TABLE orders ADD COLUMN status VARCHAR(32) NOT NULL DEFAULT 'open';\n",
    );
    git_with_date(
        root,
        &["add", "db/migrations/002_alter_orders.sql"],
        "2026-01-03T15:30:00+09:00",
    );
    git_with_date(
        root,
        &["commit", "-m", "TICKET-102: add status to orders"],
        "2026-01-03T15:30:00+09:00",
    );

    // Release SQL doc matched by release_notes_glob (`is_sql_doc = 1`)
    write_file(
        root,
        "release/2026_01_master_patch.sql",
        "CREATE TABLE gacha_release_master (id INT PRIMARY KEY, label VARCHAR(64));\nALTER TABLE orders ADD COLUMN notes TEXT;\n",
    );
    git_with_date(
        root,
        &["add", "release/2026_01_master_patch.sql"],
        "2026-01-04T09:00:00+09:00",
    );
    let c3_sha = {
        git_with_date(
            root,
            &["commit", "-m", "TICKET-103: release master sql patch"],
            "2026-01-04T09:00:00+09:00",
        );
        git(root, &["rev-parse", "HEAD"])
    };

    let cfg = CompiledConfig::load_from_dir(root).expect("load config");
    let store = Store::open_rw(&cfg.index_path()).expect("open rw store");
    sync_git_history(&cfg, &store).expect("git sync");
    let schema_stats = sync_schemas(&cfg, &store, true).expect("schema sync");
    assert!(
        schema_stats.db_status.starts_with("ddl_fallback"),
        "expected ddl_fallback status, got {}",
        schema_stats.db_status
    );
    assert!(schema_stats.ddl_events_indexed >= 4);

    let mut stmt = store
        .conn()
        .prepare(
            "SELECT table_name, op_kind, source_path, ticket_id, commit_sha, event_date
             FROM ddl_events",
        )
        .expect("prepare ddl_events");
    type DdlEventRow = (
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<DdlEventRow> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .expect("query")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect");

    let orders_create = rows
        .iter()
        .find(|r| {
            r.0.eq_ignore_ascii_case("orders")
                && r.1 == "CREATE"
                && r.2 == "db/migrations/001_orders.sql"
        })
        .expect("orders create event");
    assert_eq!(orders_create.3.as_deref(), Some("TICKET-101"));
    assert_eq!(orders_create.4.as_deref(), Some(c1_sha.as_str()));
    assert!(orders_create
        .5
        .as_deref()
        .unwrap_or("")
        .starts_with("2026-01-02"));

    let release_event = rows
        .iter()
        .find(|r| {
            r.0.eq_ignore_ascii_case("gacha_release_master")
                && r.1 == "CREATE"
                && r.2 == "release/2026_01_master_patch.sql"
        })
        .expect("release sql doc event");
    assert_eq!(release_event.3.as_deref(), Some("TICKET-103"));
    assert_eq!(release_event.4.as_deref(), Some(c3_sha.as_str()));
}

#[test]
fn test_schema_sync_live_sqlite_migration_only_roles_refs_hashes_and_fts() {
    let dir = init_git_repo();
    let root = dir.path();

    // Create a live SQLite DB file externally (we must NEVER mutate it)
    let live_db_dir = tempfile::tempdir().expect("db tempdir");
    let live_db_path = live_db_dir.path().join("live_game.sqlite");
    {
        let live_conn = Connection::open(&live_db_path).expect("create live sqlite db");
        live_conn
            .execute_batch(
                "
                CREATE TABLE gacha_banners (
                    id INTEGER PRIMARY KEY,
                    title TEXT NOT NULL
                );
                CREATE TABLE users (
                    id INTEGER PRIMARY KEY,
                    username TEXT NOT NULL
                );
                ",
            )
            .expect("seed live sqlite");
    }

    let env_var = "KCLI_TEST_SQLITE_LIVE_DSN_2B";
    std::env::set_var(env_var, &live_db_path);

    write_file(
        root,
        "kcli.toml",
        &format!(
            r#"
[project]
name = "live-sqlite-test"

[paths]
exclude = ["vendor/**", "secrets/**"]

[roles.data]
master = ["gacha_*"]
state = ["users", "pity_*"]

[history]
ticket_patterns = ['TICKET-\d+']

[[schemas]]
driver = "sqlite"
dsn_env = "{env_var}"
migrations_dir = "db/migrations"
"#
        ),
    );

    write_file(
        root,
        "db/migrations/001_schema.sql",
        "
        CREATE TABLE gacha_banners (
            id BIGINT PRIMARY KEY,
            title VARCHAR(128) NOT NULL
        );
        CREATE TABLE users (
            id BIGINT PRIMARY KEY,
            username VARCHAR(64) NOT NULL
        );
        -- Unapplied migration alteration on live table + completely missing table
        ALTER TABLE users ADD COLUMN status_code INT NOT NULL DEFAULT 1;
        CREATE TABLE pity_counters (
            user_id BIGINT PRIMARY KEY,
            ceiling_count INT NOT NULL DEFAULT 0
        );
        ",
    );

    // Code files referencing gacha_banners & pity_counters; vendor/secrets/sql must NOT be counted
    write_file(
        root,
        "src/gacha_service.rs",
        r#"
pub fn roll() {
    let _q = "SELECT * FROM gacha_banners JOIN pity_counters ON 1=1";
}
"#,
    );
    write_file(
        root,
        "src/pity_worker.rs",
        r#"
pub fn reset() {
    let _t = "UPDATE pity_counters SET ceiling_count = 0";
}
"#,
    );
    write_file(
        root,
        "vendor/generated_gacha.rs",
        r#"pub const Q: &str = "SELECT * FROM gacha_banners"; "#,
    );
    write_file(
        root,
        "secrets/creds.rs",
        r#"pub const Q: &str = "SELECT * FROM gacha_banners"; "#,
    );

    git(root, &["add", "."]);
    git(root, &["commit", "-m", "TICKET-200: live schema fixture"]);

    let cfg = CompiledConfig::load_from_dir(root).expect("load config");
    let store = Store::open_rw(&cfg.index_path()).expect("open store");
    sync_git_history(&cfg, &store).expect("git sync");
    sync_worktree_code(&cfg, &store).expect("code sync");
    let stats = sync_schemas(&cfg, &store, true).expect("schema sync");

    assert_eq!(stats.db_status, "live");
    assert_eq!(stats.tables_indexed, 3);
    assert!(
        stats.migration_only_tables >= 2,
        "expected both unapplied-alter users and unapplied pity_counters as migration_only, got {:?}",
        stats
    );

    let mut tbl_stmt = store
        .conn()
        .prepare("SELECT table_name, role_label, source_state, ref_file_count FROM db_tables")
        .expect("prepare db_tables");
    let tbl_map: BTreeMap<String, (String, String, i64)> = tbl_stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ),
            ))
        })
        .expect("query")
        .collect::<Result<Vec<(String, (String, String, i64))>, _>>()
        .expect("collect")
        .into_iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v))
        .collect();

    assert_eq!(tbl_map["gacha_banners"].0, "master");
    assert_eq!(tbl_map["gacha_banners"].1, "live");
    // Only src/gacha_service.rs references gacha_banners; .sql, vendor/**, and secrets/** are excluded!
    assert_eq!(tbl_map["gacha_banners"].2, 1);

    assert_eq!(tbl_map["users"].0, "state");
    assert_eq!(tbl_map["users"].1, "migration_only");
    let users_has_status_col: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM db_columns WHERE LOWER(table_name)='users' AND column_name='status_code'",
            [],
            |r| r.get(0),
        )
        .expect("users status_code");
    assert_eq!(
        users_has_status_col, 1,
        "unapplied ADD COLUMN merged into users"
    );

    assert_eq!(tbl_map["pity_counters"].0, "state");
    assert_eq!(tbl_map["pity_counters"].1, "migration_only");
    assert_eq!(tbl_map["pity_counters"].2, 2);

    // Check norm_col_hash and norm_schema_hash whitespace & case independence
    let c1 = ColumnSpec {
        ordinal_pos: 1,
        column_name: "Ceiling_Count".to_string(),
        column_type: "bigint(20)   \tunsigned".to_string(),
        is_nullable: false,
        key_kind: "PRI".to_string(),
        default_val: Some("0".to_string()),
        column_comment: "first comment".to_string(),
    };
    let c2 = ColumnSpec {
        ordinal_pos: 2,
        column_name: "ceiling_count".to_string(),
        column_type: "BIGINT(20) UNSIGNED".to_string(),
        is_nullable: false,
        key_kind: "PRI".to_string(),
        default_val: Some("0".to_string()),
        column_comment: "changed comment".to_string(),
    };
    assert_eq!(compute_norm_col_hash(&c1), compute_norm_col_hash(&c2));
    let t1 = TableSpec {
        table_name: "Pity_Counters".to_string(),
        table_comment: "a".to_string(),
        columns: vec![c1],
    };
    let t2 = TableSpec {
        table_name: "pity_counters".to_string(),
        table_comment: "b".to_string(),
        columns: vec![c2],
    };
    assert_eq!(compute_norm_schema_hash(&t1), compute_norm_schema_hash(&t2));

    // Check FTS5 entries for db_table & db_col
    let q_pity = encode_fts_term("pity").expect("fts term");
    let table_hits: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM fts_all WHERE entity_kind = 'db_table' AND fts_all MATCH ?1",
            [&q_pity],
            |r| r.get(0),
        )
        .expect("fts table match");
    assert!(table_hits >= 1);

    let q_ceil = encode_fts_term("ceiling").expect("fts col term");
    let col_hits: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM fts_all WHERE entity_kind = 'db_col' AND fts_all MATCH ?1",
            [&q_ceil],
            |r| r.get(0),
        )
        .expect("fts col match");
    assert!(col_hits >= 1);

    std::env::remove_var(env_var);
}

#[test]
fn test_schema_sync_offline_mysql_postgres_fallback_exits_zero_with_warnings() {
    let dir = init_git_repo();
    let root = dir.path();

    let mysql_env = "KCLI_TEST_MYSQL_OFFLINE_2B";
    let pg_env = "KCLI_TEST_PG_OFFLINE_2B";
    // Port 1 returns immediate ECONNREFUSED on loopback -> fast non-blocking fallback
    std::env::set_var(mysql_env, "mysql://root:pw@127.0.0.1:1/testdb");
    std::env::set_var(pg_env, "postgres://postgres:pw@127.0.0.1:1/testdb");

    write_file(
        root,
        "kcli.toml",
        &format!(
            r#"
[project]
name = "offline-db-fallback"

[history]
ticket_patterns = ['TICKET-\d+']

[[schemas]]
driver = "mysql"
dsn_env = "{mysql_env}"
migrations_dir = "db/mysql"

[[schemas]]
driver = "postgres"
dsn_env = "{pg_env}"
migrations_dir = "db/pg"

[[schemas]]
driver = "mysql"
dsn_env = "KCLI_UNSET_ENV_2B"
"#
        ),
    );
    write_file(
        root,
        "db/mysql/001.sql",
        "CREATE TABLE mysql_items (id INT PRIMARY KEY, name VARCHAR(64));\n",
    );
    write_file(
        root,
        "db/pg/001.sql",
        "CREATE TABLE pg_events (id BIGSERIAL PRIMARY KEY, payload TEXT);\n",
    );
    git(root, &["add", "."]);
    git(
        root,
        &["commit", "-m", "TICKET-300: offline schema fallback"],
    );

    let out = Command::new(kcli_bin())
        .current_dir(root)
        .env(mysql_env, "mysql://root:pw@127.0.0.1:1/testdb")
        .env(pg_env, "postgres://postgres:pw@127.0.0.1:1/testdb")
        .args(["sync", "--json"])
        .output()
        .expect("run kcli sync --json");

    std::env::remove_var(mysql_env);
    std::env::remove_var(pg_env);

    assert_eq!(
        out.status.code(),
        Some(0),
        "offline live DB should still exit 0: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).expect("valid JSON SyncReportDto");
    assert!(
        report["db_status"]
            .as_str()
            .unwrap_or("")
            .starts_with("ddl_fallback"),
        "expected ddl_fallback status, got {:?}",
        report["db_status"]
    );
    assert_eq!(report["db_tables"], 2);
    let warnings = report["warnings"].as_array().expect("warnings array");
    assert!(
        warnings.len() >= 3,
        "expected mysql, postgres, and unset env fallback warnings, got {:?}",
        warnings
    );

    let cfg = CompiledConfig::load_from_dir(root).expect("load cfg");
    let store = Store::open_ro(&cfg.index_path()).expect("open ro");
    let states: Vec<String> = store
        .conn()
        .prepare("SELECT DISTINCT source_state FROM db_tables")
        .expect("prep")
        .query_map([], |r| r.get(0))
        .expect("query")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect");
    assert_eq!(states, vec!["ddl_fallback".to_string()]);
}

#[test]
fn test_doc_ingest_html_and_markdown_sections_exclude_and_cjk_english_fts() {
    // 1. Unit check section_markdown: fenced `#` ignored, duplicate heading dedup, breadcrumbs, norm_sec_hash
    let md_cfg = CompiledDocConfig {
        name: "guide".to_string(),
        glob: globset::GlobSet::empty(),
        split_headings: vec!["h2".to_string(), "h3".to_string(), "h4".to_string()],
    };

    let md = "\
# Overview
Intro sentence.

## Billing Rules
Pity ceiling counter starts here.
```bash
# Not a heading inside fenced code block!
## Also not a heading
echo ok
```

### Exchange Cap
Cap is 200 draws.

## Billing Rules
Duplicate heading section still gets unique section_id.
";
    let md_sections = section_markdown(&md_cfg, "docs/guide.md", md);
    let paths: Vec<&str> = md_sections
        .iter()
        .map(|s| s.heading_path.as_str())
        .collect();
    assert!(!paths
        .iter()
        .any(|p| p.contains("Also not a heading") || p.contains("Not a heading")));
    assert!(paths.contains(&"Billing Rules"));
    assert!(paths.contains(&"Billing Rules > Exchange Cap"));

    let unique_ids: BTreeSet<&str> = md_sections.iter().map(|s| s.section_id.as_str()).collect();
    assert_eq!(
        unique_ids.len(),
        md_sections.len(),
        "duplicate headings must produce distinct section_ids"
    );
    for s in &md_sections {
        assert!(s.start_line <= s.end_line);
        assert_eq!(s.norm_sec_hash.len(), 16);
    }

    // 2. Unit check section_html: h2/h3/h4 breadcrumbs, script/style ignored
    let html = r#"<!doctype html>
<html>
<head>
  <title>Help Center</title>
  <style>.hidden { display: none; }</style>
  <script>console.log("SECRET_SCRIPT_TOKEN_DO_NOT_INDEX");</script>
</head>
<body>
  <h1>Manual</h1>
  <h2>Pity System</h2>
  <p>Players collect points.</p>
  <h3>Ceiling Exchange</h3>
  <p>Redeem at 200 points.</p>
  <h4>Edge Case</h4>
  <p>Expired points roll over.</p>
  <script>var ignored = "ANOTHER_IGNORED_JS_TOKEN";</script>
</body>
</html>
"#;
    let html_sections = section_html(&md_cfg, "docs/manual.html", html);
    let html_paths: Vec<&str> = html_sections
        .iter()
        .map(|s| s.heading_path.as_str())
        .collect();
    assert!(html_paths.contains(&"Pity System"));
    assert!(html_paths.contains(&"Pity System > Ceiling Exchange"));
    assert!(html_paths.contains(&"Pity System > Ceiling Exchange > Edge Case"));
    let joined_bodies: String = html_sections
        .iter()
        .map(|s| s.body_text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!joined_bodies.contains("SECRET_SCRIPT_TOKEN_DO_NOT_INDEX"));
    assert!(!joined_bodies.contains("ANOTHER_IGNORED_JS_TOKEN"));
    assert!(!joined_bodies.contains("display: none"));
    assert!(joined_bodies.contains("Redeem at 200 points."));

    // 3. Full sync_docs with [paths].exclude isolation + Japanese/English FTS5 match
    let dir = init_git_repo();
    let root = dir.path();
    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "doc-sync-test"

[paths]
exclude = ["vendor/**", "docs/private/**"]

[[docs]]
name = "spec"
glob = "**/*.md"

[[docs]]
name = "webhelp"
glob = "docs/**/*.html"
"#,
    );
    write_file(
        root,
        "docs/design.md",
        "## ガチャ天井仕様\n天井交換ガードは200連で発動します。\n",
    );
    write_file(
        root,
        "docs/manual.html",
        "<html><body><h2>Ceiling Flow</h2><p>Supports English ceiling fallback lookup.</p></body></html>\n",
    );
    write_file(
        root,
        "vendor/excluded.md",
        "## Secret Vendor Section\nVENDOR_EXCLUDED_TERM must never be indexed.\n",
    );
    write_file(
        root,
        "docs/private/secret.md",
        "## Secret Private Section\nPRIVATE_EXCLUDED_TERM must never be indexed.\n",
    );
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "initial docs"]);

    let cfg = CompiledConfig::load_from_dir(root).expect("load cfg");
    let store = Store::open_rw(&cfg.index_path()).expect("open store");
    let stats = sync_docs(&cfg, &store).expect("sync_docs");
    assert_eq!(stats.files_scanned, 2);
    assert!(stats.sections_indexed >= 2);

    let indexed_paths: Vec<String> = store
        .conn()
        .prepare("SELECT file_path FROM doc_sections")
        .expect("prep")
        .query_map([], |r| r.get(0))
        .expect("q")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect");
    assert!(indexed_paths.iter().any(|p| p == "docs/design.md"));
    assert!(indexed_paths.iter().any(|p| p == "docs/manual.html"));
    assert!(!indexed_paths.iter().any(|p| p.contains("vendor/")));
    assert!(!indexed_paths.iter().any(|p| p.contains("docs/private/")));

    // Japanese FTS5 search
    let q_ja = encode_fts_term("天井").expect("ja fts term");
    let ja_hits: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM fts_all WHERE entity_kind = 'doc' AND fts_all MATCH ?1",
            [&q_ja],
            |r| r.get(0),
        )
        .expect("ja doc fts");
    assert!(ja_hits >= 1, "Japanese doc FTS query should hit");

    // English FTS5 search
    let q_en = encode_fts_term("ceiling").expect("en fts term");
    let en_hits: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM fts_all WHERE entity_kind = 'doc' AND fts_all MATCH ?1",
            [&q_en],
            |r| r.get(0),
        )
        .expect("en doc fts");
    assert!(en_hits >= 1, "English doc FTS query should hit");
}

#[test]
fn test_cooccur_pmi_cjk_to_identifier_and_min_count_filtering() {
    assert_eq!(MIN_CO_TICKET_COUNT, 3);

    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "pmi-test"

[history]
ticket_patterns = ['T-\d+']
"#,
    );
    git(root, &["add", "kcli.toml"]);
    git(root, &["commit", "-m", "init config"]);

    // Seed 30 tickets:
    // - T-01..=T-04 (4 tickets): CJK "天井" co-occurs with `pity_exchange` symbol & file stem
    // - T-05..=T-06 (2 tickets): noise term "レア" with `rare_noise` (< MIN_CO_TICKET_COUNT = 3)
    // - T-07..=T-30 (24 tickets): unrelated audio/render tickets so background count N=30 gives log2(30/4) = 2.91 >= 2.5
    write_file(
        root,
        "src/pity_exchange.rs",
        "pub fn calculate_pity(draws: i32) -> i32 { draws }\n",
    );
    write_file(
        root,
        "src/rare_noise.rs",
        "pub fn handle_rare(v: i32) -> i32 { v }\n",
    );
    write_file(
        root,
        "src/audio_mixer.rs",
        "pub fn mix_track(v: i32) -> i32 { v }\n",
    );

    for i in 1..=4 {
        write_file(
            root,
            "src/pity_exchange.rs",
            &format!("pub fn calculate_pity(draws: i32) -> i32 {{ draws + {i} }}\n"),
        );
        git(root, &["add", "src/pity_exchange.rs"]);
        git(
            root,
            &[
                "commit",
                "-m",
                &format!("T-{i:02}: 天井 交換ポイントを調整"),
            ],
        );
    }

    for i in 5..=6 {
        write_file(
            root,
            "src/rare_noise.rs",
            &format!("pub fn handle_rare(v: i32) -> i32 {{ v + {i} }}\n"),
        );
        git(root, &["add", "src/rare_noise.rs"]);
        git(
            root,
            &["commit", "-m", &format!("T-{i:02}: レア補助ロジック調整")],
        );
    }

    for i in 7..=30 {
        write_file(
            root,
            "src/audio_mixer.rs",
            &format!("pub fn mix_track(v: i32) -> i32 {{ v + {i} }}\n"),
        );
        git(root, &["add", "src/audio_mixer.rs"]);
        git(
            root,
            &["commit", "-m", &format!("T-{i:02}: audio mixer gain tweak")],
        );
    }

    let cfg = CompiledConfig::load_from_dir(root).expect("load cfg");
    let store = Store::open_rw(&cfg.index_path()).expect("open rw");
    sync_git_history(&cfg, &store).expect("git sync");
    sync_worktree_code(&cfg, &store).expect("code sync");
    let stats = rebuild_pmi(&cfg, &store).expect("rebuild pmi");

    assert!(stats.tickets_analyzed >= 28);
    assert!(stats.pairs_indexed >= 1);

    let mut stmt = store
        .conn()
        .prepare(
            "SELECT ident_token, co_ticket_count, pmi_score
             FROM term_identifier_pmi
             WHERE nl_term = '天井'",
        )
        .expect("prepare");
    let pity_rows: Vec<(String, i64, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .expect("query")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect");

    let pity_hit = pity_rows
        .iter()
        .find(|(tok, _, _)| tok == "pity")
        .expect("PMI pair ('天井', 'pity') must exist");
    assert!(pity_hit.1 >= 3);
    assert!(
        pity_hit.2 >= 2.5,
        "expected PMI('天井', 'pity') >= 2.5, got {}",
        pity_hit.2
    );

    let exchange_hit = pity_rows
        .iter()
        .find(|(tok, _, _)| tok == "exchange")
        .expect("PMI pair ('天井', 'exchange') must exist");
    assert!(exchange_hit.1 >= 3);
    assert!(exchange_hit.2 >= 2.5);

    // Ensure noise pairs with < 3 co-occurrences are dropped
    let under_min: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM term_identifier_pmi WHERE co_ticket_count < 3 OR ident_token = 'rare'",
            [],
            |r| r.get(0),
        )
        .expect("count under min");
    assert_eq!(under_min, 0);
}

#[test]
fn test_cli_sync_incremental_full_status_freshness_and_pathspec_hardening() {
    // 1. Verify Slice 2 minor review hardening helpers
    assert_eq!(sanitize_repo_rel_path("/etc/passwd"), None);
    assert_eq!(
        sanitize_repo_rel_path("./src/lib.rs"),
        Some("src/lib.rs".to_string())
    );

    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "cli-sync-e2e"

[history]
ticket_patterns = ['KCLI-\d+']

[[schemas]]
driver = "mysql"
migrations_dir = "db/migrations"

[[docs]]
name = "docs"
glob = "docs/**/*.md"
"#,
    );
    write_file(
        root,
        "src/main.rs",
        "pub fn main() { let _ = \"hello\"; }\n",
    );
    // Filename containing square brackets (`[id].tsx`) must work via `--literal-pathspecs`
    write_file(
        root,
        "src/routes/[id].tsx",
        "export function RoutePage() { return 42; }\n",
    );
    write_file(
        root,
        "db/migrations/001.sql",
        "CREATE TABLE sessions (id INT PRIMARY KEY);\n",
    );
    write_file(root, "docs/arch.md", "## Engine\nIncremental sync rules.\n");

    git(root, &["add", "."]);
    git(root, &["commit", "-m", "KCLI-10: initial repo"]);

    let cfg = CompiledConfig::load_from_dir(root).expect("load cfg");
    assert_eq!(
        safe_resolve_worktree_path(&cfg, ".git/config"),
        None,
        ".git path must be rejected by safe_resolve_worktree_path"
    );

    // 2. First `kcli sync --json`
    let sync1 = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync", "--json"])
        .output()
        .expect("run kcli sync --json");
    assert_eq!(sync1.status.code(), Some(0));
    let r1: Value = serde_json::from_slice(&sync1.stdout).expect("sync1 json");
    assert_eq!(r1["mode"], "incremental");
    assert_eq!(r1["skipped"], false);
    assert_eq!(r1["db_tables"], 1);
    assert!(r1["doc_sections"].as_u64().unwrap_or(0) >= 1);

    // Verify `[id].tsx` is resolved cleanly at HEAD and indexed in worktree files
    {
        let ro = Store::open_ro(&cfg.index_path()).expect("open ro");
        let resolved = resolve_file_at_ref(&cfg, &ro, "src/routes/[id].tsx", Some("HEAD"))
            .expect("resolve bracketed tsx at HEAD");
        assert!(
            resolved.is_some(),
            "src/routes/[id].tsx should resolve at HEAD"
        );
        let count_tsx: i64 = ro
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM worktree_stat_cache WHERE file_path = 'src/routes/[id].tsx'",
                [],
                |r| r.get(0),
            )
            .expect("count tsx");
        assert_eq!(count_tsx, 1);
    }

    // 3. Immediate freshness check & second `kcli sync --json` must skip cleanly
    {
        let rw = Store::open_rw(&cfg.index_path()).expect("open rw");
        rw.set_meta("last_sync_ms", "999999")
            .expect("plant skip sentinel");
    }
    let sync_in_progress = ensure_index_fresh(&cfg).expect("ensure_index_fresh");
    assert!(!sync_in_progress, "no external lock should be held");
    {
        let ro = Store::open_ro(&cfg.index_path()).expect("open ro");
        assert_eq!(
            ro.get_meta("last_sync_ms")
                .expect("read sentinel")
                .as_deref(),
            Some("999999"),
            "unchanged repo must fast-path skip without updating last_sync_ms"
        );
    }

    let sync2 = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync", "--json"])
        .output()
        .expect("run kcli sync --json #2");
    assert_eq!(sync2.status.code(), Some(0));
    let r2: Value = serde_json::from_slice(&sync2.stdout).expect("sync2 json");
    assert_eq!(r2["skipped"], true);

    // 4. Modify a doc file (HEAD unchanged) -> `ensure_index_fresh` detects doc change & refreshes
    write_file(
        root,
        "docs/arch.md",
        "## Engine\nIncremental sync rules.\n## Cache\nWAL snapshot fallback.\n",
    );
    assert!(
        !ensure_index_fresh(&cfg).expect("freshness after doc edit"),
        "expected synchronous refresh completion"
    );
    {
        let ro = Store::open_ro(&cfg.index_path()).expect("open ro");
        let doc_cnt: i64 = ro
            .conn()
            .query_row("SELECT COUNT(*) FROM doc_sections", [], |r| r.get(0))
            .expect("count doc_sections");
        assert!(
            doc_cnt >= 2,
            "doc edit should add Cache section, got {doc_cnt}"
        );
    }

    // 5. Modify a migration SQL file (HEAD unchanged) -> `ensure_index_fresh` refreshes schemas
    write_file(
        root,
        "db/migrations/002.sql",
        "CREATE TABLE banners (id INT PRIMARY KEY);\n",
    );
    assert!(
        !ensure_index_fresh(&cfg).expect("freshness after sql edit"),
        "expected synchronous refresh completion"
    );
    {
        let ro = Store::open_ro(&cfg.index_path()).expect("open ro");
        let tbl_cnt: i64 = ro
            .conn()
            .query_row("SELECT COUNT(*) FROM db_tables", [], |r| r.get(0))
            .expect("count db_tables");
        assert_eq!(tbl_cnt, 2, "migration edit should index banners table");
    }

    // 6. New git commit -> `ensure_index_fresh` detects HEAD change & refreshes git + code
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "KCLI-11: second commit"]);
    assert!(
        !ensure_index_fresh(&cfg).expect("freshness after git commit"),
        "expected synchronous refresh completion"
    );
    {
        let ro = Store::open_ro(&cfg.index_path()).expect("open ro");
        let commit_cnt: i64 = ro
            .conn()
            .query_row("SELECT COUNT(*) FROM commits", [], |r| r.get(0))
            .expect("count commits");
        assert_eq!(commit_cnt, 2, "new commit should be ingested");
    }

    // 7. `kcli sync --status --json` reflects updated counts
    let status_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync", "--status", "--json"])
        .output()
        .expect("kcli sync --status --json");
    assert_eq!(status_out.status.code(), Some(0));
    let status_json: Value = serde_json::from_slice(&status_out.stdout).expect("status json");
    assert_eq!(status_json["commits"], 2);
    assert_eq!(status_json["tickets"], 2);
    assert_eq!(status_json["db_tables"], 2);
    assert!(status_json["doc_sections"].as_u64().unwrap_or(0) >= 2);

    // 8. Plant an extra table in existing index DB, then `kcli sync --full --json` discards & rebuilds cleanly
    {
        let rw = Store::open_rw(&cfg.index_path()).expect("open rw");
        rw.conn()
            .execute_batch("CREATE TABLE stale_garbage (x INT);")
            .expect("plant stale marker");
    }
    let full_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync", "--full", "--json"])
        .output()
        .expect("kcli sync --full --json");
    assert_eq!(full_out.status.code(), Some(0));
    let full_json: Value = serde_json::from_slice(&full_out.stdout).expect("full json");
    assert_eq!(full_json["mode"], "full");
    assert_eq!(full_json["skipped"], false);
    assert_eq!(full_json["db_tables"], 2);

    let ro_after = Store::open_ro(&cfg.index_path()).expect("open ro after full");
    let stale_exists: i64 = ro_after
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'stale_garbage'",
            [],
            |r| r.get(0),
        )
        .expect("check stale marker gone");
    assert_eq!(
        stale_exists, 0,
        "--full must discard old index SQLite DB and rebuild"
    );
}

#[test]
fn test_audit_live_sqlite_preserved_across_commits_and_multi_schema_fallback() {
    // Blocker #1 regression: live DB tables + db_status stay intact across git/code edits in ensure_index_fresh
    let dir = init_git_repo();
    let root = dir.path();

    let live_db_dir = tempfile::tempdir().expect("db tempdir");
    let live_db_path = live_db_dir.path().join("live_preserve.sqlite");
    {
        let live_conn = Connection::open(&live_db_path).expect("create live sqlite");
        live_conn
            .execute_batch(
                "
                CREATE TABLE live_only_events (
                    id INTEGER PRIMARY KEY,
                    payload TEXT NOT NULL
                );
                CREATE TABLE users (
                    id INTEGER PRIMARY KEY,
                    username TEXT NOT NULL
                );
                ",
            )
            .expect("seed live sqlite");
    }

    let env_var = "KCLI_TEST_SQLITE_PRESERVE_REG";
    std::env::set_var(env_var, &live_db_path);

    write_file(
        root,
        "kcli.toml",
        &format!(
            r#"
[project]
name = "live-preserve-regression"

[history]
ticket_patterns = ['REG-\d+']

[[schemas]]
driver = "sqlite"
dsn_env = "{env_var}"
migrations_dir = "db/live_mig"
"#
        ),
    );
    write_file(
        root,
        "db/live_mig/001.sql",
        "CREATE TABLE users (id BIGINT PRIMARY KEY, username VARCHAR(64) NOT NULL);\n",
    );
    write_file(root, "src/app.rs", "pub fn boot() {}\n");
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "REG-1: initial live sync"]);

    let cfg = CompiledConfig::load_from_dir(root).expect("load cfg");
    let sync_out = Command::new(kcli_bin())
        .current_dir(root)
        .env(env_var, &live_db_path)
        .args(["sync", "--json"])
        .output()
        .expect("kcli sync");
    assert_eq!(sync_out.status.code(), Some(0));

    // Edit code file (adding a reference to live_only_events) and make a new Git commit WITHOUT touching migrations
    write_file(
        root,
        "src/app.rs",
        "pub fn boot() { let _ = \"SELECT * FROM live_only_events\"; }\n",
    );
    git(root, &["add", "src/app.rs"]);
    git(root, &["commit", "-m", "REG-2: reference live_only_events"]);

    assert!(
        !ensure_index_fresh(&cfg).expect("ensure_index_fresh after commit"),
        "expected synchronous refresh completion"
    );
    {
        let ro = Store::open_ro(&cfg.index_path()).expect("open ro");
        let db_status = ro
            .get_meta("db_status")
            .expect("db_status")
            .unwrap_or_default();
        assert_eq!(
            db_status, "live",
            "db_status must stay live across non-schema git commits"
        );
        let (state, ref_cnt): (String, i64) = ro
            .conn()
            .query_row(
                "SELECT source_state, ref_file_count FROM db_tables WHERE table_name = 'live_only_events'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("live_only_events must remain indexed");
        assert_eq!(state, "live");
        assert_eq!(
            ref_cnt, 1,
            "ref_file_count must update cleanly after code edit"
        );
    }

    // Major #4 regression: second offline / ddl_only schema entry must NOT have its tables marked migration_only
    let offline_env = "KCLI_TEST_PG_MIXED_OFFLINE_REG";
    std::env::set_var(offline_env, "postgres://postgres:pw@127.0.0.1:1/testdb");
    write_file(
        root,
        "kcli.toml",
        &format!(
            r#"
[project]
name = "multi-schema-regression"

[history]
ticket_patterns = ['REG-\d+']

[[schemas]]
driver = "sqlite"
dsn_env = "{env_var}"
migrations_dir = "db/live_mig"

[[schemas]]
driver = "postgres"
dsn_env = "{offline_env}"
migrations_dir = "db/offline_mig"

[[schemas]]
driver = "ddl_only"
migrations_dir = "db/ddl_only_mig"
"#
        ),
    );
    write_file(
        root,
        "db/live_mig/002_pending.sql",
        "CREATE TABLE live_pending_tbl (id INT PRIMARY KEY);\n",
    );
    write_file(
        root,
        "db/offline_mig/001.sql",
        "CREATE TABLE offline_pg_tbl (id INT PRIMARY KEY);\n",
    );
    write_file(
        root,
        "db/ddl_only_mig/001.sql",
        "CREATE TABLE ddl_only_tbl (id INT PRIMARY KEY);\n",
    );
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "REG-3: multi-schema mix"]);

    let cfg2 = CompiledConfig::load_from_dir(root).expect("load cfg2");
    let store2 = Store::open_rw(&cfg2.index_path()).expect("open rw");
    sync_git_history(&cfg2, &store2).expect("git sync");
    sync_worktree_code(&cfg2, &store2).expect("code sync");
    let stats2 = sync_schemas(&cfg2, &store2, true).expect("multi schema sync");
    assert!(stats2.db_status.starts_with("partial_live"));

    let states: BTreeMap<String, String> = store2
        .conn()
        .prepare("SELECT table_name, source_state FROM db_tables")
        .expect("prep")
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .expect("query")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect")
        .into_iter()
        .collect();

    assert_eq!(states["live_only_events"], "live");
    assert_eq!(states["live_pending_tbl"], "migration_only");
    assert_eq!(states["offline_pg_tbl"], "ddl_fallback");
    assert_eq!(states["ddl_only_tbl"], "ddl_fallback");

    std::env::remove_var(env_var);
    std::env::remove_var(offline_env);
}

#[test]
fn test_audit_ddl_edge_cases_unique_if_exists_char_varying_and_doc_fences() {
    // Majors #1, #2, #3 + Minors #4, #6 regressions
    let ddl = r#"
        CREATE TABLE edge_tbl (
            unique_id VARCHAR(32) NOT NULL DEFAULT 'abc\\',
            label CHARACTER VARYING(255) NOT NULL,
            code CHARACTER(8),
            charset_col VARCHAR(16) CHARACTER SET utf8mb4 NOT NULL,
            UNIQUE (unique_id)
        );
        ALTER TABLE IF EXISTS edge_tbl ADD COLUMN bio CHARACTER VARYING(100);
        ALTER TABLE ONLY edge_tbl ADD COLUMN nick VARCHAR(32);
        ALTER TABLE edge_tbl RENAME TO edge_tbl_v2, ADD COLUMN extra INT;
    "#;
    let (tables, ops) = parse_and_apply_sql_ddl_for_test(ddl);
    let by_name: BTreeMap<String, TableSpec> = tables
        .into_iter()
        .map(|t| (t.table_name.to_ascii_lowercase(), t))
        .collect();

    assert!(!by_name.contains_key("edge_tbl"));
    assert!(by_name.contains_key("edge_tbl_v2"));
    let tbl = &by_name["edge_tbl_v2"];
    let cols: BTreeMap<String, &ColumnSpec> = tbl
        .columns
        .iter()
        .map(|c| (c.column_name.to_ascii_lowercase(), c))
        .collect();

    assert!(
        cols.contains_key("unique_id"),
        "unique_id column must not be skipped"
    );
    assert_eq!(cols["unique_id"].key_kind, "UNI");
    assert_eq!(cols["unique_id"].default_val.as_deref(), Some(r"'abc\\'"));
    assert_eq!(cols["label"].column_type, "CHARACTER VARYING(255)");
    assert_eq!(cols["code"].column_type, "CHARACTER(8)");
    assert_eq!(cols["charset_col"].column_type, "VARCHAR(16)");
    assert_eq!(cols["bio"].column_type, "CHARACTER VARYING(100)");
    assert!(cols.contains_key("nick"));
    assert!(cols.contains_key("extra"));

    assert!(!ops
        .iter()
        .any(|(t, _)| t.eq_ignore_ascii_case("IF") || t.eq_ignore_ascii_case("ONLY")));

    // Doc minor #6: ## C# preserves '#' and 4-backtick fence ignores nested 3-backtick lines
    let doc_cfg = CompiledDocConfig {
        name: "lang".to_string(),
        glob: globset::GlobSet::empty(),
        split_headings: vec!["h2".to_string(), "h3".to_string()],
    };
    let md = "\
## C#
Notes about C#.

````markdown
```bash
# Fake inner heading
```
## Still Inside Outer Fence
````

## Closing ATX Style ##
Done.
";
    let sections = section_markdown(&doc_cfg, "docs/lang.md", md);
    let heading_paths: Vec<&str> = sections.iter().map(|s| s.heading_path.as_str()).collect();
    assert!(heading_paths.contains(&"C#"), "got {:?}", heading_paths);
    assert!(
        !heading_paths
            .iter()
            .any(|h| h.contains("Still Inside Outer Fence")),
        "inner 3-backtick must not close 4-backtick fence: {:?}",
        heading_paths
    );
    assert!(heading_paths.contains(&"Closing ATX Style"));
}

#[test]
fn test_sql_ddl_pg_dollar_quotes_pg_alter_column_and_mysql_positioning() {
    let ddl = r#"
        CREATE OR REPLACE FUNCTION audit_trigger_fn()
        RETURNS trigger AS $$
        BEGIN
            -- comment with ; and 'unclosed single quote;
            /* another ; comment */
            CREATE TABLE fake_inside_fn (id INT PRIMARY KEY);
            INSERT INTO audit_log (msg) VALUES ('semi;colon');
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        CREATE OR REPLACE FUNCTION nested_tag_fn(x INT)
        RETURNS TEXT AS $outer$
        BEGIN
            PERFORM $1 + $2;
            RETURN $$ inner; $$ || ';';
        END;
        $outer$ LANGUAGE plpgsql;

        CREATE TABLE invoices (
            id BIGINT PRIMARY KEY,
            total INTEGER NOT NULL,
            status VARCHAR(32) NOT NULL,
            notes TEXT NOT NULL,
            currency VARCHAR(8),
            legacy_flag BOOLEAN DEFAULT true
        );

        ALTER TABLE invoices
            ALTER COLUMN total TYPE NUMERIC(12, 2) USING total::numeric(12, 2),
            ALTER status SET DATA TYPE order_status USING status::order_status,
            ALTER COLUMN notes DROP NOT NULL,
            ALTER COLUMN currency SET NOT NULL,
            ALTER COLUMN currency SET DEFAULT 'JPY',
            ALTER COLUMN legacy_flag DROP DEFAULT,
            ALTER CONSTRAINT fk_invoices_user DEFERRABLE;

        CREATE TABLE products (
            id BIGINT PRIMARY KEY,
            name VARCHAR(100) NOT NULL
        );

        ALTER TABLE products
            ADD COLUMN sku VARCHAR(32) NOT NULL AFTER id,
            ADD COLUMN tenant_id INT NOT NULL FIRST,
            ADD COLUMN note VARCHAR(64) COMMENT 'goes FIRST' AFTER name;

        ALTER TABLE products
            MODIFY COLUMN sku VARCHAR(64) NOT NULL FIRST;

        ALTER TABLE products
            CHANGE COLUMN note description TEXT COMMENT 'AFTER id' AFTER sku;

        ALTER TABLE products
            ADD COLUMN first INT,
            ADD COLUMN after_first VARCHAR(16) AFTER first;
    "#;

    let (tables, ops) = parse_and_apply_sql_ddl_for_test(ddl);
    let by_name: BTreeMap<String, TableSpec> = tables
        .into_iter()
        .map(|t| (t.table_name.to_ascii_lowercase(), t))
        .collect();

    assert!(
        !by_name.contains_key("fake_inside_fn"),
        "DDL inside PG dollar-quoted function body must not be parsed: {:?}",
        by_name.keys().collect::<Vec<_>>()
    );
    assert!(
        !ops.iter()
            .any(|(tbl, _)| tbl.eq_ignore_ascii_case("fake_inside_fn")),
        "no ddl_events must be recorded from PG dollar-quoted function body"
    );

    let invoices = &by_name["invoices"];
    let inv_cols: BTreeMap<String, &ColumnSpec> = invoices
        .columns
        .iter()
        .map(|c| (c.column_name.to_ascii_lowercase(), c))
        .collect();
    assert_eq!(inv_cols["total"].column_type, "NUMERIC(12, 2)");
    assert_eq!(inv_cols["status"].column_type, "order_status");
    assert!(inv_cols["notes"].is_nullable, "DROP NOT NULL missed");
    assert!(!inv_cols["currency"].is_nullable, "SET NOT NULL missed");
    assert_eq!(inv_cols["currency"].default_val.as_deref(), Some("'JPY'"));
    assert_eq!(inv_cols["legacy_flag"].default_val, None);

    let products = &by_name["products"];
    let prod_order: Vec<(&str, i64)> = products
        .columns
        .iter()
        .map(|c| (c.column_name.as_str(), c.ordinal_pos))
        .collect();
    assert_eq!(
        prod_order,
        vec![
            ("sku", 1),
            ("description", 2),
            ("tenant_id", 3),
            ("id", 4),
            ("name", 5),
            ("first", 6),
            ("after_first", 7),
        ]
    );
    let prod_cols: BTreeMap<String, &ColumnSpec> = products
        .columns
        .iter()
        .map(|c| (c.column_name.to_ascii_lowercase(), c))
        .collect();
    assert_eq!(prod_cols["sku"].column_type, "VARCHAR(64)");
    assert_eq!(prod_cols["description"].column_type, "TEXT");
    assert_eq!(prod_cols["description"].column_comment, "AFTER id");
    assert_eq!(prod_cols["after_first"].column_type, "VARCHAR(16)");
}

#[test]
fn test_postgres_tls_config_format_type_query_and_wire_sslrequest() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    assert_eq!(
        prepare_postgres_config_for_test("postgres://u:p@db.example.com:5432/app?sslmode=disable")
            .unwrap(),
        "disable"
    );
    assert_eq!(
        prepare_postgres_config_for_test("postgres://u:p@db.example.com:5432/app?sslmode=prefer")
            .unwrap(),
        "prefer"
    );
    assert_eq!(
        prepare_postgres_config_for_test("postgres://u:p@db.example.com:5432/app?sslmode=require")
            .unwrap(),
        "require"
    );
    assert_eq!(
        prepare_postgres_config_for_test(
            "postgresql://u:p@db.example.com:5432/app?sslmode=verify-full"
        )
        .unwrap(),
        "require"
    );
    assert_eq!(
        prepare_postgres_config_for_test(
            "postgres://u:p@db.example.com:5432/app?sslmode=verify-ca"
        )
        .unwrap(),
        "require"
    );
    assert_eq!(
        prepare_postgres_config_for_test("postgres://u:p@db.example.com:5432/app?sslmode=allow")
            .unwrap(),
        "prefer"
    );
    assert_eq!(
        prepare_postgres_config_for_test(
            "host=db.example.com user='my user' sslmode='verify-full'"
        )
        .unwrap(),
        "require"
    );
    assert_eq!(
        prepare_postgres_config_for_test(
            "postgres://u:p@db.example.com:5432/app?SSLMODE=verify-full"
        )
        .unwrap(),
        "require"
    );
    assert_eq!(
        prepare_postgres_config_for_test("postgres://u:p@db.example.com:5432/app?SSLMODE=require")
            .unwrap(),
        "require"
    );
    assert_eq!(
        prepare_postgres_config_for_test("host = db.example.com sslmode = verify-full").unwrap(),
        "require"
    );
    assert_eq!(
        prepare_postgres_config_for_test("host=db.example.com sslmode = 'verify-ca'").unwrap(),
        "require"
    );
    assert_eq!(
        prepare_postgres_config_for_test(
            "postgres://u:p@db.example.com:5432/app?sslmode=verify-full&sslnegotiation=direct"
        )
        .unwrap(),
        "require"
    );
    assert!(prepare_postgres_config_for_test(
        "postgres://u:p@db.example.com:5432/app?sslmode=bogus"
    )
    .is_err());

    validate_postgres_tls_connector_for_test(false).expect("rustls default connector");
    validate_postgres_tls_connector_for_test(true).expect("rustls direct postgresql ALPN");

    assert!(PG_COLUMNS_METADATA_SQL.contains("pg_catalog.format_type(a.atttypid, a.atttypmod)"));
    assert!(PG_COLUMNS_METADATA_SQL.contains("pg_catalog.pg_attribute"));

    // Wire-level verification: ensure `sslmode=require` actually transmits PostgreSQL SSLRequest.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let saw_ssl_request = Arc::new(AtomicBool::new(false));
    let saw_flag = Arc::clone(&saw_ssl_request);

    let srv = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut buf = [0u8; 8];
            if stream.read_exact(&mut buf).is_ok() {
                // Postgres SSLRequest packet: int32(8), int32(80877103)
                if buf == [0, 0, 0, 8, 4, 210, 22, 47] {
                    saw_flag.store(true, Ordering::SeqCst);
                }
                let _ = stream.write_all(b"N");
            }
        }
    });

    let dir = init_git_repo();
    let root = dir.path();
    let env_var = "KCLI_TEST_PG_SSLREQUEST_DSN_25";
    std::env::set_var(
        env_var,
        format!(
            "postgres://u:p@127.0.0.1:{}/testdb?sslmode=require",
            addr.port()
        ),
    );
    write_file(
        root,
        "kcli.toml",
        &format!(
            r#"
[project]
name = "pg-tls-wire-test"

[[schemas]]
driver = "postgres"
dsn_env = "{env_var}"
migrations_dir = "db/migrations"
"#
        ),
    );
    write_file(
        root,
        "db/migrations/001.sql",
        "CREATE TABLE fallback_orders (id INT PRIMARY KEY);\n",
    );
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "PG-1: tls probe"]);

    let cfg = CompiledConfig::load_from_dir(root).expect("load cfg");
    let store = Store::open_rw(&cfg.index_path()).expect("open rw");
    sync_git_history(&cfg, &store).expect("git sync");
    sync_worktree_code(&cfg, &store).expect("code sync");
    let stats = sync_schemas(&cfg, &store, true).expect("graceful fallback on TLS refusal");
    std::env::remove_var(env_var);

    srv.join().expect("server thread join");
    assert!(
        saw_ssl_request.load(Ordering::SeqCst),
        "expected postgres client to send wire SSLRequest for sslmode=require"
    );
    assert!(
        stats.db_status.starts_with("ddl_fallback"),
        "expected ddl_fallback after TLS refusal, got {}",
        stats.db_status
    );
    assert_eq!(stats.fallback_tables, 1);
}

#[test]
fn test_table_ref_count_uses_blob_refs_without_disk_reread() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "blob-refs-count-test"

[paths]
exclude = ["vendor/**"]

[[schemas]]
driver = "ddl_only"
migrations_dir = "db/migrations"
"#,
    );
    write_file(
        root,
        "db/migrations/001.sql",
        "
        CREATE TABLE orders (id BIGINT PRIMARY KEY);
        CREATE TABLE users (id BIGINT PRIMARY KEY);
        CREATE TABLE audit_events (id BIGINT PRIMARY KEY);
        ",
    );
    write_file(
        root,
        "src/order_repo.rs",
        r#"
pub fn fetch() -> &'static str {
    "SELECT * FROM orders JOIN audit_events ON 1=1"
}
"#,
    );
    write_file(
        root,
        "src/user_repo.rs",
        r#"
pub fn touch() {
    let _u = "UPDATE users SET active = 1";
    let _o = "INSERT INTO orders (id) VALUES (1)";
}
"#,
    );
    write_file(
        root,
        "src/quoted_repo.rs",
        r#"
pub fn run_quoted() {
    let _q1 = "SELECT * FROM \"public\".\"orders\"";
    let _q2 = "INSERT INTO `app`.`users` (id) VALUES (1)";
    let _q3 = "CREATE TEMPORARY TABLE IF NOT EXISTS audit_events (id INT)";
}
"#,
    );
    write_file(
        root,
        "src/ddl_ops_repo.rs",
        r#"
pub fn cleanup() {
    let _t = "TRUNCATE TABLE audit_events";
    let _d = "DROP TABLE IF EXISTS orders";
}
"#,
    );
    write_file(
        root,
        "src/mssql_repo.cs",
        r#"
class MssqlRepo {
    string Query() => @"SELECT * FROM [dbo].[orders]";
}
"#,
    );
    write_file(
        root,
        "vendor/gen.rs",
        r#"pub const Q: &str = "SELECT * FROM orders JOIN users JOIN audit_events"; "#,
    );

    git(root, &["add", "."]);
    git(root, &["commit", "-m", "REFS-1: populate blob_refs"]);

    let cfg = CompiledConfig::load_from_dir(root).expect("load cfg");
    let store = Store::open_rw(&cfg.index_path()).expect("open rw");
    sync_git_history(&cfg, &store).expect("git sync");
    sync_worktree_code(&cfg, &store).expect("code sync");

    // Delete source files on disk while leaving `worktree_stat_cache` and `blob_refs` populated.
    // If `sync_schemas` still performed disk reads, `ref_file_count` would drop to 0.
    fs::remove_file(root.join("src/order_repo.rs")).expect("remove order_repo.rs");
    fs::remove_file(root.join("src/user_repo.rs")).expect("remove user_repo.rs");
    fs::remove_file(root.join("src/quoted_repo.rs")).expect("remove quoted_repo.rs");
    fs::remove_file(root.join("src/ddl_ops_repo.rs")).expect("remove ddl_ops_repo.rs");
    fs::remove_file(root.join("src/mssql_repo.cs")).expect("remove mssql_repo.cs");

    let stats = sync_schemas(&cfg, &store, false).expect("sync_schemas via blob_refs");
    assert_eq!(stats.tables_indexed, 3);

    let counts: BTreeMap<String, i64> = store
        .conn()
        .prepare("SELECT table_name, ref_file_count FROM db_tables")
        .expect("prep")
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
        .expect("query")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect")
        .into_iter()
        .collect();

    assert_eq!(counts["orders"], 5);
    assert_eq!(counts["users"], 2);
    assert_eq!(counts["audit_events"], 3);
}

#[test]
fn test_parser_ver_upgrade_invalidates_sig_code_and_refreshes_ref_count() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "parser-ver-upgrade-test"

[[schemas]]
driver = "ddl_only"
migrations_dir = "db/migrations"
"#,
    );
    write_file(
        root,
        "db/migrations/001.sql",
        "CREATE TABLE orders (id BIGINT PRIMARY KEY);\n",
    );
    write_file(
        root,
        "src/repo.rs",
        "pub fn query() -> &'static str { \"SELECT * FROM orders\" }\n",
    );

    git(root, &["add", "."]);
    git(root, &["commit", "-m", "UPG-1: seed index"]);

    let cfg = CompiledConfig::load_from_dir(root).expect("load cfg");
    assert!(
        !ensure_index_fresh(&cfg).expect("initial sync"),
        "expected synchronous initial sync"
    );

    {
        let rw = Store::open_rw(&cfg.index_path()).expect("open rw");
        let sig_code = rw.get_meta("sig_code").expect("sig_code").expect("present");
        assert!(!sig_code.is_empty());

        let ref_cnt: i64 = rw
            .conn()
            .query_row(
                "SELECT ref_file_count FROM db_tables WHERE table_name = 'orders'",
                [],
                |r| r.get(0),
            )
            .expect("initial ref_cnt");
        assert_eq!(ref_cnt, 1);

        // Simulate pre-v3 index state without touching worktree files on disk.
        rw.conn()
            .execute("UPDATE blob_meta SET parser_ver = 2", [])
            .expect("downgrade parser_ver");
        rw.conn()
            .execute("DELETE FROM blob_refs WHERE target_lower = 'orders'", [])
            .expect("clear orders blob_refs");
        rw.conn()
            .execute(
                "UPDATE db_tables SET ref_file_count = 0 WHERE table_name = 'orders'",
                [],
            )
            .expect("zero ref_file_count");
        rw.set_meta("sig_code", "pre_v3_legacy_sig")
            .expect("set stale sig_code");
    }

    assert!(
        !ensure_index_fresh(&cfg).expect("upgrade sync"),
        "expected synchronous upgrade refresh"
    );

    let ro = Store::open_ro(&cfg.index_path()).expect("open ro");
    let min_ver: i64 = ro
        .conn()
        .query_row("SELECT MIN(parser_ver) FROM blob_meta", [], |r| r.get(0))
        .expect("min parser_ver");
    assert_eq!(min_ver, kcli::code_intel::PARSER_VER);

    let refreshed_cnt: i64 = ro
        .conn()
        .query_row(
            "SELECT ref_file_count FROM db_tables WHERE table_name = 'orders'",
            [],
            |r| r.get(0),
        )
        .expect("refreshed ref_file_count");
    assert_eq!(refreshed_cnt, 1);
}
