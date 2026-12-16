use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value as JsonValue;
use tempfile::TempDir;

fn kcli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_kcli")
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .output()
        .expect("git command failed");
    assert!(
        out.status.success(),
        "git {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git_with_date(repo: &Path, args: &[&str], date_iso: &str) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .env("GIT_AUTHOR_DATE", date_iso)
        .env("GIT_COMMITTER_DATE", date_iso)
        .output()
        .expect("git command failed");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn init_git_repo() -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    git(dir.path(), &["init", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "Tester"]);
    git(dir.path(), &["config", "user.email", "tester@example.com"]);
    dir
}

#[test]
fn test_sync_migrate_legacy_glossary_synonyms_and_feature_notes_end_to_end() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"[project]
name = "legacy-migrate-test"
okf_bundle = "knowledge"

[paths]
exclude = ["secrets/**", "vendor/**"]
strip_prefixes = ["src/"]

[history]
ticket_patterns = ['PROJ-\d+']
doc_only_globs = ["docs/**"]

[[schemas]]
driver = "mysql"
dsn_env = "KCLI_MIGRATE_NO_DB"
migrations_dir = "db/migrations"
"#,
    );

    write_file(
        root,
        "src/service/lottery_pity.rs",
        r#"pub fn expire_exchange_points(user_id: i64, limit: i32) -> i32 {
    if user_id <= 0 {
        return 0;
    }
    limit * 2
}
"#,
    );

    write_file(
        root,
        "db/migrations/001_pity.sql",
        r#"CREATE TABLE mst_lotteries (
    id BIGINT PRIMARY KEY,
    pity_limit INT NOT NULL,
    overflow_item_id BIGINT NOT NULL
);
"#,
    );

    let orig_synonyms =
        "# Legacy synonyms\n天井: pity, ceiling, pity_exchange\n確率: rate, probability\n";
    let orig_glossary = "# Term Glossary\n\n| 用語 | 別名 | 説明 |\n| --- | --- | --- |\n| 天井 | ceiling_pt | ガチャの確定回数上限ルール |\n| 課金 | billing | アプリ内課金決済 |\n";
    let orig_feature = "# ガチャ天井仕様\n- 最終確認日: 2025-11-20\n- 検索語: ガチャ, 天井, pity_spec\n- 参照ブランチ: origin/release-1.5\n\n期限切れ時に `expire_exchange_points` を呼び出し、`mst_lotteries` を参照して確定変換を行う。\n";
    let regular_doc = "# Developer Setup\n\nJust regular docs without legacy metadata header.\n";

    write_file(root, "docs/legacy/synonyms.txt", orig_synonyms);
    write_file(root, "docs/legacy/glossary.md", orig_glossary);
    write_file(root, "docs/legacy/feature_pity.md", orig_feature);
    write_file(root, "docs/legacy/regular_readme.md", regular_doc);
    write_file(
        root,
        "secrets/secret_note.md",
        "# Secret Feature\n- 最終確認日: 2025-10-01\n- 検索語: SECRET_TOKEN_XYZ\n- 参照ブランチ: main\nNever migrate me.\n",
    );

    // Create external file + symlink escape inside docs/legacy to ensure symlink confinement
    let external_dir = tempfile::tempdir().expect("external tempdir");
    write_file(
        external_dir.path(),
        "outside.md",
        "# Outside Secret\n- 最終確認日: 2025-10-01\n- 検索語: OUTSIDE_LEAK\n- 参照ブランチ: main\nShould never be read.\n",
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        external_dir.path().join("outside.md"),
        root.join("docs/legacy/evil_symlink.md"),
    )
    .expect("create symlink");

    git(
        root,
        &[
            "add",
            "kcli.toml",
            "src/",
            "db/",
            "docs/legacy/synonyms.txt",
            "docs/legacy/glossary.md",
            "docs/legacy/feature_pity.md",
            "docs/legacy/regular_readme.md",
        ],
    );
    git_with_date(
        root,
        &["commit", "-m", "PROJ-100 baseline before migration"],
        "2026-01-15T10:00:00Z",
    );

    // 1. Run `kcli sync --migrate-legacy --json`
    let mig_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync", "--migrate-legacy", "--json"])
        .output()
        .expect("sync --migrate-legacy");
    assert_eq!(
        mig_out.status.code(),
        Some(0),
        "migrate-legacy failed:\nstderr: {}\nstdout: {}",
        String::from_utf8_lossy(&mig_out.stderr),
        String::from_utf8_lossy(&mig_out.stdout)
    );
    let mig_json: JsonValue = serde_json::from_slice(&mig_out.stdout).expect("valid migrate json");
    assert_eq!(mig_json["okf_bundle"], "knowledge");
    assert!(
        mig_json["glossary_created"].as_u64().unwrap() >= 3,
        "expected >=3 glossary entries created (merged 天井, 課金, 確率): {mig_json}"
    );
    assert_eq!(mig_json["features_created"], 1);
    assert_eq!(
        mig_json["sources_discovered"], 2,
        "expected code://expire_exchange_points and db://mst_lotteries discovered: {mig_json}"
    );

    // Legacy inputs must remain untouched
    assert_eq!(
        fs::read_to_string(root.join("docs/legacy/feature_pity.md")).unwrap(),
        orig_feature
    );
    assert_eq!(
        fs::read_to_string(root.join("docs/legacy/synonyms.txt")).unwrap(),
        orig_synonyms
    );
    assert_eq!(
        fs::read_to_string(root.join("docs/legacy/glossary.md")).unwrap(),
        orig_glossary
    );

    // Excluded and symlink files must NOT produce OKF concepts
    assert!(root.join("knowledge/index.md").is_file());
    let index_md = fs::read_to_string(root.join("knowledge/index.md")).unwrap();
    assert!(!index_md.contains("secret"));
    assert!(!index_md.contains("evil-symlink"));
    assert!(!index_md.contains("outside"));
    assert!(!index_md.contains("regular-readme"));

    // Verify merged glossary YAML contains Domain Term + combined aliases
    let pity_glossary = fs::read_to_string(root.join("knowledge/glossary/ceiling-pt.md")).unwrap();
    assert!(pity_glossary.contains("type: Domain Term"));
    assert!(pity_glossary.contains("天井"));
    assert!(pity_glossary.contains("ceiling_pt"));
    assert!(pity_glossary.contains("pity_exchange"));

    // Verify migrated feature YAML preserves verified date, tags, branch, and computed x-kcli-hash sources
    let feat_path = root.join("knowledge/features/feature-pity.md");
    let feat_md = fs::read_to_string(&feat_path).unwrap();
    assert!(feat_md.contains("type: Feature"), "got:\n{feat_md}");
    assert!(feat_md.contains("2025-11-20T00:00:00Z"), "got:\n{feat_md}");
    assert!(
        feat_md.contains("x-kcli-legacy-branch: origin/release-1.5"),
        "got:\n{feat_md}"
    );
    assert!(feat_md.contains("pity_spec"), "got:\n{feat_md}");
    assert!(
        feat_md.contains("code://src/service/lottery_pity.rs#expire_exchange_points"),
        "got:\n{feat_md}"
    );
    assert!(feat_md.contains("db://mst_lotteries"), "got:\n{feat_md}");
    assert!(feat_md.contains("x-kcli-hash:"), "got:\n{feat_md}");
    assert!(feat_md.contains("[^"), "got:\n{feat_md}");

    // 2. Inject custom frontmatter key and re-run `--migrate-legacy` to confirm lossless preservation
    let updated_custom = feat_md.replacen(
        "status: stable\n",
        "status: stable\nx-team-owner: platform-gacha\n",
        1,
    );
    fs::write(&feat_path, updated_custom).unwrap();

    let rerun_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync", "--migrate-legacy", "--json"])
        .output()
        .expect("migrate-legacy rerun");
    assert_eq!(rerun_out.status.code(), Some(0));
    let rerun_json: JsonValue = serde_json::from_slice(&rerun_out.stdout).expect("json");
    assert_eq!(rerun_json["features_updated"], 1);
    let feat_after = fs::read_to_string(&feat_path).unwrap();
    assert!(
        feat_after.contains("x-team-owner: platform-gacha"),
        "custom frontmatter key must be preserved across re-migration:\n{feat_after}"
    );
    assert!(feat_after.contains("x-kcli-hash:"));

    // 3. `kcli kb check` passes and `kcli brief ceiling_pt` surfaces migrated concepts & anchors in 1 turn
    let check_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check"])
        .output()
        .expect("kb check");
    assert_eq!(
        check_out.status.code(),
        Some(0),
        "kb check failed:\n{}",
        String::from_utf8_lossy(&check_out.stdout)
    );

    let brief_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["brief", "ceiling_pt"])
        .output()
        .expect("brief ceiling_pt");
    assert_eq!(brief_out.status.code(), Some(0));
    let brief_txt = String::from_utf8_lossy(&brief_out.stdout);
    assert!(
        brief_txt.contains("glossary/ceiling-pt")
            && brief_txt.contains("expire_exchange_points")
            && brief_txt.contains("mst_lotteries"),
        "expected migrated glossary + anchored code + table in 1-turn brief:\n{brief_txt}"
    );

    // 4. External `--from <dir>` migration works cleanly without touching repo legacy files
    let extra_dir = tempfile::tempdir().expect("extra legacy dir");
    write_file(
        extra_dir.path(),
        "extra_note.md",
        "# Extra Feature\n- 最終確認日: 2025-12-01\n- 検索語: extra_kw\n- 参照ブランチ: main\nExtra body text.\n",
    );
    let from_out = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "sync",
            "--migrate-legacy",
            "--from",
            extra_dir.path().to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("sync --migrate-legacy --from");
    assert_eq!(from_out.status.code(), Some(0));
    assert!(root.join("knowledge/features/extra-note.md").is_file());
}

