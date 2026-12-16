use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value as JsonValue;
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

fn write_file(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(full, content).expect("write file");
}

fn init_git_repo() -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    git(root, &["init", "-b", "main"]);
    git(root, &["config", "user.name", "kcli-test"]);
    git(root, &["config", "user.email", "kcli-test@example.com"]);
    dir
}

fn build_fixture_repo() -> TempDir {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "phase4-fixture"
okf_bundle = "knowledge"

[paths]
exclude = ["vendor/**", "secrets/**"]
strip_prefixes = ["src/"]

[roles.code]
entrypoint = ["handler/**"]
core = ["service/**"]
value = ["domain/**"]
test = ["tests/**"]

[roles.data]
master = ["mst_*"]
state = ["user_*"]

[history]
ticket_patterns = ['PROJ-\d+']
doc_only_globs = ["docs/**", "*.md"]

[[schemas]]
driver = "mysql"
dsn_env = "NONEXISTENT_PHASE4_DSN"
migrations_dir = "migrations"

[[docs]]
name = "spec"
glob = "docs/**/*.md"
"#,
    );

    // SQL migrations (offline DDL fallback -> triggers DB offline warning!)
    write_file(
        root,
        "migrations/001_pity.sql",
        r#"
CREATE TABLE mst_lotteries (
    id BIGINT PRIMARY KEY,
    close_at DATETIME NOT NULL,
    pity_limit INT NOT NULL COMMENT '天井交換必要ポイント',
    overflow_item_id BIGINT NOT NULL
) COMMENT='ガチャマスタ';

CREATE TABLE user_lottery_points (
    user_id BIGINT NOT NULL,
    lottery_id BIGINT NOT NULL,
    point INT NOT NULL,
    expired_at DATETIME NULL,
    PRIMARY KEY (user_id, lottery_id)
) COMMENT='所持天井ポイント';
"#,
    );

    // Product doc
    write_file(
        root,
        "docs/gacha_spec.md",
        r#"# Gacha Spec

## Pity Conversion
When a banner closes, unused exchange points are converted via `overflow_item_id` using `expire_exchange_points`.
"#,
    );

    // Excluded files that must NEVER surface
    write_file(
        root,
        "secrets/leak.rs",
        "pub fn secret_pity_trap() -> i32 { /* mst_lotteries */ 99 }\n",
    );

    // Ubiquitous logger utility (called by 6 distinct files -> crushed by Caller IDF)
    write_file(
        root,
        "src/util/logger.rs",
        r#"
pub fn emit_audit_log(tag: &str) {
    let _ = tag;
}
"#,
    );

    // Core business code + companion + entrypoint + test + helper callers
    write_file(
        root,
        "src/service/lottery_pity.rs",
        r#"
use crate::util::logger::emit_audit_log;
use crate::service::present_box::grant_system_mail;

pub fn expire_exchange_points(user_id: i64, pity_limit: i32) -> i32 {
    emit_audit_log("pity_expire");
    grant_system_mail(user_id, pity_limit);
    let converted = pity_limit * 2;
    converted + 1
}

pub fn pity_long_fn(n: i32) -> i32 {
    let mut acc = 0;
    let s1 = n + 1;
    let s2 = s1 + 1;
    let s3 = s2 + 1;
    let s4 = s3 + 1;
    let s5 = s4 + 1;
    let s6 = s5 + 1;
    let s7 = s6 + 1;
    let s8 = s7 + 1;
    let s9 = s8 + 1;
    let s10 = s9 + 1;
    let s11 = s10 + 1;
    let s12 = s11 + 1;
    let s13 = s12 + 1;
    let s14 = s13 + 1;
    let s15 = s14 + 1;
    let s16 = s15 + 1;
    let s17 = s16 + 1;
    let s18 = s17 + 1;
    let s19 = s18 + 1;
    let s20 = s19 + 1;
    let s21 = s20 + 1;
    let s22 = s21 + 1;
    let s23 = s22 + 1;
    let s24 = s23 + 1;
    let s25 = s24 + 1;
    let s26 = s25 + 1;
    let s27 = s26 + 1;
    let s28 = s27 + 1;
    let s29 = s28 + 1;
    let s30 = s29 + 1;
    let s31 = s30 + 1;
    let s32 = s31 + 1;
    let s33 = s32 + 1;
    let s34 = s33 + 1;
    let s35 = s34 + 1;
    let s36 = s35 + 1;
    let s37 = s36 + 1;
    let s38 = s37 + 1;
    let s39 = s38 + 1;
    let s40 = s39 + 1;
    let s41 = s40 + 1;
    let s42 = s41 + 1;
    let s43 = s42 + 1;
    let s44 = s43 + 1;
    let s45 = s44 + 1;
    let s46 = s45 + 1;
    let s47 = s46 + 1;
    let s48 = s47 + 1;
    let s49 = s48 + 1;
    let s50 = s49 + 1;
    if s50 > 0 {
        acc += s50;
    }
    for i in 0..3 {
        acc += i;
    }
    let s51 = acc + 1;
    let s52 = s51 + 1;
    let s53 = s52 + 1;
    let s54 = s53 + 1;
    let s55 = s54 + 1;
    let s56 = s55 + 1;
    let s57 = s56 + 1;
    let s58 = s57 + 1;
    let s59 = s58 + 1;
    let s60 = s59 + 1;
    let s61 = s60 + 1;
    let s62 = s61 + 1;
    let s63 = s62 + 1;
    let s64 = s63 + 1;
    let s65 = s64 + 1;
    let s66 = s65 + 1;
    let s67 = s66 + 1;
    let s68 = s67 + 1;
    let s69 = s68 + 1;
    let s70 = s69 + 1;
    let s71 = s70 + 1;
    let s72 = s71 + 1;
    let s73 = s72 + 1;
    let s74 = s73 + 1;
    let s75 = s74 + 1;
    let s76 = s75 + 1;
    let s77 = s76 + 1;
    let s78 = s77 + 1;
    let s79 = s78 + 1;
    let s80 = s79 + 1;
    // GREP_NEEDLE_LINE
    if s80 > 100 {
        return s80;
    }
    s80
}
"#,
    );

    write_file(
        root,
        "src/service/present_box.rs",
        r#"
use crate::util::logger::emit_audit_log;

pub fn grant_system_mail(user_id: i64, amount: i32) -> bool {
    emit_audit_log("grant_mail");
    user_id > 0 && amount > 0
}
"#,
    );

    write_file(
        root,
        "src/handler/lottery_batch.rs",
        r#"
use crate::service::lottery_pity::expire_exchange_points;
use crate::util::logger::emit_audit_log;

pub fn run_expire_batch() -> i32 {
    emit_audit_log("batch");
    expire_exchange_points(1, 300)
}
"#,
    );

    write_file(
        root,
        "src/domain/pity_types.rs",
        r#"
pub struct PityConfig {
    pub pity_limit: i32,
    pub overflow_item_id: i64,
}
"#,
    );

    // Extra callers calling `emit_audit_log` so Caller IDF strongly penalizes `emit_audit_log`
    for i in 1..=5 {
        write_file(
            root,
            &format!("src/misc/mod_{i}.rs"),
            &format!(
                "use crate::util::logger::emit_audit_log;\npub fn mod_{i}_fn() {{ emit_audit_log(\"m{i}\"); }}\n"
            ),
        );
    }

    // Test file (role = test)
    write_file(
        root,
        "tests/pity_spec_test.rs",
        r#"
pub fn test_pity_conversion() {
    // tests mst_lotteries
}
"#,
    );

    git(root, &["add", "."]);
    git_with_date(
        root,
        &[
            "commit",
            "-m",
            "PROJ-100 implement gacha pity exchange baseline",
        ],
        "2026-01-01T10:00:00Z",
    );

    // Commit multiple substantive tickets altering `expire_exchange_points` + `grant_system_mail` + `emit_audit_log`
    // so co-change (`>=3` and `>=50%`) and PMI (`ceiling` / `天井` -> `pity`) trigger cleanly!
    for (idx, (tid, date, subj)) in [
        (
            "PROJ-200",
            "2026-01-05T10:00:00Z",
            "PROJ-200 天井交換ポイントの有効期限ロジック拡張",
        ),
        (
            "PROJ-201",
            "2026-01-06T10:00:00Z",
            "PROJ-201 天井配布処理のプレゼント送信強化",
        ),
        (
            "PROJ-202",
            "2026-01-07T10:00:00Z",
            "PROJ-202 天井リセット時の期限変換調整",
        ),
        (
            "PROJ-203",
            "2026-01-08T10:00:00Z",
            "PROJ-203 天井報酬上限チェックとメール通知",
        ),
    ]
    .iter()
    .enumerate()
    {
        write_file(
            root,
            "src/service/lottery_pity.rs",
            &fs::read_to_string(root.join("src/service/lottery_pity.rs"))
                .unwrap()
                .replace("converted + 1", &format!("converted + {}", idx + 2))
                .replace(
                    &format!("converted + {}", idx + 1),
                    &format!("converted + {}", idx + 2),
                ),
        );
        write_file(
            root,
            "src/service/present_box.rs",
            &format!(
                "use crate::util::logger::emit_audit_log;\n\npub fn grant_system_mail(user_id: i64, amount: i32) -> bool {{\n    emit_audit_log(\"grant_mail\");\n    user_id > 0 && amount >= {}\n}}\n",
                idx + 1
            ),
        );
        write_file(
            root,
            "src/util/logger.rs",
            &format!(
                "pub fn emit_audit_log(tag: &str) {{\n    let _v = {};\n    let _ = tag;\n}}\n",
                idx + 10
            ),
        );
        git(root, &["add", "src/"]);
        git_with_date(root, &["commit", "-m", subj], date);

        if *tid == "PROJ-201" {
            // Tag v1 snapshot cleanly for `--ref` testing
            git(root, &["tag", "v1_snap"]);
        }
    }

    // Add one Core heavy ticket (PROJ-300 with big LOC change) and one Recent lightweight ticket (PROJ-400)
    // Plus a multi-commit ticket (PROJ-500) with substantive code commits and a doc_only commit for compare mode!
    let mut extra_lines = String::new();
    for k in 0..45 {
        extra_lines.push_str(&format!("    let _ext_{k} = user_id + {k};\n"));
    }
    let updated_pity = format!(
        "use crate::util::logger::emit_audit_log;\nuse crate::service::present_box::grant_system_mail;\n\npub fn expire_exchange_points(user_id: i64, pity_limit: i32) -> i32 {{\n    emit_audit_log(\"pity_expire\");\n    grant_system_mail(user_id, pity_limit);\n{extra_lines}    pity_limit * 3\n}}\n"
    ) + &fs::read_to_string(root.join("src/service/lottery_pity.rs"))
        .unwrap()
        .split("pub fn pity_long_fn")
        .nth(1)
        .map(|s| format!("\npub fn pity_long_fn{s}"))
        .unwrap();
    write_file(root, "src/service/lottery_pity.rs", &updated_pity);
    // Also expand docs/gacha_spec.md AFTER v1_snap so `--ref v1_snap` doc tests prove snapshot isolation
    let old_doc = fs::read_to_string(root.join("docs/gacha_spec.md")).unwrap();
    write_file(
        root,
        "docs/gacha_spec.md",
        &format!(
            "{old_doc}\n## Post Snapshot Rule\nAdded POST_SNAPSHOT_ONLY_DOC_TOKEN after v1_snap.\n"
        ),
    );
    git(
        root,
        &["add", "src/service/lottery_pity.rs", "docs/gacha_spec.md"],
    );
    git_with_date(
        root,
        &["commit", "-m", "PROJ-300 天井交換ルール抜本刷新"],
        "2026-01-10T10:00:00Z",
    );

    // Recent lightweight ticket touching handler & docs (PROJ-400)
    write_file(
        root,
        "src/handler/lottery_batch.rs",
        "use crate::service::lottery_pity::expire_exchange_points;\nuse crate::util::logger::emit_audit_log;\n\npub fn run_expire_batch() -> i32 {\n    emit_audit_log(\"batch_v2\");\n    expire_exchange_points(1, 300)\n}\n",
    );
    git(root, &["add", "src/handler/lottery_batch.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-400 直近の天井バッチ起動修正"],
        "2026-02-01T10:00:00Z",
    );

    // Multi-commit ticket PROJ-500: substantive code commit first, doc_only second, symbol-only bonus_cap third
    write_file(
        root,
        "src/domain/pity_types.rs",
        "pub struct PityConfig {\n    pub pity_limit: i32,\n    pub overflow_item_id: i64,\n    pub grace_seconds: i64,\n}\n\npub fn validate_grace(g: i64) -> bool {\n    g >= 0\n}\n",
    );
    git(root, &["add", "src/domain/pity_types.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "[PROJ-500] core: add grace seconds config"],
        "2026-02-02T10:00:00Z",
    );

    write_file(
        root,
        "docs/pity_notes.md",
        "# Pity Notes\nUpdated release note for PROJ-500.\n",
    );
    git(root, &["add", "docs/pity_notes.md"]);
    git_with_date(
        root,
        &["commit", "-m", "[PROJ-500] docs: update pity notes"],
        "2026-02-03T10:00:00Z",
    );

    write_file(
        root,
        "src/domain/pity_types.rs",
        "pub struct PityConfig {\n    pub pity_limit: i32,\n    pub overflow_item_id: i64,\n    pub grace_seconds: i64,\n    pub max_overflow: i32,\n}\n\npub fn validate_grace(g: i64) -> bool {\n    g >= 0 && g < 3600\n}\n\npub fn bonus_cap(x: i32) -> i32 {\n    x.min(999)\n}\n",
    );
    git(root, &["add", "src/domain/pity_types.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "[PROJ-500] core: add overflow helper"],
        "2026-02-04T10:00:00Z",
    );

    // Add 45 unrelated background tickets (PROJ-901..945) so N/df >= 5.66 and PMI(天井, pity/expire) >= 2.5 cleanly
    for n in 1..=45 {
        let mod_idx = n % 14;
        write_file(
            root,
            &format!("src/misc/mod_{mod_idx}.rs"),
            &format!(
                "use crate::util::logger::emit_audit_log;\npub fn mod_{mod_idx}_fn() {{ emit_audit_log(\"m{mod_idx}_{n}\"); }}\npub fn unrelated_job_{n}() -> i32 {{ {n} }}\n"
            ),
        );
        git(root, &["add", "src/misc/"]);
        git_with_date(
            root,
            &[
                "commit",
                "-m",
                &format!("PROJ-{} 雑務ジョブ調整 #{n}", 900 + n),
            ],
            &format!("2025-12-{:02}T10:00:00Z", (n % 28) + 1),
        );
    }

    // Sync repository cleanly first, then write OKF concepts anchored cleanly
    let sync = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync"])
        .output()
        .expect("sync");
    assert_eq!(sync.status.code(), Some(0));

    // Write OKF concept linking expire_exchange_points and mst_lotteries + aliases
    let kb_w = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "features/gacha-pity",
            "--type",
            "Feature",
            "--title",
            "Gacha Pity Specification",
            "--desc",
            "Converts leftover pity points into overflow items at close.",
            "--aliases",
            "天井,pity_exchange",
            "--source",
            "expire=code://service/lottery_pity.rs#expire_exchange_points",
            "--source",
            "mst=db://mst_lotteries#id,pity_limit,overflow_item_id",
            "--body",
            "Calls `expire_exchange_points`[^expire] and reads `mst_lotteries`[^mst].",
        ])
        .output()
        .expect("kb write");
    assert_eq!(
        kb_w.status.code(),
        Some(0),
        "kb write failed: {}",
        String::from_utf8_lossy(&kb_w.stderr)
    );
    let kb_v = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "verify", "features/gacha-pity", "--by", "human:alice"])
        .output()
        .expect("kb verify");
    assert_eq!(kb_v.status.code(), Some(0));

    // Sync once more so PMI + OKF FTS are up to date cleanly
    let sync2 = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync", "--full"])
        .output()
        .expect("sync full");
    assert_eq!(sync2.status.code(), Some(0));

    dir
}

