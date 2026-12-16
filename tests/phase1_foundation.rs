use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use kcli::cli::{run_with_args, EXIT_CHECK_WARN, EXIT_ERROR, EXIT_OK};
use kcli::config::CompiledConfig;
use kcli::engine::EngineError;
use kcli::store::{acquire_sync_lock, tokenizer, FtsEntry, LockOutcome, Store};

fn kcli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_kcli")
}

fn init_empty_git_repo(dir: &std::path::Path) {
    fs::create_dir_all(dir.join(".git")).expect("create .git dir");
}

#[test]
fn config_parses_example_and_enforces_roles_and_exclusions() {
    let tmp = tempfile::tempdir().expect("tempdir");
    init_empty_git_repo(tmp.path());
    let example = include_str!("../kcli.toml.example");
    let cfg =
        CompiledConfig::from_toml_str(example, tmp.path().to_path_buf(), None).expect("parse toml");

    assert_eq!(cfg.project_name(), "app-server");
    assert_eq!(cfg.raw.limits.default_list_limit, 20);
    assert_eq!(cfg.raw.limits.tail_ids_limit, 100);
    assert_eq!(cfg.raw.limits.max_okf_concept_chars, 9000);
    assert_eq!(cfg.raw.limits.max_indexed_ticket_body_chars, 20000);
    assert_eq!(cfg.raw.limits.max_commit_functions_tracked, 60);
    assert_eq!(cfg.raw.schemas.len(), 1);
    assert_eq!(cfg.docs.len(), 1);

    assert!(cfg.is_excluded("vendor/pkg/lib.go"));
    assert!(cfg.is_excluded("node_modules/react/index.js"));
    assert!(cfg.is_excluded("src/generated/proto.rs"));
    assert!(cfg.is_excluded("generated/types.ts"));
    assert!(cfg.is_excluded("secrets/prod.env"));
    assert!(cfg.is_excluded_dir("secrets"));
    assert!(!cfg.is_excluded("src/service/lottery.go"));

    assert_eq!(
        cfg.classify_code_role("handler/lottery_batch.go"),
        Some("entrypoint")
    );
    assert_eq!(
        cfg.classify_code_role("handler/lottery_batch_test.go"),
        Some("test")
    );
    assert_eq!(cfg.classify_data_role("mst_lotteries"), Some("master"));
    assert_eq!(cfg.classify_data_role("user_presents"), Some("state"));
    assert_eq!(cfg.classify_data_role("audit_logs"), None);
    assert!(cfg.is_doc_only("docs/SPEC.md"));
    assert!(!cfg.is_doc_only("src/main.rs"));
    assert_eq!(
        cfg.strip_display_prefix("src/engine/brief.rs"),
        "engine/brief.rs"
    );
}

#[test]
fn config_zero_config_fallback_and_error_cases() {
    let tmp = tempfile::tempdir().expect("tempdir");
    init_empty_git_repo(tmp.path());

    // Zero-config fallback when kcli.toml does not exist
    let cfg = CompiledConfig::load_from_dir(tmp.path()).expect("zero-config fallback");
    assert!(cfg.is_excluded("vendor/dep.rs"));
    assert_eq!(cfg.raw.limits.max_commit_functions_tracked, 60);

    // Malformed TOML fails
    let bad_toml =
        CompiledConfig::from_toml_str("[project\nname = 'broken'", tmp.path().to_path_buf(), None);
    assert!(bad_toml.is_err());

    // Unsupported schema driver fails
    let bad_driver = CompiledConfig::from_toml_str(
        "[[schemas]]\ndriver = \"oracle\"\n",
        tmp.path().to_path_buf(),
        None,
    );
    assert!(bad_driver.is_err());

    // Invalid regex fails
    let bad_regex = CompiledConfig::from_toml_str(
        "[history]\nticket_patterns = [\"(unclosed\"]\n",
        tmp.path().to_path_buf(),
        None,
    );
    assert!(bad_regex.is_err());

    // Unknown field fails closed instead of silently ignoring typo
    let unknown_field = CompiledConfig::from_toml_str(
        "[paths]\nexcludes = [\"secrets/**\"]\n",
        tmp.path().to_path_buf(),
        None,
    );
    assert!(unknown_field.is_err());

    // Empty docs.glob fails
    let empty_doc_glob = CompiledConfig::from_toml_str(
        "[[docs]]\nname = \"help\"\nglob = \"   \"\n",
        tmp.path().to_path_buf(),
        None,
    );
    assert!(empty_doc_glob.is_err());

    // Leading slash in exclude and directory-without-glob covers nested directories
    let norm_excl = CompiledConfig::from_toml_str(
        "[paths]\nexclude = [\"/secrets/**\", \"vendor\"]\n",
        tmp.path().to_path_buf(),
        None,
    )
    .expect("compile normalized exclude");
    assert!(norm_excl.is_excluded("secrets/key.pem"));
    assert!(norm_excl.is_excluded("vendor/sub/a.go"));
    assert!(norm_excl.is_excluded_dir("vendor/sub"));
}