#[test]
fn test_e2e_multilang_rebase_cherry_pick_db_fallback_pinpoint_staleness_and_one_turn_brief() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"[project]
name = "multilang-e2e"
okf_bundle = "knowledge"

[paths]
exclude = ["secrets/**", "vendor/**"]
strip_prefixes = ["src/", "web/", "scripts/", "pkg/"]

[roles.code]
entrypoint = ["**/web/**", "**/handler/**"]
test = ["**/*_test.*", "**/tests/**"]

[roles.data]
state = ["trn_*"]

[history]
ticket_patterns = ['BILL-\d+']
doc_only_globs = ["docs/**"]

[[schemas]]
driver = "postgres"
dsn_env = "KCLI_E2E_UNREACHABLE_DSN"
migrations_dir = "migrations"

[[docs]]
name = "guide"
glob = "docs/**/*.md"
split_headings = ["h2", "h3"]
"#,
    );

    // Multi-language source files (Rust, TypeScript, Python, Go) + SQL migration + Markdown doc
    write_file(
        root,
        "src/service/billing.rs",
        r#"pub fn charge_invoice(account_id: i64, cents: i64) -> i64 {
    if cents <= 0 {
        return 0;
    }
    account_id + cents
}
"#,
    );
    write_file(
        root,
        "web/checkout.ts",
        r#"export function submitCheckout(cartId: string, amountCents: number): number {
  if (amountCents <= 0) {
    return 0;
  }
  return amountCents;
}
"#,
    );
    write_file(
        root,
        "scripts/reconcile.py",
        r#"def reconcile_invoices(batch_id: int) -> int:
    total = batch_id * 10
    return total
"#,
    );
    write_file(
        root,
        "pkg/ledger/entry.go",
        r#"package ledger

func RecordLedgerEntry(invoiceID int64, delta int64) int64 {
	return invoiceID + delta
}
"#,
    );
    write_file(
        root,
        "migrations/001_billing.sql",
        r#"CREATE TABLE trn_invoices (
    id BIGINT PRIMARY KEY,
    account_id BIGINT NOT NULL,
    amount_cents BIGINT NOT NULL,
    status VARCHAR(32) NOT NULL
);
"#,
    );
    write_file(
        root,
        "docs/billing.md",
        "# Billing Guide\n\n## Invoice Charge\nCalls `charge_invoice` and persists rows in `trn_invoices`.\n",
    );

    git(root, &["add", "."]);
    git_with_date(
        root,
        &["commit", "-m", "BILL-100 multi-lang billing baseline"],
        "2026-01-01T10:00:00Z",
    );

    // Sync with unreachable DSN -> verifies offline DDL fallback cleanly (exit 0)
    let sync_full = Command::new(kcli_bin())
        .current_dir(root)
        .env("KCLI_E2E_UNREACHABLE_DSN", "postgres://127.0.0.1:1/none")
        .args(["sync", "--full", "--json"])
        .output()
        .expect("sync --full");
    assert_eq!(sync_full.status.code(), Some(0));
    let sync_j: JsonValue = serde_json::from_slice(&sync_full.stdout).expect("sync json");
    assert!(
        sync_j["db_status"]
            .as_str()
            .unwrap()
            .starts_with("ddl_fallback"),
        "expected ddl_fallback status: {sync_j}"
    );
    assert_eq!(sync_j["db_tables"], 1);

    // Multi-language inspection + DDL table fallback inspection in one call
    let insp = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "inspect",
            "charge_invoice",
            "submitCheckout",
            "reconcile_invoices",
            "RecordLedgerEntry",
            "trn_invoices",
        ])
        .output()
        .expect("inspect multilang");
    assert_eq!(insp.status.code(), Some(0));
    let insp_txt = String::from_utf8_lossy(&insp.stdout);
    for needle in [
        "=== SYMBOL: service/billing.rs :: charge_invoice",
        "=== SYMBOL: checkout.ts :: submitCheckout",
        "=== SYMBOL: reconcile.py :: reconcile_invoices",
        "=== SYMBOL: ledger/entry.go :: RecordLedgerEntry",
        "=== DB TABLE: trn_invoices [state | ddl_fallback]",
    ] {
        assert!(
            insp_txt.contains(needle),
            "multi-lang inspect missing `{needle}`:\n{insp_txt}"
        );
    }

    // Create & verify OKF feature concept anchored to `charge_invoice` and `trn_invoices`
    let kb_write = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "features/invoice-billing",
            "--type",
            "Feature",
            "--title",
            "Invoice Billing Flow",
            "--desc",
            "Charges customer invoices and records ledger state.",
            "--aliases",
            "請求確定,charge_invoice",
            "--source",
            "s1=code://src/service/billing.rs#charge_invoice",
            "--source",
            "s2=db://trn_invoices#id,account_id,amount_cents,status",
            "--body",
            "# Invoice Billing\n\n## Charge Logic\nExecutes `charge_invoice`[^s1] and updates `trn_invoices`[^s2].\n",
        ])
        .output()
        .expect("kb write");
    assert_eq!(kb_write.status.code(), Some(0));
    let kb_verify = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "verify",
            "features/invoice-billing",
            "--by",
            "human:bob",
        ])
        .output()
        .expect("kb verify");
    assert_eq!(kb_verify.status.code(), Some(0));

    // Rebase + cherry-pick Git workflow
    git(root, &["checkout", "-b", "feature/reconcile"]);
    write_file(
        root,
        "scripts/reconcile.py",
        r#"def reconcile_invoices(batch_id: int) -> int:
    total = batch_id * 20
    return total
"#,
    );
    git(root, &["add", "scripts/reconcile.py"]);
    git_with_date(
        root,
        &["commit", "-m", "BILL-200 double batch weight"],
        "2026-01-05T10:00:00Z",
    );
    let pre_rebase_sha = git(root, &["rev-parse", "HEAD"]);

    // Advance main, plus create separate hotfix commit to cherry-pick
    git(root, &["checkout", "main"]);
    write_file(
        root,
        "pkg/ledger/entry.go",
        r#"package ledger

func RecordLedgerEntry(invoiceID int64, delta int64) int64 {
	if delta == 0 {
		return invoiceID
	}
	return invoiceID + delta
}
"#,
    );
    git(root, &["add", "pkg/ledger/entry.go"]);
    git_with_date(
        root,
        &["commit", "-m", "BILL-201 guard zero delta"],
        "2026-01-06T10:00:00Z",
    );

    git(root, &["checkout", "-b", "hotfix/checkout"]);
    write_file(
        root,
        "web/checkout.ts",
        r#"export function submitCheckout(cartId: string, amountCents: number): number {
  if (amountCents <= 0 || cartId.length === 0) {
    return 0;
  }
  return amountCents;
}
"#,
    );
    git(root, &["add", "web/checkout.ts"]);
    git_with_date(
        root,
        &["commit", "-m", "BILL-202 validate cartId on checkout"],
        "2026-01-07T10:00:00Z",
    );
    let hotfix_sha = git(root, &["rev-parse", "HEAD"]);

    // Sync BEFORE rebase so pre_rebase_sha enters SQLite, then rebase + cherry-pick + sync
    let pre_sync = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync"])
        .output()
        .expect("pre-rebase sync");
    assert_eq!(pre_sync.status.code(), Some(0));

    git(root, &["checkout", "feature/reconcile"]);
    git(root, &["rebase", "main"]);
    let post_rebase_sha = git(root, &["rev-parse", "HEAD"]);
    assert_ne!(pre_rebase_sha, post_rebase_sha);

    git(root, &["checkout", "main"]);
    git(root, &["merge", "--ff-only", "feature/reconcile"]);
    git(root, &["branch", "-d", "feature/reconcile"]);
    git(root, &["cherry-pick", &hotfix_sha]);
    git(root, &["branch", "-D", "hotfix/checkout"]);

    let post_sync = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync", "--json"])
        .output()
        .expect("post-rebase sync");
    assert_eq!(post_sync.status.code(), Some(0));

    // Old rebased commit SHA is marked reachable=false while rebased BILL-200 and cherry-picked BILL-202 appear on ticket inspect
    let old_sha_insp = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", &format!("commit:{}", &pre_rebase_sha[..7])])
        .output()
        .expect("inspect old sha");
    assert_eq!(old_sha_insp.status.code(), Some(0));
    let old_sha_txt = String::from_utf8_lossy(&old_sha_insp.stdout);
    assert!(
        old_sha_txt.contains("reachable=false"),
        "pre-rebase commit must be marked reachable=false:\n{old_sha_txt}"
    );

    let bill_insp = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "BILL-200", "BILL-202"])
        .output()
        .expect("inspect rebased & cherry-picked tickets");
    assert_eq!(bill_insp.status.code(), Some(0));
    let bill_txt = String::from_utf8_lossy(&bill_insp.stdout);
    assert!(
        bill_txt.contains("BILL-200")
            && bill_txt.contains(&post_rebase_sha[..7])
            && !bill_txt.contains(&pre_rebase_sha[..7])
            && bill_txt.contains("BILL-202"),
        "expected rebased post-rebase SHA and cherry-picked ticket without pre-rebase SHA:\n{bill_txt}"
    );

    // Pinpoint OKF staleness detection on `charge_invoice` modification (commit BILL-205)
    write_file(
        root,
        "src/service/billing.rs",
        r#"pub fn charge_invoice(account_id: i64, cents: i64) -> i64 {
    if cents <= 0 || account_id <= 0 {
        return 0;
    }
    account_id * 2 + cents
}
"#,
    );
    git(root, &["add", "src/service/billing.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "BILL-205 handle account validation"],
        "2026-01-10T10:00:00Z",
    );
    let sync_stale = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync"])
        .output()
        .expect("sync BILL-205");
    assert_eq!(sync_stale.status.code(), Some(0));

    let kb_stale = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check", "features/invoice-billing"])
        .output()
        .expect("kb check stale");
    assert_eq!(kb_stale.status.code(), Some(1));
    let stale_msg = String::from_utf8_lossy(&kb_stale.stdout);
    assert!(
        stale_msg.contains("[STALE]")
            && stale_msg.contains("[^s1]")
            && stale_msg.contains("Charge Logic")
            && stale_msg.contains("BILL-205"),
        "expected pinpoint section heading, line, footnote, and BILL-205 in kb check:\n{stale_msg}"
    );

    // Refresh hashes -> `--quiet-ok` exits 0 with empty stdout
    let kb_refresh = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "anchor",
            "features/invoice-billing",
            "--refresh-hashes",
        ])
        .output()
        .expect("kb anchor --refresh-hashes");
    assert_eq!(kb_refresh.status.code(), Some(0));

    let kb_quiet = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check", "features/invoice-billing", "--quiet-ok"])
        .output()
        .expect("kb check --quiet-ok");
    assert_eq!(kb_quiet.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&kb_quiet.stdout).trim().is_empty(),
        "expected empty stdout under --quiet-ok, got:\n{}",
        String::from_utf8_lossy(&kb_quiet.stdout)
    );

    // 1-turn `kcli brief "請求確定"` reaches OKF, code symbol, DB table (ddl_fallback), and ticket history within <=80 lines
    let brief_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["brief", "請求確定"])
        .output()
        .expect("brief 請求確定");
    assert_eq!(brief_out.status.code(), Some(0));
    let brief_txt = String::from_utf8_lossy(&brief_out.stdout);
    assert!(
        brief_txt.lines().count() <= 80,
        "brief must remain <=80 lines:\n{brief_txt}"
    );
    assert!(
        brief_txt.contains("features/invoice-billing")
            && brief_txt.contains("charge_invoice")
            && brief_txt.contains("trn_invoices")
            && brief_txt.contains("[warn: DB offline, showing migration DDL]")
            && brief_txt.contains("BILL-"),
        "expected 1-turn brief to include OKF, code, DDL fallback table, and ticket:\n{brief_txt}"
    );
}