#[test]
fn test_kcli_brief_vertical_slice_idf_cochange_pmi_db_fallback_and_budget() {
    let dir = build_fixture_repo();
    let root = dir.path();

    // 1. Run `kcli brief 天井` -> expands OKF alias (`pity_exchange`) + PMI identifiers (`expire`, `pity`, etc.)
    let out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["brief", "天井"])
        .output()
        .expect("brief");
    assert_eq!(out.status.code(), Some(0));
    let txt = String::from_utf8_lossy(&out.stdout);
    let line_count = txt.lines().count();
    assert!(
        line_count <= 80,
        "brief default output must stay within <=80 lines budget (got {line_count}):\n{txt}"
    );
    assert!(
        txt.contains("expanded:"),
        "expected expansion header:\n{txt}"
    );
    assert!(
        txt.contains("[FRESH|human_verified] features/gacha-pity"),
        "expected fresh human-verified OKF badge:\n{txt}"
    );
    assert!(
        txt.contains("[entrypoint]") && txt.contains("handler/lottery_batch.rs"),
        "expected entrypoint handler shortened via strip_prefixes:\n{txt}"
    );
    assert!(
        txt.contains("expire_exchange_points"),
        "expected core symbol expire_exchange_points:\n{txt}"
    );
    assert!(
        txt.contains("co-changed"),
        "expected co-change companion annotation:\n{txt}"
    );
    assert!(
        !txt.contains("pity_spec_test.rs"),
        "test file should be excluded from primary code slots:\n{txt}"
    );
    assert!(
        !txt.contains("secret_pity_trap"),
        "excluded paths must never appear in brief:\n{txt}"
    );
    // Caller IDF check: `emit_audit_log` called by 6 files should rank below `expire_exchange_points`
    let pos_expire = txt.find("expire_exchange_points").expect("expire present");
    if let Some(pos_logger) = txt.find("emit_audit_log") {
        assert!(
            pos_expire < pos_logger,
            "Caller IDF must rank core expire_exchange_points before ubiquitous emit_audit_log:\n{txt}"
        );
    }
    assert!(
        txt.contains("[warn: DB offline, showing migration DDL]") && txt.contains("mst_lotteries"),
        "expected DB offline fallback warning and mst_lotteries table:\n{txt}"
    );
    assert!(
        txt.contains("[core  ] PROJ-300") && txt.contains("[recent] PROJ-400"),
        "expected Core (PROJ-300 high LOC) vs Recent (PROJ-400) split:\n{txt}"
    );
    assert!(
        txt.contains("Next: `kcli inspect"),
        "expected Next inspect affordance at bottom:\n{txt}"
    );

    // 1b. Non-exact JSON confirms both alias and PMI co-occurrence expansion fired cleanly
    let exp_json_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["brief", "天井", "--json"])
        .output()
        .expect("brief --json");
    assert_eq!(exp_json_out.status.code(), Some(0));
    let exp_json: JsonValue = serde_json::from_slice(&exp_json_out.stdout).expect("valid json");
    assert!(!exp_json["expanded_aliases"].as_array().unwrap().is_empty());
    assert!(
        !exp_json["expanded_pmi"].as_array().unwrap().is_empty(),
        "expected non-empty expanded_pmi in brief --json: {exp_json}"
    );

    // 2. `--exact` disables alias & PMI expansion
    let exact_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["brief", "天井", "--exact", "--json"])
        .output()
        .expect("brief --exact --json");
    assert_eq!(exact_out.status.code(), Some(0));
    let exact_json: JsonValue = serde_json::from_slice(&exact_out.stdout).expect("valid json");
    assert_eq!(exact_json["exact"], JsonValue::Bool(true));
    assert!(exact_json["expanded_aliases"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(exact_json["expanded_pmi"].as_array().unwrap().is_empty());

    // 3. `=word` boundary match + `--ref v1_snap` RO safety
    let ref_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["brief", "=expire_exchange_points", "--ref", "v1_snap"])
        .output()
        .expect("brief --ref");
    assert_eq!(ref_out.status.code(), Some(0));
    let ref_txt = String::from_utf8_lossy(&ref_out.stdout);
    assert!(ref_txt.contains("@ v1_snap"));

    // 4. Zero hits exits cleanly with code 0 + helpful Next guidance
    let zero_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["brief", "nonexistent_zxcv_symbol_xyz"])
        .output()
        .expect("brief zero hits");
    assert_eq!(zero_out.status.code(), Some(0));
    let zero_txt = String::from_utf8_lossy(&zero_out.stdout);
    assert!(zero_txt.contains("Next: `kcli find --in refs --part"));

    // 5. `//` multi-query is rejected cleanly by `kcli brief` (exit 2)
    let multi_bad = Command::new(kcli_bin())
        .current_dir(root)
        .args(["brief", "天井 // pity"])
        .output()
        .expect("brief // rejection");
    assert_eq!(multi_bad.status.code(), Some(2));

    // 6. Stale OKF anchor shows `[STALE: [^expire] modified by PROJ-700 ...]` instead of generic STALE-ANCHOR fallback
    let pity_src = fs::read_to_string(root.join("src/service/lottery_pity.rs")).unwrap();
    write_file(
        root,
        "src/service/lottery_pity.rs",
        &pity_src.replace("pity_limit * 3", "pity_limit * 77"),
    );
    git(root, &["add", "src/service/lottery_pity.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-700 break pity anchor"],
        "2026-02-10T10:00:00Z",
    );
    let sync3 = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync"])
        .output()
        .expect("sync stale");
    assert_eq!(sync3.status.code(), Some(0));

    let stale_brief = Command::new(kcli_bin())
        .current_dir(root)
        .args(["brief", "天井"])
        .output()
        .expect("brief stale okf");
    assert_eq!(stale_brief.status.code(), Some(0));
    let stale_txt = String::from_utf8_lossy(&stale_brief.stdout);
    assert!(
        stale_txt.contains("STALE: [^expire] modified by PROJ-700 (")
            && stale_txt.contains(") (human_verified)"),
        "expected detailed STALE-ANCHOR badge citing [^expire] and balanced parens for PROJ-700:\n{stale_txt}"
    );
}