#[test]
fn cli_no_args_overview_and_exit_codes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    init_empty_git_repo(tmp.path());
    fs::write(
        tmp.path().join("kcli.toml"),
        "[project]\nname = \"demo-repo\"\n",
    )
    .expect("write kcli.toml");

    // 1. No-args inside git repo exits 0 and prints <= 25 lines
    let out = Command::new(kcli_bin())
        .arg("--repo")
        .arg(tmp.path())
        .output()
        .expect("run kcli no args");
    assert_eq!(out.status.code(), Some(EXIT_OK));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line_count = stdout.lines().count();
    assert!(
        line_count > 0 && line_count <= 25,
        "overview must be <= 25 lines, got {line_count}:\n{stdout}"
    );
    assert!(stdout.contains("demo-repo"));
    for cmd in ["brief", "inspect", "find", "kb", "sync"] {
        assert!(stdout.contains(cmd), "overview missing command {cmd}");
    }

    // 2. No-args outside git repo still exits 0 gracefully
    let non_git = tempfile::tempdir().expect("non-git tempdir");
    let out_nongit = Command::new(kcli_bin())
        .arg("--repo")
        .arg(non_git.path())
        .output()
        .expect("run kcli non-git");
    assert_eq!(out_nongit.status.code(), Some(EXIT_OK));

    // 3. Invalid flag exits 2
    let bad_flag = Command::new(kcli_bin())
        .arg("--definitely-unknown-flag")
        .output()
        .expect("run kcli bad flag");
    assert_eq!(bad_flag.status.code(), Some(EXIT_ERROR));

    // 4. sync --status outside git repo exits 2
    let missing_repo = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(non_git.path())
        .args(["sync", "--status"])
        .output()
        .expect("run sync status non-git");
    assert_eq!(missing_repo.status.code(), Some(EXIT_ERROR));

    // 4b. Nonexistent --repo path (both relative in CWD and missing subdir inside git repo) and file path exit 2
    let nonexistent_rel = Command::new(kcli_bin())
        .args(["--repo", "definitely_nonexistent_rel_dir_12345"])
        .output()
        .expect("run kcli with nonexistent relative --repo");
    assert_eq!(nonexistent_rel.status.code(), Some(EXIT_ERROR));

    let nonexistent_sub = Command::new(kcli_bin())
        .arg("--repo")
        .arg(tmp.path().join("missing_subdir"))
        .args(["sync", "--status"])
        .output()
        .expect("run sync status with missing subdir");
    assert_eq!(nonexistent_sub.status.code(), Some(EXIT_ERROR));

    let file_as_repo = Command::new(kcli_bin())
        .arg("--repo")
        .arg(tmp.path().join("kcli.toml"))
        .output()
        .expect("run kcli with file as --repo");
    assert_eq!(file_as_repo.status.code(), Some(EXIT_ERROR));

    // 4c. Mutually exclusive sync mode flags exit 2
    let conflict_sync = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(tmp.path())
        .args(["sync", "--status", "--full"])
        .output()
        .expect("run conflicting sync flags");
    assert_eq!(conflict_sync.status.code(), Some(EXIT_ERROR));

    // 5. KCLI_CONFIG override works and missing KCLI_CONFIG exits 2
    let custom_cfg = tmp.path().join("custom.toml");
    fs::write(&custom_cfg, "[project]\nname = \"env-override-repo\"\n").expect("write custom");
    let env_ok = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(tmp.path())
        .args(["sync", "--status", "--json"])
        .env("KCLI_CONFIG", &custom_cfg)
        .output()
        .expect("run with KCLI_CONFIG");
    assert_eq!(env_ok.status.code(), Some(EXIT_OK));
    let status_json: serde_json::Value =
        serde_json::from_slice(&env_ok.stdout).expect("parse sync status json");
    assert_eq!(status_json["project_name"], "env-override-repo");

    let env_missing = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(tmp.path())
        .args(["sync", "--status"])
        .env("KCLI_CONFIG", tmp.path().join("does-not-exist.toml"))
        .output()
        .expect("run with missing KCLI_CONFIG");
    assert_eq!(env_missing.status.code(), Some(EXIT_ERROR));

    // 6. Malformed kcli.toml causes exit 2 on subcommands
    fs::write(tmp.path().join("kcli.toml"), "broken = [").expect("write bad toml");
    let bad_toml_out = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(tmp.path())
        .args(["sync", "--status"])
        .env_remove("KCLI_CONFIG")
        .output()
        .expect("run with broken kcli.toml");
    assert_eq!(bad_toml_out.status.code(), Some(EXIT_ERROR));

    // 7. Verify exit code mapping constants & EngineError::CheckFailed contract
    assert_eq!(EXIT_CHECK_WARN, 1);
    let _check_err = EngineError::CheckFailed("stale anchor".to_string());
    assert_eq!(run_with_args(["kcli", "--unknown"], tmp.path()), EXIT_ERROR);
}