#[test]
fn test_harness_hook_templates_behavior() {
    let manifest_root = repo_root();
    let templates_dir = manifest_root.join("templates/harness");

    // Validate bundled Skill and Claude Code settings JSON templates
    let skill_md = fs::read_to_string(templates_dir.join("SKILL.md")).expect("SKILL.md");
    for cmd in ["kcli brief", "kcli inspect", "kcli find", "kcli kb"] {
        assert!(skill_md.contains(cmd), "SKILL.md missing `{cmd}`");
    }
    let settings_raw = fs::read_to_string(templates_dir.join("claude-code-settings.example.json"))
        .expect("settings example json");
    let settings_json: JsonValue =
        serde_json::from_str(&settings_raw).expect("valid settings JSON");
    assert!(settings_json["hooks"]["PreToolUse"].is_array());
    assert!(settings_json["hooks"]["PostToolUse"].is_array());

    // Build temp repo to test hook execution with compiled `kcli` on PATH
    let dir = init_git_repo();
    let root = dir.path();
    write_file(
        root,
        "kcli.toml",
        "[project]\nname = \"hook-test\"\nokf_bundle = \"knowledge\"\n",
    );
    write_file(
        root,
        "src/lib.rs",
        "pub fn demo_fn(x: i32) -> i32 {\n    x + 1\n}\n",
    );
    write_file(
        root,
        "src/extra.rs",
        "pub fn helper_fn(x: i32) -> i32 {\n    x * 2\n}\npub fn extra_anchor(x: i32) -> i32 {\n    x + 3\n}\n",
    );
    git(root, &["add", "."]);
    git_with_date(
        root,
        &["commit", "-m", "HOOK-1 init"],
        "2026-01-01T10:00:00Z",
    );

    let kcli_dir = Path::new(kcli_bin()).parent().unwrap();
    let old_path = std::env::var("PATH").unwrap_or_default();
    let hook_path_env = format!("{}:{}", kcli_dir.display(), old_path);

    let sync_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync"])
        .output()
        .expect("sync");
    assert_eq!(sync_out.status.code(), Some(0));

    let kb_w = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "features/demo",
            "--type",
            "Feature",
            "--title",
            "Demo Feature",
            "--source",
            "s1=code://src/lib.rs#demo_fn",
            "--body",
            "## Logic\nCalls `demo_fn`[^s1].\n",
        ])
        .output()
        .expect("kb write");
    assert_eq!(kb_w.status.code(), Some(0));

    let read_hook = templates_dir.join("hooks/read-okf-check.sh");
    let post_edit_hook = templates_dir.join("hooks/post-edit-okf-anchor.sh");
    let concept_abs = root.join("knowledge/features/demo.md");

    // 1. Fresh OKF concept -> read hook exits 0 silently
    let fresh_hook = Command::new("bash")
        .arg(&read_hook)
        .arg(&concept_abs)
        .env("PATH", &hook_path_env)
        .output()
        .expect("read-okf-check fresh");
    assert_eq!(fresh_hook.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&fresh_hook.stdout)
        .trim()
        .is_empty());

    // 2. index.md via Claude Code JSON stdin -> read hook skips silently with exit 0
    let idx_payload = format!(
        r#"{{"tool_input":{{"file_path":"{}"}}}}"#,
        root.join("knowledge/index.md").display()
    );
    let mut child = Command::new("bash")
        .arg(&read_hook)
        .env("PATH", &hook_path_env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn read hook stdin");
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(idx_payload.as_bytes())
        .unwrap();
    let idx_res = child.wait_with_output().unwrap();
    assert_eq!(idx_res.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&idx_res.stdout).trim().is_empty());

    // 3. Mutate anchored function -> read hook STILL exits 0 (non-blocking) AND prints [STALE] warning
    write_file(
        root,
        "src/lib.rs",
        "pub fn demo_fn(x: i32) -> i32 {\n    x + 999\n}\n",
    );
    let stale_hook = Command::new("bash")
        .arg(&read_hook)
        .arg(&concept_abs)
        .env("PATH", &hook_path_env)
        .output()
        .expect("read-okf-check stale");
    assert_eq!(stale_hook.status.code(), Some(0));
    let stale_out = String::from_utf8_lossy(&stale_hook.stdout);
    assert!(
        stale_out.contains("[STALE]") && stale_out.contains("[^s1]"),
        "expected read hook to inject STALE warning on stdout:\n{stale_out}"
    );

    // Also test stale hook via JSON stdin when `jq` is absent (`python3` JSON fallback)
    #[cfg(unix)]
    let no_jq_dir = {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().expect("no_jq bin dir");
        std::os::unix::fs::symlink(kcli_bin(), d.path().join("kcli")).unwrap();
        for tool in ["bash", "cat", "basename", "dirname", "git", "awk"] {
            if let Ok(which_out) = Command::new("which").arg(tool).output() {
                let p = String::from_utf8_lossy(&which_out.stdout)
                    .trim()
                    .to_string();
                if !p.is_empty() {
                    let _ = std::os::unix::fs::symlink(p, d.path().join(tool));
                }
            }
        }
        if let Ok(py_out) = Command::new("python3")
            .args(["-c", "import sys; print(sys.executable, end='')"])
            .output()
        {
            let py_real = String::from_utf8_lossy(&py_out.stdout).trim().to_string();
            if !py_real.is_empty() {
                let py_wrapper = d.path().join("python3");
                fs::write(
                    &py_wrapper,
                    format!("#!/bin/sh\nexec \"{py_real}\" \"$@\"\n"),
                )
                .unwrap();
                fs::set_permissions(&py_wrapper, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        d
    };
    #[cfg(unix)]
    let no_jq_path = no_jq_dir.path().to_str().unwrap().to_string();
    #[cfg(not(unix))]
    let no_jq_path = hook_path_env.clone();

    let concept_payload = format!(
        r#"{{"tool_input":{{"file_path":"{}"}}}}"#,
        concept_abs.display()
    );
    let mut child2 = Command::new("bash")
        .arg(&read_hook)
        .env("PATH", &no_jq_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn read hook stale stdin without jq");
    child2
        .stdin
        .take()
        .unwrap()
        .write_all(concept_payload.as_bytes())
        .unwrap();
    let res2 = child2.wait_with_output().unwrap();
    assert_eq!(res2.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&res2.stdout).contains("[STALE]"),
        "expected python3 fallback in read hook to detect [STALE] without jq:\n{}",
        String::from_utf8_lossy(&res2.stdout)
    );

    // 4. Post-Edit hook adds unhashed/newly cited anchors safely via `--discover`
    // WITHOUT wiping existing `[STALE]` warnings on `[^s1]`!
    let existing_demo = fs::read_to_string(&concept_abs).unwrap();
    let edited_demo = existing_demo.replacen(
        "sources:\n",
        "sources:\n- id: s2\n  resource: code://src/extra.rs#extra_anchor\n",
        1,
    ) + "\nAlso calls `helper_fn`.\n";
    fs::write(&concept_abs, edited_demo).unwrap();

    let mut child_post = Command::new("bash")
        .arg(&post_edit_hook)
        .env("PATH", &no_jq_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn post-edit hook stdin without jq");
    child_post
        .stdin
        .take()
        .unwrap()
        .write_all(concept_payload.as_bytes())
        .unwrap();
    let anchor_hook = child_post.wait_with_output().unwrap();
    assert_eq!(anchor_hook.status.code(), Some(0));

    let demo_after_post = fs::read_to_string(&concept_abs).unwrap();
    assert!(
        demo_after_post.contains("code://src/extra.rs#helper_fn"),
        "expected post-edit hook to discover new `helper_fn` anchor:\n{demo_after_post}"
    );
    assert!(
        demo_after_post.matches("x-kcli-hash:").count() >= 3,
        "expected s1 (kept stale), s2 (filled), and helper_fn (discovered) to have hashes:\n{demo_after_post}"
    );

    let still_stale = Command::new("bash")
        .arg(&read_hook)
        .arg(&concept_abs)
        .env("PATH", &hook_path_env)
        .output()
        .expect("read-okf-check after safe post-edit discover");
    assert_eq!(still_stale.status.code(), Some(0));
    let still_stale_txt = String::from_utf8_lossy(&still_stale.stdout);
    assert!(
        still_stale_txt.contains("[STALE]") && still_stale_txt.contains("[^s1]"),
        "safe post-edit hook must NOT silently clear existing [STALE] warning on `s1`:\n{still_stale_txt}"
    );

    // Explicit `--refresh-hashes` clears the stale hash and makes read hook silent again
    let explicit_refresh = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "anchor", "features/demo", "--refresh-hashes"])
        .output()
        .expect("explicit refresh");
    assert_eq!(explicit_refresh.status.code(), Some(0));

    let after_anchor = Command::new("bash")
        .arg(&read_hook)
        .arg(&concept_abs)
        .env("PATH", &hook_path_env)
        .output()
        .expect("read-okf-check after explicit refresh");
    assert_eq!(after_anchor.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&after_anchor.stdout)
            .trim()
            .is_empty(),
        "expected read hook to return empty stdout after explicit anchor refresh, got:\n{}",
        String::from_utf8_lossy(&after_anchor.stdout)
    );

    // 5. Custom `[project].okf_bundle = "docs/kb"` is respected while files outside `docs/kb` are ignored
    let custom_dir = init_git_repo();
    let custom_root = custom_dir.path();
    write_file(
        custom_root,
        "kcli.toml",
        "[project]\nname = \"custom-bundle-hook\"\nokf_bundle = \"docs/kb\"\n",
    );
    write_file(
        custom_root,
        "src/lib.rs",
        "pub fn custom_op(v: i32) -> i32 { v + 1 }\npub fn custom_sub(v: i32) -> i32 { v + 2 }\n",
    );
    git(custom_root, &["add", "."]);
    git_with_date(
        custom_root,
        &["commit", "-m", "CB-1 init"],
        "2026-01-01T10:00:00Z",
    );
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(custom_root)
            .args(["sync"])
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(custom_root)
            .args([
                "kb",
                "write",
                "features/custom",
                "--type",
                "Feature",
                "--title",
                "Custom Bundle Concept",
                "--source",
                "s1=code://src/lib.rs#custom_op",
                "--body",
                "Calls `custom_op`[^s1] and `custom_sub`.\n",
            ])
            .status()
            .unwrap()
            .code(),
        Some(0)
    );

    let custom_concept = custom_root.join("docs/kb/features/custom.md");
    write_file(
        custom_root,
        "src/lib.rs",
        "pub fn custom_op(v: i32) -> i32 { v + 99 }\npub fn custom_sub(v: i32) -> i32 { v + 2 }\n",
    );
    let custom_read = Command::new("bash")
        .arg(&read_hook)
        .arg(&custom_concept)
        .env("PATH", &hook_path_env)
        .output()
        .unwrap();
    assert_eq!(custom_read.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&custom_read.stdout).contains("[STALE]"),
        "expected read hook to support custom okf_bundle `docs/kb`:\n{}",
        String::from_utf8_lossy(&custom_read.stdout)
    );

    let custom_post = Command::new("bash")
        .arg(&post_edit_hook)
        .arg(&custom_concept)
        .env("PATH", &hook_path_env)
        .output()
        .unwrap();
    assert_eq!(custom_post.status.code(), Some(0));
    let custom_md_after = fs::read_to_string(&custom_concept).unwrap();
    assert!(custom_md_after.contains("code://src/lib.rs#custom_sub"));

    write_file(
        custom_root,
        "knowledge/ignored_outside.md",
        "---\ntype: Feature\ntitle: Outside\n---\nNot inside docs/kb.\n",
    );
    let outside_res = Command::new("bash")
        .arg(&read_hook)
        .arg(custom_root.join("knowledge/ignored_outside.md"))
        .env("PATH", &hook_path_env)
        .output()
        .unwrap();
    assert_eq!(outside_res.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&outside_res.stdout)
        .trim()
        .is_empty());
}