#[test]
fn test_kcli_inspect_resolver_callgraph_blame_why_uncommitted_compare_and_suggestions() {
    let dir = build_fixture_repo();
    let root = dir.path();

    // 1. Multi-target heterogeneous inspect: OKF + Symbol + DB Table + Single Ticket + File Range + File Outline
    let out = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "inspect",
            "features/gacha-pity",
            "service/lottery_pity.rs::expire_exchange_points",
            "mst_lotteries",
            "PROJ-300",
            "domain/pity_types.rs:1-4",
            "handler/lottery_batch.rs",
        ])
        .output()
        .expect("multi-target inspect");
    assert_eq!(out.status.code(), Some(0));
    let txt = String::from_utf8_lossy(&out.stdout);
    assert!(txt.contains("=== OKF: features/gacha-pity"));
    assert!(txt.contains("=== SYMBOL: service/lottery_pity.rs :: expire_exchange_points"));
    assert!(
        txt.contains("callers (1-hop):")
            && txt.contains("handler/lottery_batch.rs :: run_expire_batch"),
        "expected entrypoint caller on 1-hop callers:\n{txt}"
    );
    assert!(
        txt.contains("callees (1-hop):") && txt.contains("grant_system_mail"),
        "expected grant_system_mail in 1-hop callees:\n{txt}"
    );
    assert!(
        txt.contains("okf: features/gacha-pity"),
        "expected reverse OKF lookup on symbol:\n{txt}"
    );
    assert!(
        txt.contains("blame:") && txt.contains("PROJ-"),
        "expected blame summary:\n{txt}"
    );
    assert!(txt.contains("=== DB TABLE: mst_lotteries [master | ddl_fallback]"));
    assert!(txt.contains("pity_limit"));
    assert!(txt.contains("=== TICKET: PROJ-300"));
    assert!(txt.contains("=== FILE RANGE: domain/pity_types.rs:1-4"));
    assert!(txt.contains("=== FILE OUTLINE: handler/lottery_batch.rs"));
    assert!(txt.contains("run_expire_batch"));

    // 2. Symbol > 80 lines truncation vs `--full` vs `--grep`
    let trunc_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "pity_long_fn"])
        .output()
        .expect("inspect long fn truncated");
    assert_eq!(trunc_out.status.code(), Some(0));
    let trunc_txt = String::from_utf8_lossy(&trunc_out.stdout);
    assert!(
        trunc_txt.contains("structural summary"),
        "expected >80 line symbol to be truncated with structural summary:\n{trunc_txt}"
    );
    assert!(!trunc_txt.contains("GREP_NEEDLE_LINE"));

    let full_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "pity_long_fn", "--full"])
        .output()
        .expect("inspect long fn --full");
    assert_eq!(full_out.status.code(), Some(0));
    let full_txt = String::from_utf8_lossy(&full_out.stdout);
    assert!(!full_txt.contains("structural summary"));
    assert!(full_txt.contains("GREP_NEEDLE_LINE"));

    let grep_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "pity_long_fn", "--grep", "GREP_NEEDLE_LINE"])
        .output()
        .expect("inspect long fn --grep");
    assert_eq!(grep_out.status.code(), Some(0));
    let grep_txt = String::from_utf8_lossy(&grep_out.stdout);
    assert!(grep_txt.contains("GREP_NEEDLE_LINE"));
    assert!(grep_txt.contains("let s80 = s79 + 1;")); // -2 context line!

    // 3. Uncommitted edit in worktree -> UNCOMMITTED in blame + `--why` detailed blame
    let orig_pity = fs::read_to_string(root.join("src/service/lottery_pity.rs")).unwrap();
    fs::write(
        root.join("src/service/lottery_pity.rs"),
        orig_pity.replace("pity_limit * 3", "pity_limit * 99"),
    )
    .unwrap();
    let why_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "expire_exchange_points", "--why"])
        .output()
        .expect("inspect --why uncommitted");
    assert_eq!(why_out.status.code(), Some(0));
    let why_txt = String::from_utf8_lossy(&why_out.stdout);
    assert!(
        why_txt.contains("UNCOMMITTED (1 lines)"),
        "expected UNCOMMITTED line count in blame:\n{why_txt}"
    );
    assert!(
        why_txt.contains("blame_why_commits:") && why_txt.contains("blame_why_tickets:"),
        "expected --why commits and ticket summary:\n{why_txt}"
    );
    fs::write(root.join("src/service/lottery_pity.rs"), &orig_pity).unwrap();

    // 4. Multi-ticket comparison mode (omits doc_only commit and strips common "[PROJ-500] " prefix!)
    let cmp_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "PROJ-500", "PROJ-300"])
        .output()
        .expect("inspect multi-ticket compare");
    assert_eq!(cmp_out.status.code(), Some(0));
    let cmp_txt = String::from_utf8_lossy(&cmp_out.stdout);
    assert!(
        cmp_txt.contains("=== COMPARE: PROJ-500") && cmp_txt.contains("=== COMPARE: PROJ-300"),
        "expected COMPARE headers for >=2 tickets:\n{cmp_txt}"
    );
    assert!(
        cmp_txt.contains("compressed: doc_only=1"),
        "expected doc_only=1 omitted in compare mode:\n{cmp_txt}"
    );
    assert!(
        !cmp_txt.contains("docs: update pity notes"),
        "doc_only commit must not be listed in compare commits:\n{cmp_txt}"
    );
    assert!(
        cmp_txt.contains(") grace seconds config [")
            && cmp_txt.contains(") overflow helper [")
            && !cmp_txt.contains(") [PROJ-500]"),
        "common [PROJ-500] subject prefix should be stripped in compare mode:\n{cmp_txt}"
    );

    // 5. Explicit prefixes (`commit:`, `doc:`), container `[def]` refs, `--ref v1_snap`, and top-5 suggestions on miss
    let head_sha7 = git(root, &["rev-parse", "--short=7", "HEAD"]);
    let pref_out = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "inspect",
            &format!("commit:{head_sha7}"),
            "doc:docs/gacha_spec.md#pity-conversion",
            "sym:PityConfig",
            "expire_exchange_poin",
        ])
        .output()
        .expect("inspect explicit prefixes and miss");
    assert_eq!(pref_out.status.code(), Some(0));
    let pref_txt = String::from_utf8_lossy(&pref_out.stdout);
    assert!(pref_txt.contains("=== COMMIT:"));
    assert!(pref_txt.contains("=== DOC SECTION:"));
    assert!(
        pref_txt.contains("=== SYMBOL: domain/pity_types.rs :: PityConfig (container")
            && pref_txt.contains("[def]"),
        "expected container members and [def] ref marker:\n{pref_txt}"
    );
    assert!(
        pref_txt.contains("=== NOT FOUND: expire_exchange_poin")
            && pref_txt.contains("did you mean:")
            && pref_txt.contains("expire_exchange_points"),
        "expected typo suggestion for expire_exchange_poin:\n{pref_txt}"
    );
    assert!(!pref_txt.contains("secret_pity_trap"));

    // 6. Doc inspection at `--ref v1_snap` reads historical tree, not post-snapshot edits
    let post_doc = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "doc:docs/gacha_spec.md#post-snapshot-rule"])
        .output()
        .expect("inspect post-snapshot doc in worktree");
    assert_eq!(post_doc.status.code(), Some(0));
    let post_doc_txt = String::from_utf8_lossy(&post_doc.stdout);
    assert!(
        post_doc_txt.contains("=== DOC SECTION:")
            && post_doc_txt.contains("POST_SNAPSHOT_ONLY_DOC_TOKEN"),
        "expected post-snapshot doc section in worktree:\n{post_doc_txt}"
    );

    let ref_post_doc = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "inspect",
            "doc:docs/gacha_spec.md#post-snapshot-rule",
            "--ref",
            "v1_snap",
        ])
        .output()
        .expect("inspect post-snapshot doc at v1_snap");
    assert_eq!(ref_post_doc.status.code(), Some(0));
    let ref_post_doc_txt = String::from_utf8_lossy(&ref_post_doc.stdout);
    assert!(
        ref_post_doc_txt.contains("=== NOT FOUND: doc:docs/gacha_spec.md#post-snapshot-rule"),
        "v1_snap must not see post-snapshot doc section:\n{ref_post_doc_txt}"
    );

    let ref_pre_doc = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "inspect",
            "doc:docs/gacha_spec.md#pity-conversion",
            "--ref",
            "v1_snap",
        ])
        .output()
        .expect("inspect pre-snapshot doc at v1_snap");
    assert_eq!(ref_pre_doc.status.code(), Some(0));
    let ref_pre_doc_txt = String::from_utf8_lossy(&ref_pre_doc.stdout);
    assert!(
        ref_pre_doc_txt.contains("=== DOC SECTION:")
            && !ref_pre_doc_txt.contains("POST_SNAPSHOT_ONLY_DOC_TOKEN"),
        "expected pre-snapshot doc section at v1_snap:\n{ref_pre_doc_txt}"
    );

    // 7. Ambiguous file basename preserves queried name in header
    write_file(root, "src/a/dup_target.rs", "pub fn dup_a() {}\n");
    write_file(root, "src/b/dup_target.rs", "pub fn dup_b() {}\n");
    let ambig_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "dup_target.rs"])
        .output()
        .expect("inspect ambiguous file");
    assert_eq!(ambig_out.status.code(), Some(0));
    let ambig_txt = String::from_utf8_lossy(&ambig_out.stdout);
    assert!(
        ambig_txt.contains("=== AMBIGUOUS FILE: dup_target.rs (2 matches) ==="),
        "expected queried target name in AMBIGUOUS FILE header:\n{ambig_txt}"
    );

    // 8. Per-source OKF staleness highlights stale source with (STALE-ANCHOR) while keeping fresh sources (FRESH)
    fs::write(
        root.join("src/service/lottery_pity.rs"),
        orig_pity.replace("pity_limit * 3", "pity_limit * 88"),
    )
    .unwrap();
    let stale_insp = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "features/gacha-pity"])
        .output()
        .expect("inspect stale OKF");
    assert_eq!(stale_insp.status.code(), Some(0));
    let stale_insp_txt = String::from_utf8_lossy(&stale_insp.stdout);
    assert!(
        stale_insp_txt.contains("[STALE (1 issues)|human_verified]")
            && stale_insp_txt.contains("[expire]")
            && stale_insp_txt.contains("(STALE-ANCHOR)")
            && stale_insp_txt.contains("[mst]")
            && stale_insp_txt.contains("(FRESH)"),
        "expected per-source STALE-ANCHOR on expire and FRESH on mst:\n{stale_insp_txt}"
    );
}