#[test]
fn store_ddl_wal_pragmas_and_hybrid_tokenizer() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("index.sqlite");
    let store = Store::open_rw(&db_path).expect("open store");

    let mode: String = store
        .conn()
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .expect("journal_mode");
    assert_eq!(mode.to_ascii_lowercase(), "wal");

    let timeout: i64 = store
        .conn()
        .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
        .expect("busy_timeout");
    assert_eq!(timeout, 5000);

    let sync_mode: i64 = store
        .conn()
        .query_row("PRAGMA synchronous", [], |r| r.get(0))
        .expect("synchronous");
    assert_eq!(sync_mode, 1);

    let temp_store: i64 = store
        .conn()
        .query_row("PRAGMA temp_store", [], |r| r.get(0))
        .expect("temp_store");
    assert_eq!(temp_store, 2);

    let mmap_size: i64 = store
        .conn()
        .query_row("PRAGMA mmap_size", [], |r| r.get(0))
        .expect("mmap_size");
    assert_eq!(mmap_size, 268_435_456);

    let foreign_keys: i64 = store
        .conn()
        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
        .expect("foreign_keys");
    assert_eq!(foreign_keys, 1);

    // Verify all 20 tables from docs/SPEC.md §4.2 exist
    let expected_tables = [
        "index_meta",
        "indexed_refs",
        "commits",
        "commit_files",
        "commit_symbols",
        "tickets",
        "blob_meta",
        "worktree_stat_cache",
        "blob_symbols",
        "blob_refs",
        "db_tables",
        "db_columns",
        "ddl_events",
        "doc_sections",
        "okf_concepts",
        "okf_sources",
        "okf_links",
        "alias_groups",
        "term_identifier_pmi",
        "fts_all",
    ];
    for tbl in expected_tables {
        let count: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = ?1 AND type = 'table'",
                [tbl],
                |r| r.get(0),
            )
            .expect("query sqlite_master");
        assert_eq!(count, 1, "missing table {tbl}");
    }

    // Tokenizer unit checks
    assert_eq!(
        tokenizer::tokenize_for_index("ExpireExchangePoints"),
        "expire exchange points expireexchangepoints"
    );
    assert_eq!(
        tokenizer::tokenize_for_index("user_lottery_points"),
        "user lottery points user_lottery_points userlotterypoints"
    );
    assert_eq!(
        tokenizer::tokenize_for_index("v2Beta3"),
        "v 2 beta 3 v2beta3"
    );
    assert_eq!(
        tokenizer::tokenize_for_index("期間限定天井"),
        "期間 間限 限定 定天 天井"
    );
    assert_eq!(
        tokenizer::tokenize_for_index("ガチャ・天井"),
        "ガチ チャ 天井"
    );
    let scoped = tokenizer::encode_fts_term("PityService.Expire").expect("encode compound");
    assert!(scoped.starts_with('(') && scoped.ends_with(')'));

    // FTS5 end-to-end recall checks (1-char, 2-char, multi-char Japanese, Katakana, Hiragana, camelCase, snake_case)
    store
        .insert_fts_row(&FtsEntry {
            entity_kind: "ticket",
            entity_id: "PROJ-100",
            title: "期間限定天井と課金の仕様",
            alias: "石配布 ガチャ",
            summary: "ガチャ交換Ptの期限切れ対応と無償石変換",
            symbol: "PityService.ExpireExchangePoints user_lottery_points",
            body: "とりひき履歴を管理する",
        })
        .expect("insert fts PROJ-100");
    store
        .insert_fts_row(&FtsEntry {
            entity_kind: "ticket",
            entity_id: "PROJ-101",
            title: "石を配布するバッチ",
            alias: "",
            summary: "メンテナンス補償",
            symbol: "GrantStone",
            body: "",
        })
        .expect("insert fts PROJ-101");

    let run_match = |term: &str| -> Vec<String> {
        let clause = tokenizer::encode_fts_term(term).expect("encode term");
        let mut stmt = store
            .conn()
            .prepare("SELECT entity_id FROM fts_all WHERE fts_all MATCH ?1 ORDER BY entity_id")
            .expect("prepare fts");
        stmt.query_map([clause], |r| r.get(0))
            .expect("query fts")
            .collect::<Result<Vec<String>, _>>()
            .expect("collect")
    };

    assert_eq!(run_match("天井"), vec!["PROJ-100"]);
    assert_eq!(run_match("課金"), vec!["PROJ-100"]);
    assert_eq!(run_match("期限切れ"), vec!["PROJ-100"]);
    assert_eq!(run_match("ガチャ"), vec!["PROJ-100"]);
    assert_eq!(run_match("とりひき"), vec!["PROJ-100"]);
    // 1-char Kanji `石` hits both standalone `石を...` and compound `無償石`
    assert_eq!(run_match("石"), vec!["PROJ-100", "PROJ-101"]);
    // CamelCase & snake_case identifier partial matches
    assert_eq!(run_match("ExchangePoints"), vec!["PROJ-100"]);
    assert_eq!(run_match("lottery_points"), vec!["PROJ-100"]);

    // Word boundary post-filter (`=word`)
    assert!(tokenizer::contains_word_boundary(
        "max Point limit",
        "Point",
        true
    ));
    assert!(!tokenizer::contains_word_boundary(
        "ExpireExchangePoints",
        "Point",
        false
    ));
    assert!(!tokenizer::contains_word_boundary(
        "max point limit",
        "Point",
        true
    ));
}