#[test]
fn test_audit_slice6_security_idempotency_collisions_and_edge_cases() {
    use std::io::Write;
    use std::process::Stdio;

    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"[project]
name = "audit-slice6"
okf_bundle = "knowledge"

[paths]
exclude = ["secrets/**"]

[legacy]
notes_globs = ["docs/legacy/*.md"]
"#,
    );

    write_file(
        root,
        "src/lib.rs",
        "pub fn calc_rate(x: i32) -> i32 {\n    x + 1\n}\n",
    );

    write_file(
        root,
        "docs/legacy/glossary.md",
        r#"# Mixed Glossary

| English | Description |
| --- | --- |
| QuotaLimit | Monthly request quota cap |

| 用語 | 別名 | 説明 |
| --- | --- | --- |
| レート | rate_calc | 換算レート算出 |
"#,
    );

    write_file(
        root,
        "docs/legacy/feature_rate.md",
        r#"# Rate Spec
> - 最終確認日: 2025-11-20
> - 検索語: rate_kw
> - 参照ブランチ: main

Calculates via `calc_rate`.
"#,
    );

    // Pre-create native feature file that should NEVER be clobbered
    write_file(
        root,
        "knowledge/features/native-guard.md",
        "---\ntype: Feature\ntitle: Handcrafted Native Feature\nstatus: stable\n---\n\nAuthoritative manual content.\n",
    );
    write_file(
        root,
        "docs/legacy/native_guard.md",
        "# Legacy Duplicate\n- 最終確認日: 2025-01-01\n- 検索語: native\n- 参照ブランチ: main\nShould skip.\n",
    );

    git(root, &["add", "."]);
    git_with_date(
        root,
        &["commit", "-m", "AUDIT-1 init"],
        "2026-01-02T10:00:00Z",
    );

    // 1. Verify notes_globs does NOT hijack glossary.md, header collision is fixed, blockquote+bullet header works, and native file is protected
    let out1 = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync", "--migrate-legacy", "--json"])
        .output()
        .expect("migrate 1");
    assert_eq!(out1.status.code(), Some(0));
    let j1: JsonValue = serde_json::from_slice(&out1.stdout).unwrap();
    assert!(!root.join("knowledge/features/glossary.md").exists());

    let quota_gl = fs::read_to_string(root.join("knowledge/glossary/quotalimit.md")).unwrap();
    assert!(quota_gl.contains("type: Domain Term"));
    assert!(quota_gl.contains("Monthly request quota cap"));

    let rate_gl = fs::read_to_string(root.join("knowledge/glossary/rate-calc.md")).unwrap();
    assert!(rate_gl.contains("type: Domain Term"));

    let feat_rate = fs::read_to_string(root.join("knowledge/features/feature-rate.md")).unwrap();
    assert!(feat_rate.contains("2025-11-20T00:00:00Z"), "{feat_rate}");
    assert!(feat_rate.contains("rate_kw"), "{feat_rate}");
    assert!(
        feat_rate.contains("code://src/lib.rs#calc_rate"),
        "{feat_rate}"
    );
    assert!(feat_rate.contains("x-kcli-hash:"), "{feat_rate}");

    let native_after = fs::read_to_string(root.join("knowledge/features/native-guard.md")).unwrap();
    assert!(native_after.contains("Authoritative manual content."));
    assert!(
        j1["skipped_files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some("features/native-guard")),
        "expected features/native-guard in skipped_files: {:?}",
        j1
    );

    // 2. Mutate anchored code and confirm re-running `--migrate-legacy` preserves stale x-kcli-hash!
    write_file(
        root,
        "src/lib.rs",
        "pub fn calc_rate(x: i32) -> i32 {\n    x + 777\n}\n",
    );
    let out2 = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync", "--migrate-legacy", "--json"])
        .output()
        .expect("migrate rerun after edit");
    assert_eq!(out2.status.code(), Some(0));

    let chk_stale = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check", "features/feature-rate"])
        .output()
        .expect("kb check stale");
    assert_eq!(chk_stale.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&chk_stale.stdout).contains("[STALE]"),
        "expected [STALE] warning preserved across --migrate-legacy rerun:\n{}",
        String::from_utf8_lossy(&chk_stale.stdout)
    );

    // 3. Cross-invocation slug collision & external `--from` exclusions + symlink rejections
    let ext_outside = tempfile::tempdir().expect("outside");
    write_file(
        ext_outside.path(),
        "sub/evil_note.md",
        "# Evil\n- 最終確認日: 2025-01-01\n- 検索語: evil\n- 参照ブランチ: main\nNo.\n",
    );

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(ext_outside.path(), root.join("docs/evil_dir_link")).unwrap();
        for bad_from in [
            "docs/evil_dir_link",
            "docs/evil_dir_link/",
            "docs/evil_dir_link/sub",
            "docs/../docs/evil_dir_link/sub",
        ] {
            let bad = Command::new(kcli_bin())
                .current_dir(root)
                .args(["sync", "--migrate-legacy", "--from", bad_from])
                .output()
                .expect("bad symlink --from");
            assert_eq!(
                bad.status.code(),
                Some(2),
                "expected exit 2 refusing symlinked `--from {bad_from}`"
            );
        }
    }

    let ext2 = tempfile::tempdir().expect("ext2");
    write_file(
        ext2.path(),
        "feature_rate.md",
        "# External Rate v2\n- 最終確認日: 2025-12-05\n- 検索語: ext_rate\n- 参照ブランチ: release-2\nExternal note body.\n",
    );
    write_file(
        ext2.path(),
        "secrets/leak.md",
        "# Secret Leak\n- 最終確認日: 2025-12-05\n- 検索語: leak\n- 参照ブランチ: main\nExcluded.\n",
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(ext_outside.path(), ext2.path().join("linked_sub")).unwrap();

    let ext_out = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "sync",
            "--migrate-legacy",
            "--from",
            ext2.path().to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("ext2 migrate");
    assert_eq!(ext_out.status.code(), Some(0));
    assert!(!root.join("knowledge/features/leak.md").exists());
    assert!(!root.join("knowledge/features/evil-note.md").exists());

    // Original feature-rate.md keeps docs/legacy/feature_rate.md; new distinct source gets feature-rate-2.md
    let orig_rate = fs::read_to_string(root.join("knowledge/features/feature-rate.md")).unwrap();
    assert!(orig_rate.contains("x-kcli-migrated-from: docs/legacy/feature_rate.md"));
    let second_rate =
        fs::read_to_string(root.join("knowledge/features/feature-rate-2.md")).unwrap();
    assert!(second_rate.contains("External Rate v2"));

    // Re-running same ext2 updates feature-rate-2 idempotently without creating feature-rate-3
    let ext_rerun = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "sync",
            "--migrate-legacy",
            "--from",
            ext2.path().to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("ext2 rerun");
    assert_eq!(ext_rerun.status.code(), Some(0));
    assert!(!root.join("knowledge/features/feature-rate-3.md").exists());

    // A different external `--from` dir containing the same filename `feature_rate.md`
    // must NOT overwrite feature-rate-2; it allocates feature-rate-3 cleanly.
    let ext3 = tempfile::tempdir().expect("ext3");
    write_file(
        ext3.path(),
        "feature_rate.md",
        "# External Rate v3\n- 最終確認日: 2025-12-06\n- 検索語: ext_rate_3\n- 参照ブランチ: release-3\nThird external body.\n",
    );
    let ext3_out = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "sync",
            "--migrate-legacy",
            "--from",
            ext3.path().to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("ext3 migrate");
    assert_eq!(ext3_out.status.code(), Some(0));

    let second_still =
        fs::read_to_string(root.join("knowledge/features/feature-rate-2.md")).unwrap();
    assert!(second_still.contains("External Rate v2"));
    assert!(second_still.contains("x-kcli-migrated-from: ext:"));

    let third_rate = fs::read_to_string(root.join("knowledge/features/feature-rate-3.md")).unwrap();
    assert!(third_rate.contains("External Rate v3"));
    assert!(third_rate.contains("x-kcli-migrated-from: ext:"));

    let ext3_rerun = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "sync",
            "--migrate-legacy",
            "--from",
            ext3.path().to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("ext3 rerun");
    assert_eq!(ext3_rerun.status.code(), Some(0));
    assert!(!root.join("knowledge/features/feature-rate-4.md").exists());

    // 4. Hook jq empty string fallback & `--` option-injection safety + sync --status
    let templates_dir = repo_root().join("templates/harness/hooks");
    let read_hook = templates_dir.join("read-okf-check.sh");
    let post_hook = templates_dir.join("post-edit-okf-anchor.sh");
    let kcli_dir = Path::new(kcli_bin()).parent().unwrap();
    let hook_path_env = format!(
        "{}:{}",
        kcli_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let fallback_payload = format!(
        r#"{{"tool_input":{{"file_path":"","path":"{}"}}}}"#,
        root.join("knowledge/features/feature-rate.md").display()
    );
    let mut c1 = Command::new("bash")
        .arg(&read_hook)
        .env("PATH", &hook_path_env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    c1.stdin
        .take()
        .unwrap()
        .write_all(fallback_payload.as_bytes())
        .unwrap();
    let r1 = c1.wait_with_output().unwrap();
    assert_eq!(r1.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&r1.stdout).contains("[STALE]"),
        "expected read hook fallback to `.tool_input.path` when `file_path` is empty"
    );

    let mut c2 = Command::new("bash")
        .arg(&post_hook)
        .env("PATH", &hook_path_env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    c2.stdin
        .take()
        .unwrap()
        .write_all(fallback_payload.as_bytes())
        .unwrap();
    let r2 = c2.wait_with_output().unwrap();
    assert_eq!(r2.status.code(), Some(0));

    let dash_path = "-odd/knowledge/features/sample.md";
    let dash_res = Command::new("bash")
        .arg(&read_hook)
        .arg(dash_path)
        .current_dir(root)
        .env("PATH", &hook_path_env)
        .output()
        .unwrap();
    assert_eq!(dash_res.status.code(), Some(0));

    write_file(
        root,
        "-dash/knowledge/features/dash.md",
        "---\ntype: Feature\ntitle: Dash Concept\nstatus: stable\n---\n\nDash body.\n",
    );
    let dash_existing = Command::new("bash")
        .arg(&read_hook)
        .arg("-dash/knowledge/features/dash.md")
        .current_dir(root)
        .env("PATH", &hook_path_env)
        .output()
        .unwrap();
    assert_eq!(dash_existing.status.code(), Some(0));

    let st = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync", "--status", "--json"])
        .output()
        .unwrap();
    assert_eq!(st.status.code(), Some(0));
    let st_json: JsonValue = serde_json::from_slice(&st.stdout).unwrap();
    assert!(st_json["last_sync_ms"].is_u64());
}

#[test]
fn issue28_migrate_freshness_trust_tier_transitive_glossary_and_symlink_parent() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"[project]
name = "issue28-migrate"
okf_bundle = "knowledge"

[paths]
strip_prefixes = ["src/"]

[history]
ticket_patterns = ['PROJ-\d+']
doc_only_globs = ["docs/**"]
"#,
    );

    // Baseline commit C1 (2025-11-10) before legacy verification date (2025-11-20)
    write_file(
        root,
        "src/pity.rs",
        "pub fn expire_points(n: i32) -> i32 {\n    n + 1\n}\n",
    );
    write_file(
        root,
        "src/stable.rs",
        "pub fn keep_stable(n: i32) -> i32 {\n    n * 10\n}\n",
    );
    git(root, &["add", "."]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-10 baseline logic"],
        "2025-11-10T10:00:00Z",
    );
    let c1_sha = git(root, &["rev-parse", "--short=7", "HEAD"]);

    // Subsequent commit C2 (2026-01-15) mutates `expire_points` AFTER legacy verification date,
    // while leaving `keep_stable` untouched.
    write_file(
        root,
        "src/pity.rs",
        "pub fn expire_points(n: i32) -> i32 {\n    if n < 0 { return 0; }\n    n + 42\n}\n",
    );
    // Transitive 3-way glossary + synonym bridge
    write_file(
        root,
        "docs/legacy/glossary.md",
        "# Legacy Glossary\n\n| 用語 | 別名 | 説明 |\n| --- | --- | --- |\n| AlphaTerm | alpha_alias | Alpha description |\n| BetaTerm | beta_alias | Beta description |\n",
    );
    write_file(
        root,
        "docs/legacy/synonyms.txt",
        "bridge_term: alpha_alias, beta_alias, gamma_alias\n",
    );
    write_file(
        root,
        "docs/legacy/pity_note.md",
        "# 天井ポイント期限\n- 最終確認日: 2025-11-20\n- 検索語: pity, expire\n- 参照ブランチ: main\n\nCalls `expire_points` when season ends.\n",
    );
    write_file(
        root,
        "docs/legacy/stable_note.md",
        "# 固定ルール仕様\n- 最終確認日: 2025-11-20\n- 検索語: stable\n- 参照ブランチ: main\n\nCalls `keep_stable` safely.\n",
    );
    git(root, &["add", "."]);
    git_with_date(
        root,
        &[
            "commit",
            "-m",
            "PROJ-20 update expire_points after verified date",
        ],
        "2026-01-15T10:00:00Z",
    );
    let c2_sha = git(root, &["rev-parse", "--short=7", "HEAD"]);

    let mig = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync", "--migrate-legacy", "--json"])
        .output()
        .expect("sync --migrate-legacy");
    assert_eq!(mig.status.code(), Some(0));
    let mig_j: JsonValue = serde_json::from_slice(&mig.stdout).expect("json");

    // 1. Transitive 3-way glossary + synonym merge yields ONE unified concept with all 6 terms & both descriptions
    assert_eq!(
        mig_j["glossary_created"], 1,
        "expected transitive bridge to collapse glossary entries into 1 concept: {mig_j}"
    );
    let gl_path = root.join("knowledge/glossary/alphaterm.md");
    let gl_md = fs::read_to_string(&gl_path).unwrap();
    for tok in [
        "AlphaTerm",
        "alpha_alias",
        "BetaTerm",
        "beta_alias",
        "bridge_term",
        "gamma_alias",
        "Alpha description",
        "Beta description",
    ] {
        assert!(
            gl_md.contains(tok),
            "missing `{tok}` in merged glossary:\n{gl_md}"
        );
    }

    // 2. Migrated feature notes preserve `human_verified` trust_tier and baseline C1 commit SHA
    let pity_md = fs::read_to_string(root.join("knowledge/features/pity-note.md")).unwrap();
    assert!(
        pity_md.contains(&format!("x-kcli-commit: {c1_sha}")),
        "expected legacy baseline commit {c1_sha} stamped in pity-note.md:\n{pity_md}"
    );

    let okf_find = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "okf", "expire", "--json"])
        .output()
        .expect("find okf");
    assert_eq!(okf_find.status.code(), Some(0));
    let okf_j: JsonValue = serde_json::from_slice(&okf_find.stdout).expect("json");
    assert_eq!(
        okf_j["sub_queries"][0]["result"]["shown"][0]["trust_tier"], "human_verified",
        "legacy verified concept must retain human_verified trust tier: {okf_j}"
    );

    let stable_find = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "okf", "keep_stable", "--json"])
        .output()
        .expect("find stable okf");
    let st_okf_j: JsonValue = serde_json::from_slice(&stable_find.stdout).expect("json");
    assert_eq!(
        st_okf_j["sub_queries"][0]["result"]["shown"][0]["trust_tier"],
        "human_verified"
    );

    // 3. Immediate `kb check` catches pre-migration staleness on `pity-note` (C2 modified `expire_points` after 2025-11-20)
    // while unchanged `stable-note` stays FRESH (exit 0).
    let chk_stale = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check", "features/pity-note"])
        .output()
        .expect("kb check pity-note");
    assert_eq!(chk_stale.status.code(), Some(1));
    let chk_txt = String::from_utf8_lossy(&chk_stale.stdout);
    assert!(
        chk_txt.contains("[STALE]")
            && chk_txt.contains("expire_points")
            && chk_txt.contains(&c2_sha),
        "expected immediate [STALE] citing C2 ({c2_sha}) after --migrate-legacy:\n{chk_txt}"
    );

    let chk_fresh = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check", "features/stable-note"])
        .output()
        .expect("kb check stable-note");
    assert_eq!(
        chk_fresh.status.code(),
        Some(0),
        "unchanged note verified on 2025-11-20 must pass kb check:\n{}",
        String::from_utf8_lossy(&chk_fresh.stdout)
    );

    // 4. Symlinked parent directory for `--from` succeeds while direct symlinks & repo-internal escapes are refused
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let real_base = tempfile::tempdir().expect("real_base");
        write_file(
            real_base.path(),
            "ext_legacy/ext_note.md",
            "# External Parent Test\n- 最終確認日: 2025-12-01\n- 検索語: ext_parent\n- 参照ブランチ: main\nBody text.\n",
        );

        let link_host = tempfile::tempdir().expect("link_host");
        let sym_parent = link_host.path().join("sym_parent");
        symlink(real_base.path(), &sym_parent).unwrap();

        let from_sym_parent = sym_parent.join("ext_legacy");
        let ok_ext = Command::new(kcli_bin())
            .current_dir(root)
            .args([
                "sync",
                "--migrate-legacy",
                "--from",
                from_sym_parent.to_str().unwrap(),
                "--json",
            ])
            .output()
            .expect("--from under symlinked parent");
        assert_eq!(
            ok_ext.status.code(),
            Some(0),
            "symlinked parent dir for --from must succeed:\nstderr={}",
            String::from_utf8_lossy(&ok_ext.stderr)
        );
        assert!(root.join("knowledge/features/ext-note.md").is_file());

        let direct_link = link_host.path().join("direct_link");
        symlink(real_base.path().join("ext_legacy"), &direct_link).unwrap();
        let bad_direct = Command::new(kcli_bin())
            .current_dir(root)
            .args([
                "sync",
                "--migrate-legacy",
                "--from",
                direct_link.to_str().unwrap(),
            ])
            .output()
            .expect("--from direct symlink");
        assert_eq!(bad_direct.status.code(), Some(2));

        // Repo-internal symlink accessed via symlinked repo parent must still be refused
        symlink(real_base.path(), root.join("docs/evil_link")).unwrap();
        let repo_alias = link_host.path().join("repo_alias");
        symlink(root, &repo_alias).unwrap();
        let via_alias_escape = repo_alias.join("docs/evil_link/ext_legacy");
        let bad_alias_escape = Command::new(kcli_bin())
            .current_dir(root)
            .args([
                "sync",
                "--migrate-legacy",
                "--from",
                via_alias_escape.to_str().unwrap(),
            ])
            .output()
            .expect("--from repo alias symlink escape");
        assert_eq!(bad_alias_escape.status.code(), Some(2));
    }
}