#[test]
fn test_kcli_find_all_axes_dedup_agg_funcs_since_not_and_refs_3stages() {
    let dir = build_fixture_repo();
    let root = dir.path();

    // 1. Omitted `--in` prints cross-axis summary across all 6 axes
    let cross = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "pity"])
        .output()
        .expect("find cross-axis");
    assert_eq!(cross.status.code(), Some(0));
    let cross_txt = String::from_utf8_lossy(&cross.stdout);
    for hdr in [
        "[tickets]",
        "[refs]",
        "[symbols]",
        "[db]",
        "[docs]",
        "[okf]",
    ] {
        assert!(
            cross_txt.contains(hdr),
            "cross-axis output missing {hdr}:\n{cross_txt}"
        );
    }

    // 2. `//` multi-query deduplication on `--in tickets`
    let multi = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "tickets", "天井", "//", "pity_exchange"])
        .output()
        .expect("find multi //");
    assert_eq!(multi.status.code(), Some(0));
    let multi_txt = String::from_utf8_lossy(&multi.stdout);
    assert!(
        multi_txt.contains("Already shown:"),
        "second sub-query should deduplicate previously shown tickets:\n{multi_txt}"
    );

    // 2b. With `-n 1`, only the 1 rendered ticket (PROJ-300) is marked `Already shown`; truncated Q1 match (PROJ-200) renders details in Query 2
    let multi_n1 = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "find",
            "--in",
            "tickets",
            "-n",
            "1",
            "交換",
            "//",
            "抜本刷新|交換ポイント",
            "--json",
        ])
        .output()
        .expect("find multi // -n 1 --json");
    assert_eq!(multi_n1.status.code(), Some(0));
    let multi_j: JsonValue = serde_json::from_slice(&multi_n1.stdout).expect("valid json");
    let sq = multi_j["sub_queries"].as_array().unwrap();
    assert_eq!(sq.len(), 2);
    let q1_shown = sq[0]["result"]["shown"].as_array().unwrap();
    let q2_shown = sq[1]["result"]["shown"].as_array().unwrap();
    let q2_already = sq[1]["already_shown_ids"].as_array().unwrap();
    assert_eq!(q1_shown.len(), 1);
    assert_eq!(q1_shown[0]["ticket_id"], "PROJ-300");
    assert_eq!(q2_already.len(), 1);
    assert_eq!(q2_already[0], "PROJ-300");
    assert_eq!(q2_shown.len(), 1);
    assert_eq!(q2_shown[0]["ticket_id"], "PROJ-200");

    // 2c. Cross-axis `//` preserves `already_shown_ids` instead of discarding them
    let cross_multi = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "pity", "//", "gacha"])
        .output()
        .expect("find cross //");
    assert_eq!(cross_multi.status.code(), Some(0));
    let cross_m_txt = String::from_utf8_lossy(&cross_multi.stdout);
    assert!(
        cross_m_txt.contains("Already shown:"),
        "cross-axis // must surface already_shown_ids:\n{cross_m_txt}"
    );

    // 2d. `--in refs -n 2` when `4 <= total_hits <= 15` respects `-n 2` and only marks those 2 as `Already shown`
    let refs_n2 = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "find",
            "--in",
            "refs",
            "-n",
            "2",
            "expire_exchange_points // expire_exchange_points",
            "--json",
        ])
        .output()
        .expect("find refs -n 2 // --json");
    assert_eq!(refs_n2.status.code(), Some(0));
    let refs_j: JsonValue = serde_json::from_slice(&refs_n2.stdout).expect("json");
    let rsq = refs_j["sub_queries"].as_array().unwrap();
    let r1_lines = rsq[0]["result"]["line_hits"].as_array().unwrap();
    let r2_lines = rsq[1]["result"]["line_hits"].as_array().unwrap();
    let r2_already = rsq[1]["already_shown_ids"].as_array().unwrap();
    assert_eq!(r1_lines.len(), 2);
    assert_eq!(r2_already.len(), 2);
    assert!(
        !r2_lines.is_empty(),
        "truncated refs hits beyond -n 2 must still render in Q2"
    );

    // 3. `--in tickets` dense format, `--funcs` notification, `--since`, `--not`, `--no-files`, `Remaining (K):`
    let no_funcs = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "tickets", "bonus_cap"])
        .output()
        .expect("find tickets without --funcs");
    assert_eq!(no_funcs.status.code(), Some(0));
    let no_funcs_txt = String::from_utf8_lossy(&no_funcs.stdout);
    assert!(
        no_funcs_txt.contains("(0 hits)") && no_funcs_txt.contains("(+1 hits with --funcs)"),
        "expected (+1 hits with --funcs) notice when commit only matched via changed symbol:\n{no_funcs_txt}"
    );

    let with_funcs = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "tickets", "--funcs", "bonus_cap"])
        .output()
        .expect("find tickets --funcs");
    assert_eq!(with_funcs.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&with_funcs.stdout).contains("PROJ-500"));

    // `--since` and `--not` and `-n 2` `Remaining (K):`
    let filtered = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "find",
            "--in",
            "tickets",
            "天井",
            "--since",
            "2026-01-07",
            "--not",
            "抜本刷新",
            "-n",
            "1",
        ])
        .output()
        .expect("find --since --not -n 1");
    assert_eq!(filtered.status.code(), Some(0));
    let filt_txt = String::from_utf8_lossy(&filtered.stdout);
    assert!(!filt_txt.contains("PROJ-300")); // excluded by --not
    assert!(!filt_txt.contains("PROJ-200")); // excluded by --since
    assert!(filt_txt.contains("Remaining (2):")); // 2 of 3 post-2026-01-07 non-300 tickets remain

    // `--no-files` hides path-only matches (`src/handler/lottery_batch.rs`)
    let no_files_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "tickets", "--no-files", "lottery_batch"])
        .output()
        .expect("find --no-files");
    assert_eq!(no_files_out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&no_files_out.stdout).contains("(0 hits)"));

    // 4. `--in tickets --agg` hotspot aggregation
    let agg_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "tickets", "--agg", "天井"])
        .output()
        .expect("find --agg");
    assert_eq!(agg_out.status.code(), Some(0));
    let agg_txt = String::from_utf8_lossy(&agg_out.stdout);
    assert!(agg_txt.contains("Top Changed Files:"));
    assert!(agg_txt.contains("service/lottery_pity.rs"));
    assert!(agg_txt.contains("Top Changed Functions:"));
    assert!(agg_txt.contains("expire_exchange_points"));
    assert!(agg_txt.contains("Co-changed File Pairs:"));
    assert!(agg_txt.contains("service/present_box.rs"));

    // 5. `--in refs` 3 stages + `--part` + `--lines` + `-i` + `--ref` + `[paths].exclude`
    // Create extra file for Stage 2 (20 hits) and Stage 3 (160 hits)
    write_file(
        root,
        "src/refs_test.rs",
        &format!(
            "pub fn stage2_caller() {{\n{}\n}}\npub fn stage3_caller() {{\n{}\n}}\n",
            "    let _ = REF_STAGE_TWO;\n".repeat(20),
            "    let _ = REF_STAGE_THREE;\n".repeat(160),
        ),
    );
    git(root, &["add", "src/refs_test.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-600 add ref stages"],
        "2026-02-05T10:00:00Z",
    );

    // Excluded secret marker
    write_file(
        root,
        "secrets/leak2.rs",
        "pub fn hidden() { let _ = REF_STAGE_TWO; }\n",
    );

    let r1 = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "expire_exchange_points"])
        .output()
        .expect("refs stage 1");
    assert_eq!(r1.status.code(), Some(0));
    let r1_txt = String::from_utf8_lossy(&r1.stdout);
    assert!(
        r1_txt.contains("mode=lines"),
        "expected stage 1 lines:\n{r1_txt}"
    );
    assert!(!r1_txt.contains("secrets/"));

    let r2 = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "REF_STAGE_TWO"])
        .output()
        .expect("refs stage 2");
    assert_eq!(r2.status.code(), Some(0));
    let r2_txt = String::from_utf8_lossy(&r2.stdout);
    assert!(
        r2_txt.contains("mode=locs") && r2_txt.contains("stage2_caller("),
        "expected stage 2 locs:\n{r2_txt}"
    );
    assert!(!r2_txt.contains("secrets/"));

    let r2_lines = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "find",
            "--in",
            "refs",
            "REF_STAGE_TWO",
            "--lines",
            "-n",
            "5",
        ])
        .output()
        .expect("refs stage 2 --lines");
    assert_eq!(r2_lines.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&r2_lines.stdout).contains("mode=lines"));

    let r3 = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "REF_STAGE_THREE"])
        .output()
        .expect("refs stage 3");
    assert_eq!(r3.status.code(), Some(0));
    let r3_txt = String::from_utf8_lossy(&r3.stdout);
    assert!(
        r3_txt.contains("mode=counts") && r3_txt.contains("stage3_caller×160"),
        "expected stage 3 counts:\n{r3_txt}"
    );

    // `--part` and `-i`
    let part_i = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "--part", "-i", "ref_stage_two"])
        .output()
        .expect("refs --part -i");
    assert_eq!(part_i.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&part_i.stdout).contains("20 hits"));

    // `--in refs --ref v1_snap` should NOT see REF_STAGE_TWO added after v1_snap
    let ref_old = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "REF_STAGE_TWO", "--ref", "v1_snap"])
        .output()
        .expect("refs --ref v1_snap");
    assert_eq!(ref_old.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&ref_old.stdout).contains("0 hits"));

    // 6. `--in symbols`, `db`, `docs`, `okf` + invalid flags exit 2
    for (axis, term, expect) in [
        ("symbols", "grant_system_mail", "grant_system_mail"),
        ("db", "mst_lotteries", "mst_lotteries"),
        ("docs", "overflow_item_id", "Pity Conversion"),
        ("okf", "Gacha Pity", "features/gacha-pity"),
    ] {
        let a_out = Command::new(kcli_bin())
            .current_dir(root)
            .args(["find", "--in", axis, term])
            .output()
            .expect("find axis");
        assert_eq!(a_out.status.code(), Some(0));
        assert!(
            String::from_utf8_lossy(&a_out.stdout).contains(expect),
            "axis {axis} expected `{expect}`, got:\n{}",
            String::from_utf8_lossy(&a_out.stdout)
        );
    }

    // 6b. `--in docs --ref v1_snap` reads historical docs cleanly
    let docs_wt = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "docs", "POST_SNAPSHOT_ONLY_DOC_TOKEN"])
        .output()
        .expect("find docs worktree");
    assert_eq!(docs_wt.status.code(), Some(0));
    let docs_wt_txt = String::from_utf8_lossy(&docs_wt.stdout);
    assert!(
        docs_wt_txt.contains("Post Snapshot Rule"),
        "expected post-snapshot heading in worktree docs search:\n{docs_wt_txt}"
    );

    let docs_ref_post = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "find",
            "--in",
            "docs",
            "POST_SNAPSHOT_ONLY_DOC_TOKEN",
            "--ref",
            "v1_snap",
        ])
        .output()
        .expect("find docs post token at v1_snap");
    assert_eq!(docs_ref_post.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&docs_ref_post.stdout).contains("(0 hits)"),
        "v1_snap docs search must not match post-snapshot doc token"
    );

    let docs_ref_pre = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "find",
            "--in",
            "docs",
            "overflow_item_id",
            "--ref",
            "v1_snap",
        ])
        .output()
        .expect("find docs pre token at v1_snap");
    assert_eq!(docs_ref_pre.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&docs_ref_pre.stdout).contains("Pity Conversion"),
        "expected Pity Conversion section in v1_snap docs search"
    );

    // 6c. OKF alias expansion (`PityConfig` -> `設定構造体`) works case-sensitively by default in symbols & refs without `-i`
    let kb_alias = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "glossary/pity-cfg",
            "--type",
            "Domain Term",
            "--title",
            "Pity Config Type",
            "--aliases",
            "PityConfig,設定構造体",
            "--body",
            "Maps domain config term.",
        ])
        .output()
        .expect("kb write alias glossary");
    assert_eq!(kb_alias.status.code(), Some(0));
    let sync_alias = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync"])
        .output()
        .expect("sync alias");
    assert_eq!(sync_alias.status.code(), Some(0));

    let sym_alias = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "symbols", "設定構造体"])
        .output()
        .expect("find symbols via alias without -i");
    assert_eq!(sym_alias.status.code(), Some(0));
    let sym_alias_txt = String::from_utf8_lossy(&sym_alias.stdout);
    assert!(
        sym_alias_txt.contains("PityConfig"),
        "OKF alias must match CamelCase symbol in --in symbols without -i:\n{sym_alias_txt}"
    );

    let refs_alias = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "設定構造体"])
        .output()
        .expect("find refs via alias without -i");
    assert_eq!(refs_alias.status.code(), Some(0));
    let refs_alias_txt = String::from_utf8_lossy(&refs_alias.stdout);
    assert!(
        refs_alias_txt.contains("PityConfig"),
        "OKF alias must match CamelCase identifier in --in refs without -i:\n{refs_alias_txt}"
    );

    // 6d. `--in tickets --funcs` enforces all AND clauses alongside commit SHA prefix + `--sort relevance`
    let head_sha7 = git(root, &["rev-parse", "--short=7", "HEAD"]);
    let sha_and_miss = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "find",
            "--in",
            "tickets",
            "--funcs",
            &format!("{head_sha7} nonexistent_and_clause_xyz"),
        ])
        .output()
        .expect("find tickets sha and miss");
    assert_eq!(sha_and_miss.status.code(), Some(0));
    let sha_and_miss_txt = String::from_utf8_lossy(&sha_and_miss.stdout);
    assert!(
        sha_and_miss_txt.contains("(0 hits)"),
        "commit SHA + nonexistent AND clause must return 0 hits:\n{sha_and_miss_txt}"
    );

    let sha_and_hit = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "find",
            "--in",
            "tickets",
            "--funcs",
            &format!("{head_sha7} stage2_caller"),
        ])
        .output()
        .expect("find tickets sha and symbol hit");
    assert_eq!(sha_and_hit.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&sha_and_hit.stdout).contains("PROJ-600"),
        "expected PROJ-600 when SHA and changed symbol both match"
    );

    let rel_sort = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "tickets", "--sort", "relevance", "天井"])
        .output()
        .expect("find tickets --sort relevance");
    assert_eq!(rel_sort.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&rel_sort.stdout).contains("PROJ-"));

    let bad_since = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "tickets", "--since", "bad-date", "pity"])
        .output()
        .expect("bad --since");
    assert_eq!(bad_since.status.code(), Some(2));

    let bad_agg = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "--agg", "pity"])
        .output()
        .expect("bad --agg");
    assert_eq!(bad_agg.status.code(), Some(2));
}