#[test]
fn multiprocess_flock_concurrency_and_snapshot_fallback() {
    let tmp = tempfile::tempdir().expect("tempdir");
    init_empty_git_repo(tmp.path());
    let cfg = CompiledConfig::load_for_repo_root(tmp.path()).expect("load cfg");
    let db_path = cfg.index_path();
    let lock_path = cfg.lock_path();

    // Seed initial WAL snapshot
    {
        let _guard = acquire_sync_lock(&lock_path, Duration::from_secs(2)).expect("lock");
        let store = Store::open_rw(&db_path).expect("open seed store");
        store
            .conn()
            .execute(
                "INSERT INTO tickets (ticket_id, is_synthetic, title, first_date, last_date)
                 VALUES ('SEED-1', 0, '初期シード', '2026-12-01', '2026-12-01')",
                [],
            )
            .expect("insert seed ticket");
        store.touch_sync_timestamp(5).expect("touch ts");
    }

    // 1. Spawn 6 writer processes + 6 reader processes running concurrently
    let self_exe = std::env::current_exe().expect("current_exe");
    let mut children = Vec::new();
    for i in 0..6 {
        let child = Command::new(&self_exe)
            .args(["stress_worker_hook", "--exact", "--quiet"])
            .env("KCLI_STRESS_ROLE", "writer")
            .env("KCLI_STRESS_DB", &db_path)
            .env("KCLI_STRESS_LOCK", &lock_path)
            .env("KCLI_STRESS_ID", i.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn writer");
        children.push(child);
    }
    for i in 0..6 {
        let child = Command::new(&self_exe)
            .args(["stress_worker_hook", "--exact", "--quiet"])
            .env("KCLI_STRESS_ROLE", "reader")
            .env("KCLI_STRESS_DB", &db_path)
            .env("KCLI_STRESS_LOCK", &lock_path)
            .env("KCLI_STRESS_ID", i.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn reader");
        children.push(child);
    }

    for child in children {
        let out = child.wait_with_output().expect("wait child");
        assert!(
            out.status.success(),
            "child process failed with status {:?}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let verify_store = Store::open_ro(&db_path).expect("verify store");
    let stats = verify_store.stats().expect("stats");
    assert_eq!(
        stats.tickets,
        1 + 6 * 5,
        "expected seed + 30 concurrent writer tickets"
    );

    // 2. Test real lock contention > 3000ms falls back to committed WAL snapshot cleanly
    let sentinel = tmp.path().join("lock-held.ready");
    let holder = Command::new(&self_exe)
        .args(["stress_worker_hook", "--exact", "--quiet"])
        .env("KCLI_STRESS_ROLE", "hold_lock")
        .env("KCLI_STRESS_LOCK", &lock_path)
        .env("KCLI_STRESS_SENTINEL", &sentinel)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn lock holder");

    let wait_start = Instant::now();
    while !sentinel.exists() {
        assert!(
            wait_start.elapsed() < Duration::from_secs(5),
            "lock holder never signaled readiness"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let status_out = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(tmp.path())
        .args(["sync", "--status"])
        .output()
        .expect("run kcli sync --status during held lock");
    let holder_out = holder.wait_with_output().expect("wait holder");
    assert!(holder_out.status.success());

    assert_eq!(status_out.status.code(), Some(EXIT_OK));
    let out_str = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        out_str.contains("[info: index sync in progress]"),
        "expected sync in progress banner, got:\n{out_str}"
    );
    assert!(
        out_str.contains("Tickets: 31"),
        "expected committed WAL snapshot ticket count, got:\n{out_str}"
    );

    // 3. Test uninitialized 0-byte index.sqlite during held lock falls back cleanly without SQL error
    let uninit_repo = tempfile::tempdir().expect("uninit tempdir");
    init_empty_git_repo(uninit_repo.path());
    let uninit_cfg = CompiledConfig::load_for_repo_root(uninit_repo.path()).expect("uninit cfg");
    let uninit_db = uninit_cfg.index_path();
    let uninit_lock = uninit_cfg.lock_path();
    fs::create_dir_all(uninit_db.parent().expect("parent")).expect("mkdir");
    fs::write(&uninit_db, b"").expect("create 0-byte index.sqlite");

    let uninit_sentinel = uninit_repo.path().join("uninit-lock.ready");
    let uninit_holder = Command::new(&self_exe)
        .args(["stress_worker_hook", "--exact", "--quiet"])
        .env("KCLI_STRESS_ROLE", "hold_lock")
        .env("KCLI_STRESS_LOCK", &uninit_lock)
        .env("KCLI_STRESS_SENTINEL", &uninit_sentinel)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn uninit lock holder");

    let w2 = Instant::now();
    while !uninit_sentinel.exists() {
        assert!(w2.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(20));
    }

    let uninit_overview = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(uninit_repo.path())
        .output()
        .expect("run overview on uninit db");
    assert_eq!(uninit_overview.status.code(), Some(EXIT_OK));

    let uninit_status = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(uninit_repo.path())
        .args(["sync", "--status"])
        .output()
        .expect("run sync --status on uninit db");
    let _ = uninit_holder
        .wait_with_output()
        .expect("wait uninit holder");
    assert_eq!(uninit_status.status.code(), Some(EXIT_OK));
    let uninit_out = String::from_utf8_lossy(&uninit_status.stdout);
    assert!(uninit_out.contains("[info: index sync in progress]"));
    assert!(uninit_out.contains("sync_in_progress_uninitialized"));
}

#[test]
fn stress_worker_hook() {
    let Ok(role) = std::env::var("KCLI_STRESS_ROLE") else {
        return;
    };
    let lock_path = PathBuf::from(std::env::var("KCLI_STRESS_LOCK").expect("KCLI_STRESS_LOCK"));

    match role.as_str() {
        "hold_lock" => {
            let sentinel =
                PathBuf::from(std::env::var("KCLI_STRESS_SENTINEL").expect("KCLI_STRESS_SENTINEL"));
            let guard =
                acquire_sync_lock(&lock_path, Duration::from_secs(5)).expect("acquire hold_lock");
            assert!(matches!(guard, LockOutcome::Acquired(_)));
            fs::write(&sentinel, "held").expect("write sentinel");
            std::thread::sleep(Duration::from_millis(4200));
            drop(guard);
        }
        "writer" => {
            let db_path = PathBuf::from(std::env::var("KCLI_STRESS_DB").expect("KCLI_STRESS_DB"));
            let worker_id = std::env::var("KCLI_STRESS_ID").expect("KCLI_STRESS_ID");
            for iter in 0..5 {
                let guard =
                    acquire_sync_lock(&lock_path, Duration::from_secs(10)).expect("writer lock");
                match guard {
                    LockOutcome::Acquired(_g) => {
                        let store = Store::open_rw(&db_path).expect("writer open_rw");
                        let tid = format!("W{worker_id}-{iter}");
                        store
                            .conn()
                            .execute(
                                "INSERT INTO tickets (ticket_id, is_synthetic, title, first_date, last_date)
                                 VALUES (?1, 0, '並列書き込み', '2026-12-01', '2026-12-01')",
                                [&tid],
                            )
                            .expect("writer insert ticket");
                        store
                            .insert_fts_row(&FtsEntry {
                                entity_kind: "ticket",
                                entity_id: &tid,
                                title: "並列書き込み",
                                alias: "",
                                summary: "",
                                symbol: "",
                                body: "",
                            })
                            .expect("writer insert fts");
                    }
                    LockOutcome::SyncInProgress => panic!("writer timed out waiting for lock"),
                }
            }
        }
        "reader" => {
            let db_path = PathBuf::from(std::env::var("KCLI_STRESS_DB").expect("KCLI_STRESS_DB"));
            for _ in 0..10 {
                let store = Store::open_ro(&db_path).expect("reader open_ro");
                let _ = store.stats().expect("reader stats");
                let clause = tokenizer::encode_fts_term("シード").expect("encode");
                let mut stmt = store
                    .conn()
                    .prepare("SELECT entity_id FROM fts_all WHERE fts_all MATCH ?1")
                    .expect("reader prepare");
                let _rows: Vec<String> = stmt
                    .query_map([clause], |r| r.get(0))
                    .expect("reader query")
                    .collect::<Result<Vec<_>, _>>()
                    .expect("reader collect");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        other => panic!("unknown KCLI_STRESS_ROLE: {other}"),
    }
}

#[test]
fn issue22_japanese_okurigana_hiragana_unigrams_snake_case_and_fts_particles() {
    use kcli::config::HistoryConfig;
    use kcli::engine::query::{build_fts_match, expand_query, parse_multi_query};

    let parse_single = |q: &str| parse_multi_query(&[q.to_string()]);

    // 1. HistoryConfig default matches SPEC.md §3 & kcli.toml.example (`releases/**` included)
    let hist = HistoryConfig::default();
    assert!(
        hist.doc_only_globs.iter().any(|g| g == "releases/**"),
        "expected releases/** in default doc_only_globs: {:?}",
        hist.doc_only_globs
    );

    // 2. Unified CJK run bi-grams for okurigana & 2-char hiragana
    assert_eq!(tokenizer::tokenize_for_index("期限切れ"), "期限 限切 切れ");
    assert_eq!(tokenizer::tokenize_for_index("巻き戻し"), "巻き き戻 戻し");
    assert_eq!(tokenizer::tokenize_for_index("引き継ぎ"), "引き き継 継ぎ");
    assert_eq!(tokenizer::tokenize_for_index("くじ"), "くじ");
    assert_eq!(tokenizer::tokenize_for_index("ずれ"), "ずれ");
    // 1-char Hiragana alone produces nothing; 1-char Kanji produces unigram
    assert_eq!(tokenizer::tokenize_for_index("の"), "");
    assert_eq!(tokenizer::tokenize_for_index("石"), "石");

    assert_eq!(
        tokenizer::encode_fts_term("期限切れ").as_deref(),
        Some("\"期限 限切 切れ\"")
    );
    assert_eq!(
        tokenizer::encode_fts_term("巻き戻し").as_deref(),
        Some("\"巻き き戻 戻し\"")
    );
    assert_eq!(
        tokenizer::encode_fts_term("くじ").as_deref(),
        Some("\"くじ\"")
    );
    assert_eq!(
        tokenizer::encode_fts_term("ずれ").as_deref(),
        Some("\"ずれ\"")
    );

    // Adjacent Japanese + English joins with explicit `" AND "`
    let ja_en = tokenizer::encode_fts_term("天井ExchangePt").expect("encode ja+en");
    assert!(
        ja_en.contains(" AND "),
        "expected explicit AND in mixed JP/EN compound: {ja_en}"
    );
    assert_eq!(
        tokenizer::tokenize_for_index("expire_exchange_points"),
        "expire exchange points expire_exchange_points expireexchangepoints"
    );

    // 3. FTS5 table verification across all 5 columns + phrase adjacency + stopword tolerance
    let tmp = tempfile::tempdir().expect("tempdir");
    let store = Store::open_rw(&tmp.path().join("idx.sqlite")).expect("open store");

    store
        .insert_fts_row(&FtsEntry {
            entity_kind: "ticket",
            entity_id: "HIT-OKURI",
            title: "ガチャくじの天井期限切れと巻き戻し",
            alias: "天井交換",
            summary: "タイミングずれの引き継ぎ補正",
            symbol: "expire_exchange_points",
            body: "詳細な補足",
        })
        .unwrap();
    store
        .insert_fts_row(&FtsEntry {
            entity_kind: "ticket",
            entity_id: "NON-ADJ",
            title: "期限と切れ目が別々に存在する文書",
            alias: "",
            summary: "",
            symbol: "",
            body: "",
        })
        .unwrap();

    // Separate rows placing 1-char Kanji compound ONLY in one specific column each
    for (col_tag, eid, title, alias, summary, symbol, body) in [
        ("title_tok", "COL-TITLE", "有償石の扱い", "", "", "", ""),
        ("alias_tok", "COL-ALIAS", "x", "有償石", "", "", ""),
        ("summary_tok", "COL-SUMMARY", "x", "", "有償石仕様", "", ""),
        ("symbol_tok", "COL-SYMBOL", "x", "", "", "有償石決済", ""),
        ("body_tok", "COL-BODY", "x", "", "", "", "有償石付与"),
    ] {
        store
            .insert_fts_row(&FtsEntry {
                entity_kind: "ticket",
                entity_id: eid,
                title,
                alias,
                summary,
                symbol,
                body,
            })
            .unwrap();

        let parsed_stone = &parse_single("石")[0];
        let match_col =
            build_fts_match(&parsed_stone.clauses, Some(&[col_tag])).expect("match col");
        let hits: Vec<String> = store
            .conn()
            .prepare("SELECT entity_id FROM fts_all WHERE fts_all MATCH ?1")
            .unwrap()
            .query_map([match_col], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            hits.contains(&eid.to_string()),
            "1-char Kanji `石` must match in column {col_tag}, got {hits:?}"
        );
    }

    let query_ids = |q: &str| -> Vec<String> {
        let parsed = &parse_single(q)[0];
        let match_expr = build_fts_match(&parsed.clauses, None).expect("build_fts_match non-empty");
        store
            .conn()
            .prepare("SELECT entity_id FROM fts_all WHERE fts_all MATCH ?1 ORDER BY entity_id")
            .unwrap()
            .query_map([match_expr], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };

    // Exact okurigana phrase matches HIT-OKURI and excludes NON-ADJ (`期限と切れ目`)
    assert_eq!(query_ids("期限切れ"), vec!["HIT-OKURI"]);
    assert_eq!(query_ids("巻き戻し"), vec!["HIT-OKURI"]);
    assert_eq!(query_ids("引き継ぎ"), vec!["HIT-OKURI"]);
    assert_eq!(query_ids("くじ"), vec!["HIT-OKURI"]);
    assert_eq!(query_ids("ずれ"), vec!["HIT-OKURI"]);
    // 1-char particle / symbols do NOT zero out the whole query
    assert_eq!(query_ids("ガチャ くじ"), vec!["HIT-OKURI"]);
    assert_eq!(query_ids("天井 の 期限切れ"), vec!["HIT-OKURI"]);
    assert_eq!(query_ids("天井 -> 期限切れ"), vec!["HIT-OKURI"]);
    // snake_case concatenated lookup
    assert_eq!(query_ids("expireexchangepoints"), vec!["HIT-OKURI"]);
    assert_eq!(query_ids("ExpireExchangePoints"), vec!["HIT-OKURI"]);
    // Pure unindexable query still cleanly returns None
    assert!(build_fts_match(&parse_single("の")[0].clauses, None).is_none());
    assert!(build_fts_match(&parse_single("->")[0].clauses, None).is_none());

    // Mixed JP+EN clause
    let parsed_mixed = &parse_single("天井ExchangePt")[0];
    let exp = expand_query(&store, parsed_mixed, false, false);
    let mixed = build_fts_match(&exp.clauses, None).expect("mixed match");
    assert!(mixed.contains(" AND "), "{mixed}");

    // 4. End-to-end CLI check on git repo with `releases/**`, compounds, particles, and 1-char Kanji `--no-files`
    let repo = tempfile::tempdir().expect("git repo");
    let root = repo.path();
    let run_git = |cwd: &std::path::Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(root, &["init"]);
    run_git(root, &["config", "user.name", "Test User"]);
    run_git(root, &["config", "user.email", "test@example.com"]);
    fs::create_dir_all(root.join("releases")).unwrap();
    fs::write(root.join("releases/v1.0.md"), "# v1.0 release notes\n").unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/pity.rs"),
        "pub fn expire_exchange_points() -> i32 { 1 }\n",
    )
    .unwrap();
    run_git(root, &["add", "."]);
    run_git(
        root,
        &[
            "commit",
            "-m",
            "PROJ-10 ガチャくじと有償石の期限切れ時巻き戻し実装",
        ],
    );

    // Verify default config uses releases/** as doc_only even without kcli.toml
    let default_cfg = CompiledConfig::load_from_dir(root).expect("load zero-config");
    assert!(default_cfg.is_doc_only("releases/v1.0.md"));

    let sync_out = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(root)
        .args(["sync"])
        .output()
        .expect("sync");
    assert_eq!(sync_out.status.code(), Some(EXIT_OK));

    let brief_out = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(root)
        .args(["brief", "ガチャ くじ"])
        .output()
        .expect("brief");
    assert_eq!(brief_out.status.code(), Some(EXIT_OK));
    assert!(
        String::from_utf8_lossy(&brief_out.stdout).contains("PROJ-10"),
        "expected PROJ-10 hit for 2-char hiragana `ガチャ くじ`:\n{}",
        String::from_utf8_lossy(&brief_out.stdout)
    );

    let find_particle = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(root)
        .args(["find", "石 の 期限切れ"])
        .output()
        .expect("find with particle");
    assert_eq!(find_particle.status.code(), Some(EXIT_OK));
    assert!(
        String::from_utf8_lossy(&find_particle.stdout).contains("PROJ-10"),
        "expected PROJ-10 hit despite hiragana particle `の`:\n{}",
        String::from_utf8_lossy(&find_particle.stdout)
    );

    let find_stone_nofiles = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(root)
        .args(["find", "石", "--no-files"])
        .output()
        .expect("find kanji --no-files");
    assert_eq!(find_stone_nofiles.status.code(), Some(EXIT_OK));
    assert!(
        String::from_utf8_lossy(&find_stone_nofiles.stdout).contains("PROJ-10"),
        "expected PROJ-10 for 1-char Kanji `石` with --no-files:\n{}",
        String::from_utf8_lossy(&find_stone_nofiles.stdout)
    );

    let stopword_only = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(root)
        .args(["find", "--", "->"])
        .output()
        .expect("find symbol only");
    assert_eq!(stopword_only.status.code(), Some(EXIT_OK));

    let particle_only = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(root)
        .args(["find", "の"])
        .output()
        .expect("find particle only");
    assert_eq!(particle_only.status.code(), Some(EXIT_OK));

    // 5. `--no-files` and `--in docs --ref HEAD` match FTS tokenization & particle/symbol skipping
    fs::write(
        root.join("kcli.toml"),
        "[[docs]]\nname = \"guide\"\nglob = \"docs/**/*.md\"\nsplit_headings = [\"h2\", \"h3\"]\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::write(
        root.join("docs/guide.md"),
        "# Guide\n\n## LimitSpec\n有償石期限切れ対応 expire_exchange_points 天井 ExchangePt\n",
    )
    .unwrap();
    fs::write(
        root.join("src/only_filename_secret_token.rs"),
        "pub fn dummy_helper() -> i32 { 0 }\n",
    )
    .unwrap();
    run_git(root, &["add", "."]);
    run_git(
        root,
        &[
            "commit",
            "-m",
            "PROJ-11 有償石期限切れ対応 expire_exchange_points 天井 ExchangePt",
        ],
    );

    let resync = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(root)
        .args(["sync"])
        .output()
        .expect("resync");
    assert_eq!(resync.status.code(), Some(EXIT_OK));

    for q_parts in [
        vec!["find", "石 の 期限切れ", "--no-files"],
        vec!["find", "石 -> 期限切れ", "--no-files"],
        vec!["find", "expireexchangepoints", "--no-files"],
        vec!["find", "天井ExchangePt", "--no-files"],
    ] {
        let out = Command::new(kcli_bin())
            .args(["--repo"])
            .arg(root)
            .args(&q_parts)
            .output()
            .expect("find --no-files");
        assert_eq!(out.status.code(), Some(EXIT_OK));
        let txt = String::from_utf8_lossy(&out.stdout);
        assert!(
            txt.contains("PROJ-11"),
            "expected PROJ-11 for {:?}, got:\n{}",
            q_parts,
            txt
        );
    }

    let file_only_hidden = Command::new(kcli_bin())
        .args(["--repo"])
        .arg(root)
        .args(["find", "only_filename_secret_token", "--no-files"])
        .output()
        .expect("find filename excluded by --no-files");
    assert_eq!(file_only_hidden.status.code(), Some(EXIT_OK));
    assert!(
        !String::from_utf8_lossy(&file_only_hidden.stdout).contains("PROJ-11"),
        "--no-files must still exclude matches coming only from file paths:\n{}",
        String::from_utf8_lossy(&file_only_hidden.stdout)
    );

    for q_parts in [
        vec!["find", "石 の 期限切れ", "--in", "docs", "--ref", "HEAD"],
        vec!["find", "石 -> 期限切れ", "--in", "docs", "--ref", "HEAD"],
        vec![
            "find",
            "expireexchangepoints",
            "--in",
            "docs",
            "--ref",
            "HEAD",
        ],
    ] {
        let out = Command::new(kcli_bin())
            .args(["--repo"])
            .arg(root)
            .args(&q_parts)
            .output()
            .expect("find --in docs --ref HEAD");
        assert_eq!(out.status.code(), Some(EXIT_OK));
        let txt = String::from_utf8_lossy(&out.stdout);
        assert!(
            txt.contains("docs/guide.md#limitspec"),
            "expected docs/guide.md#limitspec for {:?}, got:\n{}",
            q_parts,
            txt
        );
    }
}

#[test]
fn issue22_linked_git_worktree_and_submodule_gitdir_file_support() {
    use kcli::config::resolve_git_dir;

    let tmp = tempfile::tempdir().expect("tempdir");
    let main_repo = tmp.path().join("main-repo");
    let wt_dir = tmp.path().join("linked-wt");
    fs::create_dir_all(&main_repo).unwrap();

    let run_git = |cwd: &std::path::Path, args: &[&str]| -> String {
        let out = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    run_git(&main_repo, &["init"]);
    run_git(&main_repo, &["config", "user.name", "Test"]);
    run_git(&main_repo, &["config", "user.email", "test@example.com"]);
    fs::create_dir_all(main_repo.join("src")).unwrap();
    fs::write(
        main_repo.join("src/lottery.rs"),
        "pub fn roll_gacha() -> i32 { 42 }\n",
    )
    .unwrap();
    run_git(&main_repo, &["add", "."]);
    run_git(&main_repo, &["commit", "-m", "WT-100 ガチャくじ実装"]);

    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "wt-branch",
            wt_dir.to_str().unwrap(),
        ],
    );
    assert!(
        wt_dir.join(".git").is_file(),
        "worktree .git must be a file"
    );

    let resolved_wt_gitdir = resolve_git_dir(&wt_dir).expect("resolve worktree gitdir");
    let wt_cfg = CompiledConfig::load_from_dir(&wt_dir).expect("load cfg in worktree");
    assert_eq!(
        wt_cfg.index_path(),
        resolved_wt_gitdir.join("kcli/index.sqlite")
    );
    assert_eq!(
        wt_cfg.lock_path(),
        resolved_wt_gitdir.join("kcli/index.lock")
    );

    // CLI commands inside linked worktree succeed and keep git worktrees clean
    for args in [
        vec!["sync"],
        vec!["sync", "--status"],
        vec!["brief", "roll_gacha"],
    ] {
        let out = Command::new(kcli_bin())
            .args(["--repo"])
            .arg(&wt_dir)
            .args(&args)
            .output()
            .expect("run kcli in worktree");
        assert_eq!(
            out.status.code(),
            Some(EXIT_OK),
            "kcli {:?} failed in worktree:\nstderr={}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    assert!(wt_cfg.index_path().is_file());
    assert!(wt_cfg.lock_path().is_file());
    assert!(run_git(&main_repo, &["status", "--porcelain"])
        .trim()
        .is_empty());
    assert!(run_git(&wt_dir, &["status", "--porcelain"])
        .trim()
        .is_empty());

    // Relative gitdir: link inside a submodule-like directory also resolves cleanly
    let rel_mod = tmp.path().join("submod");
    let rel_target = tmp.path().join("shared-modules/submod");
    fs::create_dir_all(&rel_mod).unwrap();
    fs::create_dir_all(&rel_target).unwrap();
    fs::write(rel_mod.join(".git"), "gitdir: ../shared-modules/submod\n").unwrap();
    let rel_cfg = CompiledConfig::load_for_repo_root(&rel_mod).expect("load rel gitdir cfg");
    let rel_canon = rel_target.canonicalize().unwrap();
    assert_eq!(rel_cfg.index_path(), rel_canon.join("kcli/index.sqlite"));
    assert_eq!(rel_cfg.lock_path(), rel_canon.join("kcli/index.lock"));
}