#[test]
fn issue28_v1_1_hardening_full_e2e_regression() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"[project]
name = "v1-1-full-e2e"
okf_bundle = "knowledge"

[paths]
strip_prefixes = ["src/"]

[history]
ticket_patterns = ['PROJ-\d+']
doc_only_globs = ["docs/**"]
"#,
    );

    // 1. `.gitignore` excluded tree
    write_file(root, ".gitignore", "ignored_build/\n.git/\n");
    write_file(
        root,
        "ignored_build/secret.rs",
        "pub fn ignored_secret_sym() -> i32 { 999 }\n",
    );

    // Core modules including `src/okf.rs::sync_okf` (`::` prefix resolution) & swap target
    write_file(root, "src/okf.rs", "pub fn sync_okf() -> i32 {\n    1\n}\n");
    write_file(
        root,
        "src/gacha.rs",
        "pub fn draw_lottery(pt: i32) -> i32 {\n    let a = pt + 1;\n    let b = a * 2;\n    b\n}\n",
    );
    write_file(
        root,
        "docs/rules.md",
        "# ガチャ仕様\n交換ポイントの期限切れは当たりと引き換えに処理する。\n",
    );

    git(root, &["add", "kcli.toml", ".gitignore", "src/", "docs/"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-10 初期ガチャ実装と当たり引き換え"],
        "2025-11-10T10:00:00Z",
    );

    // Squash-merge PR without PROJ ID (`pr:42`)
    write_file(
        root,
        "src/pity.rs",
        "pub fn expire_pity_rule(x: i32) -> i32 {\n    x + 1\n}\n",
    );
    git(root, &["add", "src/pity.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "feat: add pity batch for 期限切れ (#42)"],
        "2025-11-15T10:00:00Z",
    );

    // Pure line-swap commit (same line count added & removed)
    write_file(
        root,
        "src/gacha.rs",
        "pub fn draw_lottery(pt: i32) -> i32 {\n    let b = a * 2;\n    let a = pt + 1;\n    b\n}\n",
    );
    git(root, &["add", "src/gacha.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-77 reorder draw steps (#77)"],
        "2025-11-18T10:00:00Z",
    );
    let swap_sha = git(root, &["rev-parse", "--short=7", "HEAD"]);

    // Post-verification mutation (2026-01-15) to verify migrated staleness
    write_file(
        root,
        "src/pity.rs",
        "pub fn expire_pity_rule(x: i32) -> i32 {\n    x + 99\n}\n",
    );
    write_file(
        root,
        "docs/legacy/pity_spec.md",
        "# 天井期限仕様\n- 最終確認日: 2025-11-20\n- 検索語: 期限切れ, pity\n- 参照ブランチ: main\n\nUses `expire_pity_rule` for 期限切れ.\n",
    );
    git(root, &["add", "src/pity.rs", "docs/legacy/pity_spec.md"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-88 期限切れルールを本番値へ変更"],
        "2026-01-15T10:00:00Z",
    );

    // Run `--migrate-legacy` + verify item #7 (post-migration staleness & `human_verified` tier)
    let mig_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync", "--migrate-legacy", "--json"])
        .output()
        .expect("migrate-legacy");
    assert_eq!(mig_out.status.code(), Some(0));

    let chk_migrated = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check", "features/pity-spec"])
        .output()
        .expect("kb check pity-spec");
    assert_eq!(chk_migrated.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&chk_migrated.stdout).contains("[STALE]"));

    // Item #1: `.gitignore` excluded file never appears in symbols or refs
    let sym_ignored = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "symbols", "ignored_secret_sym", "--json"])
        .output()
        .unwrap();
    let sj: JsonValue = serde_json::from_slice(&sym_ignored.stdout).unwrap();
    assert_eq!(sj["sub_queries"][0]["result"]["total_hits"], 0);

    let ref_ignored = Command::new(kcli_bin())
        .current_dir(root)
        .args(["find", "--in", "refs", "ignored_secret_sym", "--json"])
        .output()
        .unwrap();
    let rj: JsonValue = serde_json::from_slice(&ref_ignored.stdout).unwrap();
    assert_eq!(rj["sub_queries"][0]["result"]["total_hits"], 0);

    // Item #2: Japanese okurigana & short hiragana queries work across tickets & brief
    for ja_q in ["期限切れ", "当たり", "引き換え"] {
        let fq = Command::new(kcli_bin())
            .current_dir(root)
            .args(["find", "--in", "tickets", ja_q, "--json"])
            .output()
            .unwrap();
        assert_eq!(fq.status.code(), Some(0));
        let fj: JsonValue = serde_json::from_slice(&fq.stdout).unwrap();
        assert!(
            fj["sub_queries"][0]["result"]["total_hits"]
                .as_u64()
                .unwrap()
                >= 1,
            "expected Japanese query `{ja_q}` to match >=1 ticket: {fj}"
        );
    }

    // Item #3: Squash-merge PR extraction `#42` -> `pr:42` and `#77` -> `PROJ-77`
    let pr_insp = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "#42", "#77", "--json"])
        .output()
        .unwrap();
    assert_eq!(pr_insp.status.code(), Some(0));
    let pj: JsonValue = serde_json::from_slice(&pr_insp.stdout).unwrap();
    assert_eq!(pj["items"][0]["ticket_id"], "pr:42");
    assert_eq!(pj["items"][1]["ticket_id"], "PROJ-77");

    // Item #4: Line-swap commit records positive effective_loc & modified symbol
    let swap_tkt_insp = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "PROJ-77", "--json"])
        .output()
        .unwrap();
    assert_eq!(swap_tkt_insp.status.code(), Some(0));
    let swt: JsonValue = serde_json::from_slice(&swap_tkt_insp.stdout).unwrap();
    assert!(
        swt["items"][0]["total_effective_loc"].as_i64().unwrap() > 0
            && swt["items"][0]["commits"][0]["effective_loc"]
                .as_i64()
                .unwrap()
                > 0,
        "line-swap ticket must record >0 effective_loc: {swt}"
    );

    let swap_insp = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", &format!("commit:{swap_sha}"), "--json"])
        .output()
        .unwrap();
    assert_eq!(swap_insp.status.code(), Some(0));
    let swj: JsonValue = serde_json::from_slice(&swap_insp.stdout).unwrap();
    assert!(
        swj["items"][0]["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| {
                s["symbol_qname"] == "draw_lottery"
                    && (s["added_lines"].as_i64().unwrap_or(0)
                        + s["deleted_lines"].as_i64().unwrap_or(0))
                        > 0
            }),
        "line-swap commit must record modified `draw_lottery` with >0 changed lines: {swj}"
    );

    // Item #6: Non-TTY `kb write` never hangs (`Stdio::null()` and `--stdin`)
    let kb_null = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "features/gacha",
            "--type",
            "Feature",
            "--title",
            "Gacha Spec",
            "--body",
            "Direct body without TTY hang.",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(kb_null.status.code(), Some(0));

    let mut kb_pipe = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "features/stdin-note",
            "--type",
            "Feature",
            "--title",
            "Stdin Spec",
            "--stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    kb_pipe
        .stdin
        .take()
        .unwrap()
        .write_all(b"Body supplied from pipe.")
        .unwrap();
    let pipe_res = kb_pipe.wait_with_output().unwrap();
    assert_eq!(pipe_res.status.code(), Some(0));

    // Item #5: `okf::sync_okf` resolves symbol while `okf:features/gacha` resolves OKF concept
    let colon_insp = Command::new(kcli_bin())
        .current_dir(root)
        .args(["inspect", "okf::sync_okf", "okf:features/gacha", "--json"])
        .output()
        .unwrap();
    assert_eq!(colon_insp.status.code(), Some(0));
    let cj: JsonValue = serde_json::from_slice(&colon_insp.stdout).unwrap();
    assert_eq!(cj["items"][0]["kind"], "symbol");
    assert_eq!(cj["items"][0]["file_path"], "src/okf.rs");
    assert_eq!(cj["items"][1]["kind"], "okf");
    assert_eq!(cj["items"][1]["concept_id"], "features/gacha");
}