#[test]
fn issue27_inspect_double_colon_and_hash_pr_resolution() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "issue27-prefix"
okf_bundle = "knowledge"

[history]
ticket_patterns = ['PROJ-\d+']
"#,
    );
    write_file(
        root,
        "knowledge/features/sync.md",
        "---\nid: features/sync\ntitle: Sync Pipeline\ntype: concept\ntrust_tier: auto\nstatus: active\n---\nSynchronizes code and tickets.\n",
    );
    write_file(root, "src/okf.rs", "pub fn sync_okf() -> i32 {\n    1\n}\n");
    write_file(
        root,
        "src/db.rs",
        "pub struct Pool {\n    pub size: usize,\n}\n",
    );
    write_file(
        root,
        "src/doc.rs",
        "pub fn section_html() -> &'static str {\n    \"ok\"\n}\n",
    );
    write_file(
        root,
        "src/file.rs",
        "pub fn read() -> &'static str {\n    \"ok\"\n}\n",
    );

    git(root, &["add", "."]);
    git_with_date(
        root,
        &["commit", "-m", "feat: add module helpers (#19)"],
        "2026-03-01T10:00:00Z",
    );

    write_file(root, "src/extra.rs", "pub fn extra_helper() -> i32 { 2 }\n");
    git(root, &["add", "."]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-42 wire extra helper (#42)"],
        "2026-03-02T10:00:00Z",
    );

    let sync_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync"])
        .output()
        .expect("kcli sync");
    assert_eq!(sync_out.status.code(), Some(0));

    let double_colon = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "inspect",
            "okf::sync_okf",
            "db::Pool",
            "doc::section_html",
            "file::read",
            "sym:okf::sync_okf",
            "--json",
        ])
        .output()
        .expect("inspect :: symbols");
    assert_eq!(double_colon.status.code(), Some(0));
    let dc_json: JsonValue = serde_json::from_slice(&double_colon.stdout).expect("json");
    let items = dc_json["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    assert_eq!(items[0]["kind"], "symbol");
    assert_eq!(items[0]["file_path"], "src/okf.rs");
    assert_eq!(items[1]["kind"], "symbol");
    assert_eq!(items[1]["file_path"], "src/db.rs");
    assert_eq!(items[2]["kind"], "symbol");
    assert_eq!(items[2]["file_path"], "src/doc.rs");
    assert_eq!(items[3]["kind"], "symbol");
    assert_eq!(items[3]["file_path"], "src/file.rs");
    assert_eq!(items[4]["kind"], "symbol");
    assert_eq!(items[4]["file_path"], "src/okf.rs");

    // Explicit single-colon prefix `okf:` must keep resolving OKF concepts
    let single_colon = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "okf:features/sync", "--json"])
        .output()
        .expect("inspect okf:features/sync");
    assert_eq!(single_colon.status.code(), Some(0));
    let sc_json: JsonValue = serde_json::from_slice(&single_colon.stdout).expect("json");
    assert_eq!(sc_json["items"][0]["kind"], "okf");
    assert_eq!(sc_json["items"][0]["concept_id"], "features/sync");

    // `#19` resolves synthetic `pr:19`, `#42` resolves unique `pr_numbers` ticket `PROJ-42`
    let pr_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "#19", "#42", "--json"])
        .output()
        .expect("inspect #19 #42");
    assert_eq!(pr_out.status.code(), Some(0));
    let pr_json: JsonValue = serde_json::from_slice(&pr_out.stdout).expect("json");
    let pr_items = pr_json["items"].as_array().unwrap();
    assert_eq!(pr_items[0]["kind"], "ticket");
    assert_eq!(pr_items[0]["ticket_id"], "pr:19");
    assert_eq!(pr_items[1]["kind"], "ticket");
    assert_eq!(pr_items[1]["ticket_id"], "PROJ-42");
}

#[test]
fn issue27_callgraph_ignores_local_vars_and_unmatched_qualifiers() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "issue27-callgraph"

[history]
ticket_patterns = ['PROJ-\d+']
"#,
    );
    write_file(root, "src/cli.rs", "pub fn run() -> i32 {\n    0\n}\n");
    write_file(
        root,
        "src/util.rs",
        "pub fn helper_fn() -> usize {\n    42\n}\n",
    );
    write_file(
        root,
        "src/worker.rs",
        r#"use crate::util;

pub struct MyStruct;

impl MyStruct {
    pub fn new() -> Self {
        Self
    }
}

pub fn caller_with_noise() -> usize {
    let run = String::from("abc");
    let mut items = Vec::new();
    items.push(run.len());
    util::helper_fn()
}

pub fn real_caller() -> i32 {
    crate::cli::run()
}
"#,
    );

    git(root, &["add", "."]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-1 callgraph fixture"],
        "2026-03-01T10:00:00Z",
    );

    let sync_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync"])
        .output()
        .expect("kcli sync");
    assert_eq!(sync_out.status.code(), Some(0));

    let run_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "src/cli.rs::run", "--json"])
        .output()
        .expect("inspect run");
    assert_eq!(run_out.status.code(), Some(0));
    let run_j: JsonValue = serde_json::from_slice(&run_out.stdout).expect("json");
    let run_callers: Vec<&str> = run_j["items"][0]["callers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        run_callers.iter().any(|c| c.contains("real_caller")),
        "expected real_caller in callers: {run_callers:?}"
    );
    assert!(
        !run_callers.iter().any(|c| c.contains("caller_with_noise")),
        "local var `let run = ...` + `run.len()` must NOT falsely appear as caller of cli::run: {run_callers:?}"
    );

    let new_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "MyStruct.new", "--json"])
        .output()
        .expect("inspect MyStruct.new");
    assert_eq!(new_out.status.code(), Some(0));
    let new_j: JsonValue = serde_json::from_slice(&new_out.stdout).expect("json");
    let new_callers: Vec<&str> = new_j["items"][0]["callers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        !new_callers.iter().any(|c| c.contains("caller_with_noise")),
        "`Vec::new()` must NOT falsely appear as caller of MyStruct.new: {new_callers:?}"
    );

    let helper_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "src/util.rs::helper_fn", "--json"])
        .output()
        .expect("inspect helper_fn");
    assert_eq!(helper_out.status.code(), Some(0));
    let helper_j: JsonValue = serde_json::from_slice(&helper_out.stdout).expect("json");
    let helper_callers: Vec<&str> = helper_j["items"][0]["callers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        helper_callers
            .iter()
            .any(|c| c.contains("caller_with_noise")),
        "real qualified call `util::helper_fn()` must appear in callers: {helper_callers:?}"
    );
}

#[test]
fn issue27_brief_pmi_does_not_bypass_multi_term_and_clauses() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "issue27-pmi"
okf_bundle = "knowledge"

[paths]
strip_prefixes = ["src/"]

[history]
ticket_patterns = ['PROJ-\d+']
doc_only_globs = ["docs/**"]

[[schemas]]
driver = "mysql"
dsn_env = "NONEXISTENT_PMI_DSN"
migrations_dir = "migrations"

[[docs]]
name = "spec"
glob = "docs/**/*.md"
"#,
    );

    write_file(
        root,
        "migrations/001.sql",
        "CREATE TABLE pity_counters (id BIGINT PRIMARY KEY, counter_val INT) COMMENT='天井カウンター';\n",
    );
    write_file(
        root,
        "docs/pity_counter.md",
        "# 天井\n通常の天井カウンターのみ。他の仕様。\n",
    );
    write_file(
        root,
        "docs/ceiling_expire.md",
        "# 天井 期限切れ\n天井ポイントが期限切れになった際の変換処理 `expire_ceiling_points`。\n",
    );
    write_file(
        root,
        "knowledge/glossary/pity.md",
        "---\nid: glossary/pity\ntitle: 天井カウンター\ndescription: 通常の天井到達カウントのみ\ntype: glossary\ntrust_tier: human-verified\nstatus: active\n---\n天井カウンターの記録。\n",
    );
    write_file(
        root,
        "knowledge/features/expire.md",
        "---\nid: features/expire\ntitle: 天井の期限切れ変換\ndescription: 天井ポイントが期限切れ時に変換される仕様\ntype: concept\ntrust_tier: human-verified\nstatus: active\n---\n天井と期限切れの連動処理。\n",
    );
    write_file(
        root,
        "src/pity.rs",
        "pub fn increment_pity_counter(v: i32) -> i32 {\n    v + 1\n}\n",
    );
    write_file(
        root,
        "src/expire.rs",
        "pub fn expire_ceiling_points(v: i32) -> i32 {\n    v\n}\n",
    );
    write_file(
        root,
        "src/filler.rs",
        "pub fn filler_step(x: i32) -> i32 { x }\n",
    );

    git(root, &["add", "."]);
    git_with_date(root, &["commit", "-m", "init base"], "2026-01-01T00:00:00Z");

    // 4 tickets associating `天井` with `increment_pity_counter` (NO `期限切れ`)
    for i in 1..=4 {
        write_file(
            root,
            "src/pity.rs",
            &format!("pub fn increment_pity_counter(v: i32) -> i32 {{\n    v + 10 + {i}\n}}\n"),
        );
        git(root, &["add", "src/pity.rs"]);
        git_with_date(
            root,
            &["commit", "-m", &format!("PROJ-{i} 天井 カウンター調整 {i}")],
            &format!("2026-01-{:02}T10:00:00Z", i + 1),
        );
    }

    // 30 unrelated filler tickets so PMI(天井, pity/increment) >= 2.5
    for i in 10..=39 {
        write_file(
            root,
            "src/filler.rs",
            &format!("pub fn filler_step(x: i32) -> i32 {{ x + {i} }}\n"),
        );
        git(root, &["add", "src/filler.rs"]);
        git_with_date(
            root,
            &["commit", "-m", &format!("PROJ-{i} unrelated routine {i}")],
            &format!("2026-02-{:02}T10:00:00Z", (i % 28) + 1),
        );
    }

    // 1 genuine ticket containing BOTH `天井` and `期限切れ`
    write_file(
        root,
        "src/expire.rs",
        "pub fn expire_ceiling_points(v: i32) -> i32 {\n    v * 2\n}\n",
    );
    git(root, &["add", "src/expire.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-99 天井 期限切れ バッチ変換実装"],
        "2026-03-01T10:00:00Z",
    );

    let sync_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync"])
        .output()
        .expect("kcli sync");
    assert_eq!(sync_out.status.code(), Some(0));

    let brief_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["brief", "天井 期限切れ", "--json"])
        .output()
        .expect("brief 天井 期限切れ");
    assert_eq!(brief_out.status.code(), Some(0));
    let bj: JsonValue = serde_json::from_slice(&brief_out.stdout).expect("json");

    let pmi_list: Vec<&str> = bj["expanded_pmi"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        pmi_list.contains(&"pity"),
        "expected PMI expansion to include `pity` for `天井`, got {pmi_list:?}"
    );

    let okf_ids: Vec<&str> = bj["okf_hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["concept_id"].as_str())
        .collect();
    assert!(okf_ids.contains(&"features/expire"), "{okf_ids:?}");
    assert!(
        !okf_ids.contains(&"glossary/pity"),
        "PMI must not drag `天井`-only OKF concept into `天井 期限切れ`: {okf_ids:?}"
    );

    let hist_ids: Vec<&str> = bj["history_hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["ticket_id"].as_str())
        .collect();
    assert!(hist_ids.contains(&"PROJ-99"), "{hist_ids:?}");
    for i in 1..=4 {
        let bad = format!("PROJ-{i}");
        assert!(
            !hist_ids.contains(&bad.as_str()),
            "PMI must not drag `天井`-only ticket {bad} into `天井 期限切れ`: {hist_ids:?}"
        );
    }

    let code_syms: Vec<&str> = bj["code_hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["symbol_qname"].as_str())
        .collect();
    assert!(
        !code_syms.contains(&"increment_pity_counter"),
        "PMI must not drag `increment_pity_counter` (lacks `期限切れ`) into code hits: {code_syms:?}"
    );

    let schema_tbls: Vec<&str> = bj["schema_hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["table_name"].as_str())
        .collect();
    assert!(
        !schema_tbls.contains(&"pity_counters"),
        "PMI must not bypass `期限切れ` for schema hits: {schema_tbls:?}"
    );
}

#[test]
fn issue27_find_remaining_next_refs_index_and_multistage_dedup() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "issue27-find"
okf_bundle = "knowledge"

[paths]
strip_prefixes = ["src/"]

[history]
ticket_patterns = ['PROJ-\d+']
doc_only_globs = ["docs/**"]

[[schemas]]
driver = "mysql"
dsn_env = "NONEXISTENT_FIND_DSN"
migrations_dir = "migrations"

[[docs]]
name = "spec"
glob = "docs/**/*.md"
"#,
    );

    // 25 symbols
    let mut syms_src = String::new();
    for i in 1..=25 {
        syms_src.push_str(&format!(
            "pub fn sym_{i:02}(alpha_item: i32) -> i32 {{ alpha_item + {i} }}\n"
        ));
    }
    write_file(root, "src/alpha_syms.rs", &syms_src);

    // 25 DB tables
    let mut sql_src = String::new();
    for i in 1..=25 {
        sql_src.push_str(&format!(
            "CREATE TABLE alpha_item_t{i:02} (id BIGINT PRIMARY KEY) COMMENT='alpha_item table {i}';\n"
        ));
    }
    write_file(root, "migrations/001_alpha.sql", &sql_src);

    // 25 doc sections
    let mut doc_src = String::from("# Alpha Docs\n\n");
    for i in 1..=25 {
        doc_src.push_str(&format!(
            "## Section {i:02}\nalpha_item detail number {i}.\n\n"
        ));
    }
    write_file(root, "docs/alpha.md", &doc_src);

    // 25 OKF concepts
    for i in 1..=25 {
        write_file(
            root,
            &format!("knowledge/features/alpha_{i:02}.md"),
            &format!(
                "---\nid: features/alpha_{i:02}\ntitle: Alpha Item {i:02}\ndescription: alpha_item entry {i}\ntype: concept\ntrust_tier: auto\nstatus: active\n---\nalpha_item body {i}\n"
            ),
        );
    }

    // Refs path + fn + line AND + Stage 2 + Stage 3
    write_file(
        root,
        "src/service/alpha_one.rs",
        r#"pub fn hit_token() -> i32 { 1 }
pub fn target_worker() -> i32 {
    hit_token()
}
pub fn other_worker() -> i32 {
    hit_token()
}
"#,
    );
    write_file(
        root,
        "src/service/beta_two.rs",
        "use crate::service::alpha_one::*;\npub fn beta_worker() -> i32 {\n    hit_token()\n}\n",
    );
    let s2_lines = (0..20)
        .map(|_| "    stage2_token();")
        .collect::<Vec<_>>()
        .join("\n");
    write_file(
        root,
        "src/refs_s2.rs",
        &format!("pub fn stage2_token() {{}}\npub fn run_s2() {{\n{s2_lines}\n}}\n"),
    );
    let s3_lines = (0..160)
        .map(|_| "    stage3_token();")
        .collect::<Vec<_>>()
        .join("\n");
    write_file(
        root,
        "src/refs_s3.rs",
        &format!("pub fn stage3_token() {{}}\npub fn run_s3() {{\n{s3_lines}\n}}\n"),
    );
    write_file(
        root,
        "src/unrelated_noise.rs",
        "pub fn nope() -> i32 { 0 }\n",
    );

    git(root, &["add", "."]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-1 find fixtures"],
        "2026-03-01T10:00:00Z",
    );

    let sync_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync"])
        .output()
        .expect("kcli sync");
    assert_eq!(sync_out.status.code(), Some(0));

    // Remaining (K) enumeration across symbols, db, docs, okf + non-marking of truncated items in `//`
    for axis in ["symbols", "db", "docs", "okf"] {
        let out_txt = Command::new(kcli_bin())
            .current_dir(root)
            .args(["find", "--in", axis, "-n", "5", "alpha_item"])
            .output()
            .expect("find axis text");
        assert_eq!(out_txt.status.code(), Some(0));
        let txt = String::from_utf8_lossy(&out_txt.stdout);
        assert!(
            txt.contains("Remaining (20):"),
            "axis {axis} must emit Remaining (20):\n{txt}"
        );

        let out_all = Command::new(kcli_bin())
            .current_dir(root)
            .args(["find", "--in", axis, "--all", "alpha_item", "--json"])
            .output()
            .expect("find axis --all");
        assert_eq!(out_all.status.code(), Some(0));
        let aj: JsonValue = serde_json::from_slice(&out_all.stdout).expect("json");
        assert_eq!(
            aj["sub_queries"][0]["result"]["shown"]
                .as_array()
                .unwrap()
                .len(),
            25
        );
        assert_eq!(aj["sub_queries"][0]["result"]["remaining_count"], 0);

        let dedup_q = Command::new(kcli_bin())
            .current_dir(root)
            .args([
                "find",
                "--in",
                axis,
                "-n",
                "5",
                "alpha_item // alpha_item",
                "--json",
            ])
            .output()
            .expect("find axis //");
        assert_eq!(dedup_q.status.code(), Some(0));
        let dj: JsonValue = serde_json::from_slice(&dedup_q.stdout).expect("json");
        assert_eq!(
            dj["sub_queries"][1]["already_shown_ids"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
        assert_eq!(
            dj["sub_queries"][1]["result"]["shown"]
                .as_array()
                .unwrap()
                .len(),
            5,
            "truncated items in Q1 must remain displayable in Q2 for axis {axis}"
        );
    }

    // Zero-hit Next: guidance
    for axis in ["symbols", "refs"] {
        let zero_out = Command::new(kcli_bin())
            .current_dir(root)
            .args(["find", "--in", axis, "definitely_missing_xyz_999"])
            .output()
            .expect("find zero hit");
        assert_eq!(zero_out.status.code(), Some(0));
        let ztxt = String::from_utf8_lossy(&zero_out.stdout);
        assert!(
            ztxt.contains("Next:"),
            "zero-hit find --in {axis} must emit Next: guidance:\n{ztxt}"
        );
    }

    // `--in refs` path + enclosing_symbol + line multi-term AND
    let path_and = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "alpha_one hit_token", "--json"])
        .output()
        .expect("find refs path+line");
    assert_eq!(path_and.status.code(), Some(0));
    let pj: JsonValue = serde_json::from_slice(&path_and.stdout).expect("json");
    let phits = pj["sub_queries"][0]["result"]["line_hits"]
        .as_array()
        .unwrap();
    assert_eq!(
        phits.len(),
        3,
        "only lines inside alpha_one.rs must match: {phits:?}"
    );
    assert!(phits
        .iter()
        .all(|h| h["display_path"] == "service/alpha_one.rs"));

    let fn_and = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "target_worker hit_token", "--json"])
        .output()
        .expect("find refs fn+line");
    assert_eq!(fn_and.status.code(), Some(0));
    let fj: JsonValue = serde_json::from_slice(&fn_and.stdout).expect("json");
    let fhits = fj["sub_queries"][0]["result"]["line_hits"]
        .as_array()
        .unwrap();
    assert_eq!(
        fhits.len(),
        1,
        "only hit inside enclosing function target_worker must match: {fhits:?}"
    );
    assert_eq!(fhits[0]["enclosing_symbol"], "target_worker");

    // Stage 2 & Stage 3 `//` deduplication + `blob_refs` index proof without disk reads
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let s2_path = root.join("src/refs_s2.rs");
        let noise_path = root.join("src/unrelated_noise.rs");
        let orig_s2 = fs::metadata(&s2_path).unwrap().permissions();
        let orig_noise = fs::metadata(&noise_path).unwrap().permissions();
        fs::set_permissions(&s2_path, fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(&noise_path, fs::Permissions::from_mode(0o000)).unwrap();

        let s2_dedup = Command::new(kcli_bin())
            .current_dir(root)
            .args([
                "find",
                "--in",
                "refs",
                "stage2_token // stage2_token",
                "--json",
            ])
            .output()
            .expect("refs stage 2 from blob_refs");

        fs::set_permissions(&s2_path, orig_s2).unwrap();
        fs::set_permissions(&noise_path, orig_noise).unwrap();

        assert_eq!(s2_dedup.status.code(), Some(0));
        let s2j: JsonValue = serde_json::from_slice(&s2_dedup.stdout).expect("json");
        assert_eq!(s2j["sub_queries"][0]["result"]["stage"], "locs");
        assert_eq!(s2j["sub_queries"][0]["result"]["total_hits"], 21);
        assert!(
            !s2j["sub_queries"][1]["already_shown_ids"]
                .as_array()
                .unwrap()
                .is_empty(),
            "Stage 2 `//` Q2 must report Already shown: {s2j}"
        );
        assert!(
            s2j["sub_queries"][1]["result"]["file_groups"]
                .as_array()
                .unwrap()
                .is_empty(),
            "Stage 2 `//` Q2 must deduplicate previously shown file lines: {s2j}"
        );
    }

    let s3_dedup = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "find",
            "--in",
            "refs",
            "stage3_token // stage3_token",
            "--json",
        ])
        .output()
        .expect("refs stage 3 dedup");
    assert_eq!(s3_dedup.status.code(), Some(0));
    let s3j: JsonValue = serde_json::from_slice(&s3_dedup.stdout).expect("json");
    assert_eq!(s3j["sub_queries"][0]["result"]["stage"], "counts");
    assert_eq!(s3j["sub_queries"][0]["result"]["total_hits"], 161);
    assert!(
        !s3j["sub_queries"][1]["already_shown_ids"]
            .as_array()
            .unwrap()
            .is_empty(),
        "Stage 3 `//` Q2 must report Already shown: {s3j}"
    );
    assert!(
        s3j["sub_queries"][1]["result"]["file_groups"]
            .as_array()
            .unwrap()
            .is_empty(),
        "Stage 3 `//` Q2 must deduplicate previously shown file lines: {s3j}"
    );
}

#[test]
fn issue27_inspect_ticket_children_commits_80lines_and_no_limit_1000() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "issue27-ticket-limits"

[history]
ticket_patterns = ['PROJ-\d+']
"#,
    );

    // 50-line Container, 90-line Container, and 50-line Value
    let mut medium_fields = String::from("pub struct MediumStruct {\n");
    for i in 1..=48 {
        medium_fields.push_str(&format!("    pub f{i:02}: i32,\n"));
    }
    medium_fields.push_str("}\n");

    let mut huge_fields = String::from("pub struct HugeStruct {\n");
    for i in 1..=88 {
        huge_fields.push_str(&format!("    pub h{i:02}: i32,\n"));
    }
    huge_fields.push_str("}\n");

    let mut medium_const = String::from("pub const MEDIUM_TABLE: [&str; 48] = [\n");
    for i in 1..=48 {
        medium_const.push_str(&format!("    \"row_{i:02}\",\n"));
    }
    medium_const.push_str("];\n");

    write_file(
        root,
        "src/shapes.rs",
        &format!("{medium_fields}\n{huge_fields}\n{medium_const}"),
    );
    git(root, &["add", "."]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-10 init shapes"],
        "2024-01-01T00:00:00Z",
    );

    // Parent ticket PROJ-500 with 45 chronological commits across 65 files and common subject prefix
    let mut commit_files = Vec::new();
    for i in 0..65 {
        let rel = format!("src/mod_{i:02}.rs");
        write_file(
            root,
            &rel,
            &format!("pub fn fn_{i:02}() -> i32 {{ {i} }}\n"),
        );
        commit_files.push(rel);
    }
    git(root, &["add", "src"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-500: common prefix: alpha 01"],
        "2025-01-01T10:00:00Z",
    );

    for c in 2..=45 {
        write_file(
            root,
            "src/mod_00.rs",
            &format!("pub fn fn_00() -> i32 {{ {c} }}\n"),
        );
        git(root, &["add", "src/mod_00.rs"]);
        let day = ((c - 1) % 28) + 1;
        let month = if c <= 28 { 1 } else { 2 };
        let tag = if c % 2 == 0 { "beta" } else { "alpha" };
        git_with_date(
            root,
            &[
                "commit",
                "-m",
                &format!("PROJ-500: common prefix: {tag} {c:02}"),
            ],
            &format!("2025-{month:02}-{day:02}T10:00:00Z"),
        );
    }

    // Two child tickets linked via parent_ticket
    write_file(root, "src/child1.rs", "pub fn child1() {}\n");
    git(root, &["add", "src/child1.rs"]);
    git_with_date(
        root,
        &[
            "commit",
            "-m",
            "PROJ-501 follow-up task one",
            "-m",
            "parent_ticket: PROJ-500",
        ],
        "2025-03-01T10:00:00Z",
    );

    write_file(root, "src/child2.rs", "pub fn child2() {}\n");
    git(root, &["add", "src/child2.rs"]);
    git_with_date(
        root,
        &[
            "commit",
            "-m",
            "PROJ-502 follow-up task two",
            "-m",
            "parent: PROJ-500",
        ],
        "2025-03-02T10:00:00Z",
    );

    // Use git fast-import to quickly add 1050 extra commits where old commits rank higher in BM25
    // than one recent commit `PROJ-2050` with a lower BM25 score (`limit_needle`).
    use std::io::Write;
    let mut fi = String::new();
    for i in 1001..=2050 {
        let is_recent = i == 2050;
        let ts = if is_recent {
            "1780272000 +0000" // 2026-06-01
        } else {
            "1704067200 +0000" // 2024-01-01
        };
        let msg = if is_recent {
            "PROJ-2050 limit_needle\n".to_string()
        } else {
            format!("PROJ-{i} limit_needle limit_needle limit_needle limit_needle\n")
        };
        let content = format!("pub fn tick_{i}() -> i32 {{ {i} }}\n");
        fi.push_str("commit refs/heads/main\n");
        if i == 1001 {
            let head = git(root, &["rev-parse", "HEAD"]);
            fi.push_str(&format!(
                "committer kcli-test <kcli-test@example.com> {ts}\ndata {}\n{msg}from {head}\nM 100644 inline src/bulk_tick.rs\ndata {}\n{content}\n",
                msg.len(),
                content.len()
            ));
        } else {
            fi.push_str(&format!(
                "committer kcli-test <kcli-test@example.com> {ts}\ndata {}\n{msg}M 100644 inline src/bulk_tick.rs\ndata {}\n{content}\n",
                msg.len(),
                content.len()
            ));
        }
    }
    let mut fi_child = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["fast-import", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("spawn fast-import");
    fi_child
        .stdin
        .take()
        .unwrap()
        .write_all(fi.as_bytes())
        .expect("write fast-import");
    assert!(fi_child.wait().expect("wait fast-import").success());
    git(root, &["reset", "--hard", "main"]);

    let sync_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync"])
        .output()
        .expect("kcli sync");
    assert_eq!(sync_out.status.code(), Some(0));

    // Verify single-ticket inspect: child_tickets, 40 oldest-first commits, common prefix stripped, 60 files
    let tinsp = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "PROJ-500", "--json"])
        .output()
        .expect("inspect PROJ-500");
    assert_eq!(tinsp.status.code(), Some(0));
    let tj: JsonValue = serde_json::from_slice(&tinsp.stdout).expect("json");
    let item = &tj["items"][0];
    assert_eq!(item["child_tickets_total"], 2);
    let children: Vec<&str> = item["child_tickets"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["ticket_id"].as_str())
        .collect();
    assert!(children.contains(&"PROJ-501") && children.contains(&"PROJ-502"));
    assert_eq!(item["commits_total"], 45);
    let commits = item["commits"].as_array().unwrap();
    assert_eq!(commits.len(), 40);
    assert_eq!(
        commits[0]["subject"], "alpha 01",
        "oldest commit must be first with common prefix stripped: {:?}",
        commits[0]
    );
    assert_eq!(commits[39]["subject"], "beta 40");
    assert_eq!(item["changed_files_total"], 65);
    assert_eq!(item["changed_files"].as_array().unwrap().len(), 60);

    // Verify 80-line truncation threshold for Container and Value symbols
    let sinsp = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "inspect",
            "MediumStruct",
            "HugeStruct",
            "MEDIUM_TABLE",
            "--json",
        ])
        .output()
        .expect("inspect structs and const");
    assert_eq!(sinsp.status.code(), Some(0));
    let sj: JsonValue = serde_json::from_slice(&sinsp.stdout).expect("json");
    let sitems = sj["items"].as_array().unwrap();
    assert_eq!(
        sitems[0]["truncated"], false,
        "50-line Container must not truncate"
    );
    assert_eq!(
        sitems[1]["truncated"], true,
        "90-line Container must truncate at 80 lines"
    );
    assert_eq!(
        sitems[2]["truncated"], false,
        "50-line Value must not truncate"
    );

    // Verify `--since` pushdown avoids pre-filter LIMIT 1000 loss
    let since_out = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "find",
            "--in",
            "tickets",
            "--since",
            "2026-01-01",
            "limit_needle",
            "--json",
        ])
        .output()
        .expect("find --since beyond 1000 BM25 hits");
    assert_eq!(since_out.status.code(), Some(0));
    let fbj: JsonValue = serde_json::from_slice(&since_out.stdout).expect("json");
    let found_tids: Vec<&str> = fbj["sub_queries"][0]["result"]["shown"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["ticket_id"].as_str())
        .collect();
    assert!(
        found_tids.contains(&"PROJ-2050"),
        "expected PROJ-2050 under --since despite >1000 higher-BM25 old hits, got {found_tids:?}"
    );
}

#[test]
fn issue27_reviewer_blocker_and_warning_regressions() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "issue27-review-fixes"

[history]
ticket_patterns = ['PROJ-\d+']
doc_only_globs = ["docs/**"]

[[docs]]
name = "spec"
glob = "docs/**/*.md"
"#,
    );

    write_file(
        root,
        "docs/notes.md",
        "shifted_note_token = initial_note_ref()\n",
    );

    write_file(
        root,
        "src/shorthand.rs",
        r#"pub struct Foo {
    pub bar_field: i32,
}

pub fn bar_field() -> i32 {
    99
}

pub fn pattern_binder(f: Foo) -> i32 {
    let Foo { bar_field } = f;
    bar_field
}

pub fn init_user(x: i32) -> Foo {
    let bar_field = x;
    Foo { bar_field }
}
"#,
    );

    write_file(
        root,
        "src/ns_sample.cpp",
        r#"namespace my_ns {
int cpp_helper() { return 7; }
}
int invoke_cpp() {
    return my_ns::cpp_helper();
}
"#,
    );

    write_file(
        root,
        "src/run.rs",
        "pub fn run() -> i32 { 0 }\npub const php_bound_only: i32 = 0;\npub const bar_pat_val: i32 = 0;\n",
    );

    write_file(
        root,
        "src/noise.php",
        "<?php\nfunction php_local_noise() {\n    $php_bound_only = 1;\n    $run = 2;\n    return $run;\n}\n",
    );

    write_file(
        root,
        "src/pat_extra.rs",
        "pub struct PatBox { pub bar_pat_val: i32 }\npub fn pat_consume(p: PatBox) {\n    let PatBox { bar_pat_val } = p;\n    let _ = bar_pat_val;\n}\n",
    );

    write_file(
        root,
        "src/short.ts",
        "export function tsDemo(obj: { ts_short: number }) {\n    const { ts_short } = obj;\n    const o = { ts_short };\n    return o;\n}\n",
    );

    write_file(
        root,
        "src/pkg_ref.go",
        "package go_pkg_tok\ntype Item struct{}\nfunc UseItem(v go_pkg_tok.Item) go_pkg_tok.Item {\n    return v\n}\n",
    );

    write_file(
        root,
        "src/exact_code_other.rs",
        "pub fn expire_other() -> i32 { 1 }\n",
    );
    git(root, &["add", "src/exact_code_other.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-100 unrelated noise"],
        "2026-02-01T10:00:00Z",
    );

    write_file(
        root,
        "src/exact_code.rs",
        "pub fn ExpirePoints() -> i32 { 2 }\n",
    );

    write_file(
        root,
        "src/trait_impl.rs",
        r#"pub trait MyTrait {
    fn trait_op();
}

pub struct MyStruct;
pub struct OtherStruct;

impl MyTrait for MyStruct {
    fn trait_op() {}
}

impl MyTrait for OtherStruct {
    fn trait_op() {}
}

impl MyStruct {
    pub fn inherent_entry() {
        Self::trait_op();
    }
}

impl OtherStruct {
    pub fn sibling_entry() {
        Self::trait_op();
    }
}
"#,
    );

    git(root, &["add", "."]);
    git_with_date(
        root,
        &["commit", "-m", "feat: reviewer regression fixture (#19)"],
        "2026-03-01T10:00:00Z",
    );

    let sync_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync"])
        .output()
        .expect("kcli sync");
    assert_eq!(sync_out.status.code(), Some(0));

    // Blocker #1: editing/adding non-source-code file (`docs/notes.md` & `docs/added.txt`) AFTER sync
    // must refresh `worktree_stat_cache`/`blob_refs` before `find --in refs`.
    write_file(
        root,
        "docs/notes.md",
        "header line 1\nheader line 2\nheader line 3\nshifted_note_token = updated_note_ref()\nafter_sync_note_token = fresh_call()\n",
    );
    write_file(
        root,
        "docs/added.txt",
        "brand_new_txt_token = created_after_sync()\n",
    );

    let shifted_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "shifted_note_token", "--json"])
        .output()
        .expect("find shifted_note_token");
    assert_eq!(shifted_out.status.code(), Some(0));
    let sh_j: JsonValue = serde_json::from_slice(&shifted_out.stdout).expect("json");
    let sh_hits = sh_j["sub_queries"][0]["result"]["line_hits"]
        .as_array()
        .unwrap();
    assert_eq!(sh_hits.len(), 1, "{sh_hits:?}");
    assert_eq!(
        sh_hits[0]["line_no"], 4,
        "shifted line in .md file must update in blob_refs without manual sync: {sh_hits:?}"
    );
    assert!(sh_hits[0]["line_text"]
        .as_str()
        .unwrap()
        .contains("updated_note_ref"));

    let added_txt_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "brand_new_txt_token", "--json"])
        .output()
        .expect("find brand_new_txt_token");
    assert_eq!(added_txt_out.status.code(), Some(0));
    let at_j: JsonValue = serde_json::from_slice(&added_txt_out.stdout).expect("json");
    assert_eq!(at_j["sub_queries"][0]["result"]["total_hits"], 1);

    // Blocker #2: Rust shorthand_field_identifier / pattern & C++ namespace_identifier in blob_refs
    let bar_refs = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "bar_field", "--json"])
        .output()
        .expect("find refs bar_field");
    assert_eq!(bar_refs.status.code(), Some(0));
    let br_j: JsonValue = serde_json::from_slice(&bar_refs.stdout).expect("json");
    let br_lines: Vec<i64> = br_j["sub_queries"][0]["result"]["line_hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["line_no"].as_i64())
        .collect();
    assert!(
        br_lines.contains(&10) && br_lines.contains(&16),
        "shorthand_field_identifier_pattern (line 10) & shorthand_field_identifier (line 16) must index in blob_refs: {br_lines:?}"
    );

    let ns_refs = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "my_ns", "--json"])
        .output()
        .expect("find refs my_ns");
    assert_eq!(ns_refs.status.code(), Some(0));
    let ns_j: JsonValue = serde_json::from_slice(&ns_refs.stdout).expect("json");
    assert!(
        ns_j["sub_queries"][0]["result"]["total_hits"]
            .as_u64()
            .unwrap()
            >= 2,
        "C++ namespace_identifier (`my_ns`) must appear in fast-path blob_refs: {ns_j}"
    );

    // Shorthand pattern destructuring must stay local_decl (line 3 excluded while line 4 read kept),
    // and PHP `$php_bound_only = 1` must be excluded from `refs` of `Value` symbol `php_bound_only`.
    let pat_insp = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "src/run.rs::bar_pat_val", "--json"])
        .output()
        .expect("inspect bar_pat_val");
    assert_eq!(pat_insp.status.code(), Some(0));
    let pi_j: JsonValue = serde_json::from_slice(&pat_insp.stdout).expect("json");
    let pi_refs = pi_j["items"][0]["refs"].as_array().unwrap();
    assert!(
        !pi_refs
            .iter()
            .any(|r| r["display_path"] == "src/pat_extra.rs" && r["line_no"] == 3),
        "Rust `let PatBox {{ bar_pat_val }} = p` (line 3) must be local_decl and excluded from refs: {pi_refs:?}"
    );
    assert!(
        pi_refs
            .iter()
            .any(|r| r["display_path"] == "src/pat_extra.rs" && r["line_no"] == 4),
        "Rust `let _ = bar_pat_val` (line 4) read must remain in refs: {pi_refs:?}"
    );

    let php_insp = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "src/run.rs::php_bound_only", "--json"])
        .output()
        .expect("inspect php_bound_only vs php");
    assert_eq!(php_insp.status.code(), Some(0));
    let ph_j: JsonValue = serde_json::from_slice(&php_insp.stdout).expect("json");
    let ph_refs = ph_j["items"][0]["refs"].as_array().unwrap();
    assert!(
        ph_refs.iter().any(|r| r["display_path"] == "src/run.rs"),
        "expected definition ref in src/run.rs to ensure refs ran (non-vacuous): {ph_refs:?}"
    );
    assert!(
        !ph_refs.iter().any(|r| r["display_path"] == "src/noise.php"),
        "PHP `$php_bound_only = 1` assignment must be tagged local_decl and excluded from symbol refs: {ph_refs:?}"
    );

    // TS shorthand_property_identifier(_pattern) & Go package_identifier via Fast Path A (`find --in refs`)
    let ts_refs = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "ts_short", "--json"])
        .output()
        .expect("find refs ts_short");
    assert_eq!(ts_refs.status.code(), Some(0));
    let ts_j: JsonValue = serde_json::from_slice(&ts_refs.stdout).expect("json");
    let ts_lines: Vec<i64> = ts_j["sub_queries"][0]["result"]["line_hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["line_no"].as_i64())
        .collect();
    assert!(
        ts_lines.contains(&2) && ts_lines.contains(&3),
        "TS shorthand destructuring (line 2) & shorthand literal (line 3) must appear in Fast Path A: {ts_lines:?}"
    );

    let go_refs = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "go_pkg_tok", "--json"])
        .output()
        .expect("find refs go_pkg_tok");
    assert_eq!(go_refs.status.code(), Some(0));
    let go_j: JsonValue = serde_json::from_slice(&go_refs.stdout).expect("json");
    let go_lines: Vec<i64> = go_j["sub_queries"][0]["result"]["line_hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["line_no"].as_i64())
        .collect();
    assert!(
        go_lines.contains(&1) && go_lines.contains(&3),
        "Go package declaration (line 1) & qualified type (line 3) must appear in Fast Path A: {go_lines:?}"
    );

    // Warning #1: `--exact` must not pull `expire_other` via sub-token `expire` for `"ExpirePoints"`
    let brief_exact = Command::new(kcli_bin())
        .current_dir(root)
        .args(["brief", "ExpirePoints", "--exact", "--json"])
        .output()
        .expect("brief --exact ExpirePoints");
    assert_eq!(brief_exact.status.code(), Some(0));
    let be_j: JsonValue = serde_json::from_slice(&brief_exact.stdout).expect("json");
    let be_syms: Vec<&str> = be_j["code_hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["symbol_qname"].as_str())
        .collect();
    assert!(be_syms.contains(&"ExpirePoints"), "{be_syms:?}");
    assert!(
        !be_syms.contains(&"expire_other"),
        "`brief --exact ExpirePoints` must not sub-token match `expire_other`: {be_syms:?}"
    );

    // Warning #3a / Re-review Warning #2: `Self::trait_op()` in `impl MyStruct` resolves caller of
    // `MyStruct.MyTrait.trait_op`, while sibling `OtherStruct::sibling_entry` does NOT cross-match.
    let trait_insp = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "MyStruct.MyTrait.trait_op", "--json"])
        .output()
        .expect("inspect MyStruct.MyTrait.trait_op");
    assert_eq!(trait_insp.status.code(), Some(0));
    let tr_j: JsonValue = serde_json::from_slice(&trait_insp.stdout).expect("json");
    let tr_callers: Vec<&str> = tr_j["items"][0]["callers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        tr_callers.iter().any(|c| c.contains("inherent_entry")),
        "`Self::trait_op()` in `impl MyStruct` must appear as caller of `MyStruct.MyTrait.trait_op`: {tr_callers:?}"
    );
    assert!(
        !tr_callers.iter().any(|c| c.contains("sibling_entry")),
        "sibling `OtherStruct::sibling_entry` must NOT falsely match `MyStruct.MyTrait.trait_op`: {tr_callers:?}"
    );

    // Nit #1: mixed-case `Pr:19` resolves synthetic `pr:19`
    let pr_mixed = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "Pr:19", "--json"])
        .output()
        .expect("inspect Pr:19");
    assert_eq!(pr_mixed.status.code(), Some(0));
    let pm_j: JsonValue = serde_json::from_slice(&pr_mixed.stdout).expect("json");
    assert_eq!(pm_j["items"][0]["kind"], "ticket");
    assert_eq!(pm_j["items"][0]["ticket_id"], "pr:19");
}
