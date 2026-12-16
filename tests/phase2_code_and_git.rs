use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use kcli::code_intel::{
    compute_effective_diff_counts, detect_language, list_files_at_ref, load_or_parse_blob,
    parse_source_in_memory, resolve_file_at_ref, resolve_file_at_ref_ro,
    resolve_git_blob_by_sha_ro, resolve_worktree_file, sync_worktree_code, CodeIntelError,
    SymbolKind,
};
use kcli::config::CompiledConfig;
use kcli::engine::{
    run_brief, run_find, sync_incremental, BriefRequest, FindAxisKind, FindRequest, FindSortKind,
};
use kcli::format::FindAxisResultDto;
use kcli::git_ingest::sync_git_history;
use kcli::store::tokenizer::encode_fts_term;
use kcli::store::Store;
use tempfile::TempDir;

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git command executes");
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
        .expect("git command executes");
    assert!(
        out.status.success(),
        "git {:?} failed: stdout={}, stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_git_repo(default_branch: &str) -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    git(root, &["init", "-b", default_branch]);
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
fn test_multilang_treesitter_and_lexical_fallback_extraction() {
    type LangCase = (
        &'static str,
        &'static str,
        &'static str,
        &'static [&'static str],
        &'static [&'static str],
    );
    let cases: &[LangCase] = &[
        (
            "src/lib.rs",
            "rust",
            r#"
/// Handles pity calculation.
/// Uses retry loop internally.
pub struct PityEngine {
    pub limit: usize,
}
impl PityEngine {
    pub fn expire_points(&self, count: i32) -> i32 {
        helper_calc(count)
    }
}
fn helper_calc(v: i32) -> i32 {
    v + 1
}
"#,
            &["PityEngine", "PityEngine.expire_points", "helper_calc"],
            &["helper_calc"],
        ),
        (
            "service/pity.go",
            "go",
            r#"package service

type PityService struct {
	Limit int
}

// ExpireExchangePoints clears expired pity points.
func (s *PityService) ExpireExchangePoints(userID int64) int {
	return normalizeUserCount(userID)
}

func normalizeUserCount(v int64) int {
	return int(v)
}
"#,
            &[
                "PityService",
                "PityService.ExpireExchangePoints",
                "normalizeUserCount",
            ],
            &["normalizeUserCount"],
        ),
        (
            "web/auth.ts",
            "typescript",
            r#"
export class TokenService {
    verifyJwt(token: string): boolean {
        return validateSignature(token);
    }
}
export function validateSignature(t: string): boolean {
    return t.length > 0;
}
"#,
            &[
                "TokenService",
                "TokenService.verifyJwt",
                "validateSignature",
            ],
            &["validateSignature"],
        ),
        (
            "web/panel.tsx",
            "tsx",
            r#"
export function RewardPanel() {
    return renderBadge("pity");
}
function renderBadge(label: string) {
    return <span>{label}</span>;
}
"#,
            &["RewardPanel", "renderBadge"],
            &["renderBadge"],
        ),
        (
            "web/legacy.js",
            "javascript",
            r#"
class QueueWorker {
    runTask(job) {
        return executeJob(job);
    }
}
function executeJob(j) {
    return j;
}
"#,
            &["QueueWorker", "QueueWorker.runTask", "executeJob"],
            &["executeJob"],
        ),
        (
            "app/worker.py",
            "python",
            r#"
class RewardWorker:
    def process_batch(self, items):
        return count_valid(items)

def count_valid(items):
    return len(items)
"#,
            &["RewardWorker", "RewardWorker.process_batch", "count_valid"],
            &["count_valid"],
        ),
        (
            "app/OrderRepo.php",
            "php",
            r#"<?php
class OrderRepo {
    public function findOrder($id) {
        return fetchRow($id);
    }
}
function fetchRow($id) {
    return $id;
}
"#,
            &["OrderRepo", "OrderRepo.findOrder", "fetchRow"],
            &["fetchRow"],
        ),
        (
            "src/PayController.java",
            "java",
            r#"
public class PayController {
    public int charge(int amount) {
        return applyFee(amount);
    }
    private int applyFee(int v) {
        return v + 10;
    }
}
"#,
            &[
                "PayController",
                "PayController.charge",
                "PayController.applyFee",
            ],
            &["applyFee"],
        ),
        (
            "src/Billing.cs",
            "csharp",
            r#"
public class BillingHandler {
    public int ProcessInvoice(int total) {
        return ComputeTax(total);
    }
    private int ComputeTax(int v) {
        return v / 10;
    }
}
"#,
            &[
                "BillingHandler",
                "BillingHandler.ProcessInvoice",
                "BillingHandler.ComputeTax",
            ],
            &["ComputeTax"],
        ),
        (
            "lib/cache.rb",
            "ruby",
            r#"
class CacheStore
  def fetch_key(k)
    lookup_raw(k)
  end
end
def lookup_raw(k)
  k
end
"#,
            &["CacheStore", "CacheStore.fetch_key", "lookup_raw"],
            &["lookup_raw"],
        ),
        (
            "native/crc.c",
            "c",
            r#"
struct CrcState {
    int seed;
};
int compute_crc(int x) {
    return mix_bits(x);
}
int mix_bits(int v) {
    return v ^ 0x55;
}
"#,
            &["CrcState", "compute_crc", "mix_bits"],
            &["mix_bits"],
        ),
        (
            "native/engine.cpp",
            "cpp",
            r#"
class GraphEngine {
public:
    int runStep(int x) {
        return clampVal(x);
    }
};
int clampVal(int v) {
    return v > 0 ? v : 0;
}
"#,
            &["GraphEngine", "GraphEngine.runStep", "clampVal"],
            &["clampVal"],
        ),
        (
            "android/Billing.kt",
            "lexical",
            r#"
// Billing fallback service
class KotlinBilling {
    fun chargeCard(amount: Int): Int {
        return verify_limit(amount)
    }
}
"#,
            &["KotlinBilling", "KotlinBilling.chargeCard"],
            &["verify_limit"],
        ),
    ];

    for &(path, expected_lang, src, expected_qnames, expected_refs) in cases {
        assert_eq!(
            detect_language(path),
            expected_lang,
            "lang mismatch for {path}"
        );
        let parsed = parse_source_in_memory(path, src.as_bytes());
        assert_eq!(
            parsed.lang, expected_lang,
            "parsed lang mismatch for {path}"
        );

        let qnames: BTreeSet<&str> = parsed
            .symbols
            .iter()
            .map(|s| s.symbol_qname.as_str())
            .collect();
        for &req in expected_qnames {
            assert!(
                qnames.contains(req),
                "missing symbol `{req}` in {path}; found: {qnames:?}"
            );
        }

        let ref_targets: BTreeSet<&str> =
            parsed.refs.iter().map(|r| r.target_name.as_str()).collect();
        for &req_ref in expected_refs {
            assert!(
                ref_targets.contains(req_ref),
                "missing ref `{req_ref}` in {path}; found: {ref_targets:?}"
            );
        }
    }

    // Verify doc_start_line and enclosing_qname on Rust example explicitly
    let rust_parsed = parse_source_in_memory("src/lib.rs", cases[0].2.as_bytes());
    let pity_sym = rust_parsed
        .symbols
        .iter()
        .find(|s| s.symbol_qname == "PityEngine" && s.kind == SymbolKind::Container)
        .expect("PityEngine struct");
    assert_eq!(pity_sym.doc_start_line, 2);
    assert_eq!(pity_sym.start_line, 4);

    let call_ref = rust_parsed
        .refs
        .iter()
        .find(|r| r.target_name == "helper_calc" && !r.is_definition)
        .expect("call ref to helper_calc");
    assert_eq!(call_ref.enclosing_qname, "PityEngine.expire_points");

    let def_ref = rust_parsed
        .refs
        .iter()
        .find(|r| r.target_name == "helper_calc" && r.is_definition)
        .expect("definition ref of helper_calc");
    assert_eq!(def_ref.enclosing_qname, "helper_calc");
}

#[test]
fn test_norm_ast_hash_invariance_and_effective_diff_lines() {
    let v1 = r#"
pub fn compute_bonus(points: i32) -> i32 {
    let base = points * 2;
    base + 10
}
"#;
    let v2_comments_ws_ast = r#"
// Added doc comment
pub fn compute_bonus(   points: i32 ) -> i32 {
    /* inline comment */
    let   base =   points * 2;

    // another comment
    base + 10
}
"#;
    let v2_comments_ws_lines = r#"
// Added doc comment
pub fn compute_bonus(points: i32) -> i32 {
    /* inline comment */
        let   base =   points * 2;

    // another comment
        base + 10
}
"#;
    let v3_logic_change = r#"
// Added doc comment
pub fn compute_bonus(points: i32) -> i32 {
    let base = points * 3;
    let bonus = 5;
    base + 10 + bonus
}
"#;

    let p1 = parse_source_in_memory("src/bonus.rs", v1.as_bytes());
    let p2 = parse_source_in_memory("src/bonus.rs", v2_comments_ws_ast.as_bytes());
    let p3 = parse_source_in_memory("src/bonus.rs", v3_logic_change.as_bytes());

    assert_eq!(
        p1.symbols[0].norm_ast_hash, p2.symbols[0].norm_ast_hash,
        "norm_ast_hash must ignore comments and whitespace"
    );
    assert_ne!(
        p1.symbols[0].norm_ast_hash, p3.symbols[0].norm_ast_hash,
        "norm_ast_hash must change when semantics change"
    );

    let (add_ws, del_ws) = compute_effective_diff_counts(v1, v2_comments_ws_lines);
    assert_eq!((add_ws, del_ws), (0, 0));

    let (add_ch, del_ch) = compute_effective_diff_counts(v1, v3_logic_change);
    assert!(add_ch >= 3 && del_ch >= 2, "got add={add_ch}, del={del_ch}");
}

#[test]
fn test_blob_cache_worktree_dirty_ref_and_exclusions() {
    let dir = init_git_repo("main");
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[paths]
exclude = ["vendor/**", "secrets/**", "**/generated/**"]
"#,
    );
    write_file(
        root,
        "src/app.rs",
        "pub fn committed_fn() -> i32 {\n    1\n}\n",
    );
    write_file(
        root,
        "vendor/lib.rs",
        "pub fn vendor_fn() -> i32 {\n    99\n}\n",
    );
    write_file(
        root,
        "secrets/key.rs",
        "pub fn secret_key() -> &'static str {\n    \"topsecret\"\n}\n",
    );
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "PROJ-1 Initial commit"]);

    let cfg = CompiledConfig::load_for_repo_root(root).expect("load config");
    let store = Store::open_rw(&cfg.index_path()).expect("open rw store");

    // 1. Worktree sync indexes src/app.rs and strictly skips vendor/** and secrets/**
    let files = list_files_at_ref(&cfg, None).expect("list worktree files");
    assert!(files.contains(&"src/app.rs".to_string()));
    assert!(!files.iter().any(|p| p.starts_with("vendor/")));
    assert!(!files.iter().any(|p| p.starts_with("secrets/")));

    let indexed = sync_worktree_code(&cfg, &store).expect("sync worktree");
    assert!(indexed >= 1);

    let excluded_count: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM worktree_stat_cache WHERE file_path LIKE 'vendor/%' OR file_path LIKE 'secrets/%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(excluded_count, 0);

    // 2. worktree_stat_cache hit + blob cache hit without calling loader again
    let p_cached = resolve_worktree_file(&cfg, &store, "src/app.rs")
        .expect("cached worktree resolve")
        .expect("Some(ParsedBlob)");
    let blob_sha = p_cached.blob_sha.clone();
    let p_from_blob_cache = load_or_parse_blob(&store, &blob_sha, "src/app.rs", || {
        Err(CodeIntelError::Git(
            "loader should NOT run on cache hit".into(),
        ))
    })
    .expect("blob cache hit must not invoke loader");
    assert_eq!(p_from_blob_cache.symbols[0].symbol_qname, "committed_fn");

    // Excluded path returns None cleanly
    assert!(resolve_worktree_file(&cfg, &store, "secrets/key.rs")
        .unwrap()
        .is_none());
    assert!(
        resolve_file_at_ref(&cfg, &store, "vendor/lib.rs", Some("HEAD"))
            .unwrap()
            .is_none()
    );

    // 3. Uncommitted dirty worktree edit vs `--ref HEAD`
    write_file(
        root,
        "src/app.rs",
        "pub fn dirty_unsaved_fn() -> i32 {\n    42\n}\n",
    );
    let (dirty_parsed, dirty_text) = resolve_file_at_ref(&cfg, &store, "src/app.rs", None)
        .expect("dirty resolve")
        .expect("Some");
    assert!(dirty_text.contains("dirty_unsaved_fn"));
    assert!(dirty_parsed
        .symbols
        .iter()
        .any(|s| s.symbol_qname == "dirty_unsaved_fn"));

    let (head_parsed, head_text) = resolve_file_at_ref(&cfg, &store, "src/app.rs", Some("HEAD"))
        .expect("HEAD resolve")
        .expect("Some");
    assert!(head_text.contains("committed_fn"));
    assert!(head_parsed
        .symbols
        .iter()
        .any(|s| s.symbol_qname == "committed_fn"));
    assert!(!head_parsed
        .symbols
        .iter()
        .any(|s| s.symbol_qname == "dirty_unsaved_fn"));
}

#[test]
fn test_git_ingest_skip_ff_rebase_branch_delete_cherry_pick_revert_overflow_and_exclusions() {
    let dir = init_git_repo("main");
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[paths]
exclude = ["vendor/**", "secrets/**"]

[history]
release_branches = ["main", "release/*"]
release_notes_glob = "docs/releases/**"
doc_only_globs = ["docs/**", "**/*.md"]
"#,
    );
    write_file(
        root,
        "src/billing.rs",
        "pub fn old_calc(v: i32) -> i32 {\n    let step1 = v + 1;\n    step1 * 2\n}\n",
    );
    write_file(root, "secrets/prod.key", "SECRET_VALUE=12345\n");
    git(root, &["add", "."]);
    let c1 = {
        git_with_date(
            root,
            &["commit", "-m", "[STG] PROJ-10 Initial billing engine"],
            "2026-01-01T10:00:00Z",
        );
        git(root, &["rev-parse", "HEAD"])
    };

    let cfg = CompiledConfig::load_for_repo_root(root).expect("config");
    let store = Store::open_rw(&cfg.index_path()).expect("store");

    // 1. Initial sync
    let st1 = sync_git_history(&cfg, &store).expect("initial sync");
    assert!(!st1.skipped);
    assert_eq!(st1.new_commits, 1);

    // Excluded file must NOT exist in commit_files, commit_symbols, or search_body
    let secret_files: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM commit_files WHERE file_path LIKE 'secrets/%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(secret_files, 0);
    let search_body_1: String = store
        .conn()
        .query_row(
            "SELECT search_body FROM tickets WHERE ticket_id = 'PROJ-10'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!search_body_1.contains("secrets/prod.key"));

    // Prefix stripped on title
    let title_1: String = store
        .conn()
        .query_row(
            "SELECT title FROM tickets WHERE ticket_id = 'PROJ-10'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(title_1, "PROJ-10 Initial billing engine");

    // 2. Second sync with no ref changes -> fast-skip
    let st2 = sync_git_history(&cfg, &store).expect("second sync");
    assert!(st2.skipped);
    assert_eq!(st2.new_commits, 0);

    // 3. Fast-forward commit modifying with comments only + symbol rename (`old_calc` -> `new_calc`) + doc_only + revert
    write_file(
        root,
        "src/billing.rs",
        "// whitespace/comment edit only\npub fn old_calc(v: i32) -> i32 {\n    let   step1 = v + 1;\n    step1 * 2\n}\n",
    );
    git(root, &["add", "src/billing.rs"]);
    git_with_date(
        root,
        &[
            "commit",
            "-m",
            "PROJ-10 Comment formatting only\n\nParent: PROJ-1",
        ],
        "2026-01-02T10:00:00Z",
    );
    let c_comment = git(root, &["rev-parse", "HEAD"]);

    // In-file symbol rename (same body >= 2 lines, different name)
    write_file(
        root,
        "src/billing.rs",
        "pub fn new_calc(v: i32) -> i32 {\n    let step1 = v + 1;\n    step1 * 2\n}\n",
    );
    git(root, &["add", "src/billing.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-11 Rename old_calc to new_calc"],
        "2026-01-03T10:00:00Z",
    );
    let c_rename = git(root, &["rev-parse", "HEAD"]);

    // doc_only commit
    write_file(
        root,
        "docs/guide.md",
        "# Billing Guide\n天井交換ポイントの説明\n",
    );
    git(root, &["add", "docs/guide.md"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-12 Add documentation"],
        "2026-01-04T10:00:00Z",
    );
    let c_doc = git(root, &["rev-parse", "HEAD"]);

    let st3 = sync_git_history(&cfg, &store).expect("ff sync");
    assert!(!st3.skipped);
    assert_eq!(st3.new_commits, 3);

    // Comment-only commit has 0 commit_symbols
    let comment_syms: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM commit_symbols WHERE commit_sha = ?1",
            [&c_comment],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(comment_syms, 0);

    // Rename commit recorded `change_kind = 'rename'`
    let rename_kind: String = store
        .conn()
        .query_row(
            "SELECT change_kind FROM commit_symbols WHERE commit_sha = ?1 AND symbol_qname = 'new_calc'",
            [&c_rename],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rename_kind, "rename");

    // doc_only commit classification + parent_ticket_id propagation on PROJ-10
    let doc_kind: String = store
        .conn()
        .query_row(
            "SELECT commit_kind FROM commits WHERE commit_sha = ?1",
            [&c_doc],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(doc_kind, "doc_only");

    let parent_id: Option<String> = store
        .conn()
        .query_row(
            "SELECT parent_ticket_id FROM tickets WHERE ticket_id = 'PROJ-10'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(parent_id.as_deref(), Some("PROJ-1"));

    // 4. Revert commit (`revert`)
    git_with_date(
        root,
        &["revert", "--no-commit", &c_doc],
        "2026-01-05T10:00:00Z",
    );
    git_with_date(
        root,
        &[
            "commit",
            "-m",
            &format!("Revert \"PROJ-12 Add documentation\"\n\nThis reverts commit {c_doc}."),
        ],
        "2026-01-05T10:00:00Z",
    );
    let c_revert = git(root, &["rev-parse", "HEAD"]);

    // 5. > 60 functions overflow test (`overflow_funcs = 5`)
    let mut big_src = String::new();
    for idx in 0..65 {
        big_src.push_str(&format!("pub fn gen_fn_{idx}() -> i32 {{\n    {idx}\n}}\n"));
    }
    write_file(root, "src/generated_like.rs", &big_src);
    git(root, &["add", "src/generated_like.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-13 Bulk functions (#77)"],
        "2026-01-06T10:00:00Z",
    );
    let c_overflow = git(root, &["rev-parse", "HEAD"]);

    // 6. Synthetic tickets: `pr:<num>` and `commit:<short7>`
    write_file(root, "src/synth1.rs", "pub fn s1() -> i32 {\n    1\n}\n");
    git(root, &["add", "src/synth1.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "Merge pull request #88 from fix/cleanup"],
        "2026-01-07T10:00:00Z",
    );

    write_file(root, "src/synth2.rs", "pub fn s2() -> i32 {\n    2\n}\n");
    git(root, &["add", "src/synth2.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "Minor tweak with no ticket or PR"],
        "2026-01-08T10:00:00Z",
    );
    let c_synth = git(root, &["rev-parse", "HEAD"]);

    let st4 = sync_git_history(&cfg, &store).expect("sync batch 4");
    assert!(!st4.skipped);

    let rev_kind: String = store
        .conn()
        .query_row(
            "SELECT commit_kind FROM commits WHERE commit_sha = ?1",
            [&c_revert],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rev_kind, "revert");

    let (tracked_cnt, overflow_cnt): (i64, i64) = store
        .conn()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM commit_symbols WHERE commit_sha = ?1), overflow_funcs FROM commits WHERE commit_sha = ?1",
            [&c_overflow],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(tracked_cnt, 60);
    assert_eq!(overflow_cnt, 5);

    let pr_synth: i64 = store
        .conn()
        .query_row(
            "SELECT is_synthetic FROM tickets WHERE ticket_id = 'pr:88'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pr_synth, 1);

    let commit_ticket_id = format!("commit:{}", &c_synth[..7]);
    let c_synth_is_syn: i64 = store
        .conn()
        .query_row(
            "SELECT is_synthetic FROM tickets WHERE ticket_id = ?1",
            [&commit_ticket_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(c_synth_is_syn, 1);

    // 7. Feature branch + Cherry-pick dedup (`reapply`) + Branch delete (`is_reachable = 0`) + Promotion back to `code`
    git(root, &["checkout", "-b", "feat/temp", &c1]);
    write_file(
        root,
        "src/cherry.rs",
        "pub fn expire_pity_point(val: i32) -> i32 {\n    let a = val + 1;\n    let b = a * 2;\n    b\n}\n",
    );
    git(root, &["add", "src/cherry.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-20 天井交換ポイントの有効期限ロジック"],
        "2026-01-09T10:00:00Z",
    );
    let c_feat = git(root, &["rev-parse", "HEAD"]);

    // Also add an ephemeral commit whose branch will later be deleted completely
    write_file(root, "src/temp_only.rs", "pub fn temp_fn() {}\n");
    git(root, &["add", "src/temp_only.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-99 Ephemeral feature commit"],
        "2026-01-09T11:00:00Z",
    );
    let c_ephem = git(root, &["rev-parse", "HEAD"]);

    // Sync with feat/temp
    sync_git_history(&cfg, &store).expect("sync with feat/temp");

    // Verify FTS5 hit on Japanese ticket title + symbol name
    let term_jp = encode_fts_term("天井");
    let fts_hits: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM fts_all WHERE fts_all MATCH ?1 AND entity_kind = 'ticket' AND entity_id = 'PROJ-20'",
            [&term_jp],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fts_hits, 1);

    // Cherry-pick `c_feat` onto main
    git(root, &["checkout", "main"]);
    git_with_date(root, &["cherry-pick", &c_feat], "2026-01-10T10:00:00Z");
    let c_pick = git(root, &["rev-parse", "HEAD"]);

    sync_git_history(&cfg, &store).expect("sync cherry-pick");

    let (pick_kind, loc_before_del): (String, i64) = store
        .conn()
        .query_row(
            "SELECT (SELECT commit_kind FROM commits WHERE commit_sha = ?1),
                    (SELECT total_effective_loc FROM tickets WHERE ticket_id = 'PROJ-20')",
            [&c_pick],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        pick_kind, "reapply",
        "duplicate cherry-pick must be tagged reapply"
    );
    assert_eq!(
        loc_before_del, 4,
        "reapply commit must NOT double-count PROJ-20 effective LOC (expected 4, got {loc_before_del})"
    );

    // Delete feat/temp (`-D`): c_feat and c_ephem become unreachable (`is_reachable = 0`),
    // PROJ-99 disappears from tickets & fts_all, AND c_pick promotes from `reapply` -> `code` retaining LOC = 4!
    git(root, &["branch", "-D", "feat/temp"]);
    let st_del = sync_git_history(&cfg, &store).expect("sync after branch delete");
    assert!(st_del.unreachable_marked >= 2);

    let (feat_reach, ephem_reach): (i64, i64) = store
        .conn()
        .query_row(
            "SELECT (SELECT is_reachable FROM commits WHERE commit_sha = ?1),
                    (SELECT is_reachable FROM commits WHERE commit_sha = ?2)",
            [&c_feat, &c_ephem],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((feat_reach, ephem_reach), (0, 0));

    let ephem_ticket_cnt: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM tickets WHERE ticket_id = 'PROJ-99'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ephem_ticket_cnt, 0);

    let (promoted_kind, loc_after_del): (String, i64) = store
        .conn()
        .query_row(
            "SELECT (SELECT commit_kind FROM commits WHERE commit_sha = ?1),
                    (SELECT total_effective_loc FROM tickets WHERE ticket_id = 'PROJ-20')",
            [&c_pick],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(promoted_kind, "code");
    assert_eq!(loc_after_del, 4);

    // 8. Re-creating a branch pointing back to `c_ephem` restores `is_reachable = 1` & PROJ-99!
    git(root, &["branch", "feat/restored", &c_ephem]);
    sync_git_history(&cfg, &store).expect("sync restored branch");
    let restored_reach: i64 = store
        .conn()
        .query_row(
            "SELECT is_reachable FROM commits WHERE commit_sha = ?1",
            [&c_ephem],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(restored_reach, 1);
    let ephem_restored_cnt: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM tickets WHERE ticket_id = 'PROJ-99'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ephem_restored_cnt, 1);

    // Verify `release_branches` later-wins priority: `release/*` (index 1) beats `main` (index 0) under `["main", "release/*"]`,
    // INCLUDING when `release/v2.0` branches off a `main` commit (both divergent draft and descendant override).
    let base_before_release = git(root, &["rev-parse", "HEAD"]);
    write_file(
        root,
        "docs/releases/PROJ-30.md",
        "# Release Note\nMain branch draft note.\n",
    );
    git(root, &["add", "docs/releases/PROJ-30.md"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-30 Release note on main"],
        "2026-01-11T10:00:00Z",
    );

    git(
        root,
        &["checkout", "-b", "release/v2.0", &base_before_release],
    );
    write_file(
        root,
        "docs/releases/PROJ-30.md",
        "# Production Release\nApproved production release summary.\n",
    );
    write_file(
        root,
        "docs/releases/PROJ-30.sql",
        "SELECT COUNT(*) FROM pity_points;\n",
    );
    git(root, &["add", "docs/releases/"]);
    git_with_date(
        root,
        &[
            "commit",
            "-m",
            "PROJ-30 Production release notes & verify SQL",
        ],
        "2026-01-11T09:00:00Z", // Older timestamp than main, yet higher (later-listed) branch priority!
    );
    let c_rel = git(root, &["rev-parse", "HEAD"]);

    sync_git_history(&cfg, &store).expect("sync release branches");

    let (summary, rel_targets): (String, String) = store
        .conn()
        .query_row(
            "SELECT summary, release_targets FROM tickets WHERE ticket_id = 'PROJ-30'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(
        summary.contains("Approved production release summary"),
        "expected release/v2.0 priority note, got: {summary}"
    );
    assert!(rel_targets.contains("release/v2.0") && rel_targets.contains("main"));

    let is_sql_doc: i64 = store
        .conn()
        .query_row(
            "SELECT is_sql_doc FROM commit_files WHERE commit_sha = ?1 AND file_path = 'docs/releases/PROJ-30.sql'",
            [&c_rel],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(is_sql_doc, 1);

    // Deleting release/v2.0 clears `release/v2.0` from PROJ-30's `release_targets` and falls back to main's note
    git(root, &["checkout", "main"]);
    git(root, &["branch", "-D", "release/v2.0"]);
    sync_git_history(&cfg, &store).expect("sync after release branch deletion");
    let (summary_after, rel_targets_after): (String, String) = store
        .conn()
        .query_row(
            "SELECT summary, release_targets FROM tickets WHERE ticket_id = 'PROJ-30'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(rel_targets_after, "main");
    assert!(summary_after.contains("Main branch draft note"));
}

#[cfg(unix)]
#[test]
fn test_worktree_traversal_and_symlink_confinement() {
    use std::os::unix::fs::symlink;

    let dir = init_git_repo("main");
    let root = dir.path();
    let outside_dir = tempfile::tempdir().expect("outside tempdir");
    write_file(outside_dir.path(), "outside.rs", "pub fn leak() {}\n");

    write_file(
        root,
        "kcli.toml",
        r#"
[paths]
exclude = ["secrets/**"]
"#,
    );
    write_file(root, "src/app.rs", "pub fn ok() {}\n");
    write_file(root, "secrets/key.rs", "pub fn secret() {}\n");

    symlink("../secrets", root.join("src/link_dir")).expect("symlink to secrets");
    symlink("../secrets/key.rs", root.join("src/leaf_link.rs")).expect("leaf symlink");
    symlink(
        outside_dir.path().join("outside.rs"),
        root.join("src/ext.rs"),
    )
    .expect("symlink outside repo");

    git(root, &["add", "kcli.toml", "src/app.rs"]);
    git(root, &["commit", "-m", "SAFE-1 confinement baseline"]);

    let cfg = CompiledConfig::load_for_repo_root(root).expect("config");
    let store = Store::open_rw(&cfg.index_path()).expect("store");

    assert!(resolve_worktree_file(&cfg, &store, "src/app.rs")
        .unwrap()
        .is_some());
    assert!(resolve_worktree_file(&cfg, &store, "src/../secrets/key.rs")
        .unwrap()
        .is_none());
    assert!(
        resolve_file_at_ref(&cfg, &store, "src/../secrets/key.rs", None)
            .unwrap()
            .is_none()
    );
    assert!(resolve_worktree_file(&cfg, &store, "../outside.rs")
        .unwrap()
        .is_none());
    assert!(resolve_worktree_file(&cfg, &store, "/etc/hosts")
        .unwrap()
        .is_none());
    assert!(resolve_worktree_file(&cfg, &store, "src/link_dir/key.rs")
        .unwrap()
        .is_none());
    assert!(resolve_worktree_file(&cfg, &store, "src/leaf_link.rs")
        .unwrap()
        .is_none());
    assert!(resolve_worktree_file(&cfg, &store, "src/ext.rs")
        .unwrap()
        .is_none());

    assert!(cfg.is_excluded("src/../secrets/key.rs"));
    assert!(cfg.is_excluded("../outside.rs"));
}

#[cfg(unix)]
#[test]
fn test_git_submodule_and_symlink_skipped_safely() {
    use std::os::unix::fs::symlink;

    let sub_dir = init_git_repo("main");
    write_file(sub_dir.path(), "mod.rs", "pub fn sub() {}\n");
    git(sub_dir.path(), &["add", "mod.rs"]);
    git(sub_dir.path(), &["commit", "-m", "Submodule base"]);
    let sub_sha = git(sub_dir.path(), &["rev-parse", "HEAD"]);

    let dir = init_git_repo("main");
    let root = dir.path();
    write_file(
        root,
        "src/real.rs",
        "pub fn real_fn() {\n    let x = 1;\n}\n",
    );
    symlink("real.rs", root.join("src/sym_link.rs")).expect("tracked symlink");
    git(root, &["add", "src/real.rs", "src/sym_link.rs"]);
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{sub_sha},deps/submod"),
        ],
    );
    git(root, &["commit", "-m", "SUB-1 Track submodule and symlink"]);

    let cfg = CompiledConfig::load_for_repo_root(root).expect("config");
    let store = Store::open_rw(&cfg.index_path()).expect("store");

    let stats = sync_git_history(&cfg, &store).expect("git sync must not crash on 160000/120000");
    assert_eq!(stats.new_commits, 1);

    let head_files = list_files_at_ref(&cfg, Some("HEAD")).expect("ls-tree regular files");
    assert_eq!(head_files, vec!["src/real.rs".to_string()]);
    assert!(
        resolve_file_at_ref(&cfg, &store, "deps/submod", Some("HEAD"))
            .unwrap()
            .is_none()
    );
    assert!(
        resolve_file_at_ref(&cfg, &store, "src/sym_link.rs", Some("HEAD"))
            .unwrap()
            .is_none()
    );

    let cf_count: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM commit_files WHERE file_path IN ('deps/submod', 'src/sym_link.rs')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cf_count, 0);
}

#[test]
fn test_lexical_modifiers_allman_pointers_typedef_decorator_and_doc_lines() {
    let kt_src = r#"public class KotlinSvc
{
    private override fun runJob()
    {
        do_work()
    }
}
"#;
    let p_kt = parse_source_in_memory("svc/KotlinSvc.kt", kt_src.as_bytes());
    let cls = p_kt
        .symbols
        .iter()
        .find(|s| s.symbol_qname == "KotlinSvc")
        .expect("KotlinSvc container");
    assert_eq!((cls.start_line, cls.end_line), (1, 7));
    let m = p_kt
        .symbols
        .iter()
        .find(|s| s.symbol_qname == "KotlinSvc.runJob")
        .expect("KotlinSvc.runJob method");
    assert_eq!((m.start_line, m.end_line), (3, 6));

    // Pointer dereference `*ptr = 1;` must NOT be treated as a comment line
    let (add_p, del_p) = compute_effective_diff_counts(
        "void f(int *ptr) {\n    *ptr = 1;\n}\n",
        "void f(int *ptr) {\n    *ptr = 2;\n}\n",
    );
    assert_eq!((add_p, del_p), (1, 1));

    // C typedef extraction
    let c_src = "typedef struct { int id; } UserRecord;\n";
    let p_c = parse_source_in_memory("include/user.h", c_src.as_bytes());
    assert!(p_c
        .symbols
        .iter()
        .any(|s| s.symbol_qname == "UserRecord" && s.kind == SymbolKind::Value));

    // Python decorated def must mark inner `name` with is_definition = true
    let py_src =
        "@route('/pay')\n@auth_required\ndef process_payment(req):\n    return handle_req(req)\n";
    let p_py = parse_source_in_memory("app/pay.py", py_src.as_bytes());
    let py_def = p_py
        .refs
        .iter()
        .find(|r| r.target_name == "process_payment" && r.is_definition);
    assert!(
        py_def.is_some(),
        "expected is_definition=true for decorated def: {:?}",
        p_py.refs
    );

    // Single-line class + method prefers Callable enclosing scope
    let ts_one_line = "class SingleLine { act() { trigger_event(); } }\n";
    let p_ts = parse_source_in_memory("web/one.ts", ts_one_line.as_bytes());
    let r_call = p_ts
        .refs
        .iter()
        .find(|r| r.target_name == "trigger_event")
        .expect("trigger_event ref");
    assert_eq!(r_call.enclosing_qname, "SingleLine.act");

    // Trailing inline block comment after code must NOT inflate doc_start_line
    let doc_src = "int prev = 1; /* trailing note */\nvoid target_fn() {}\n";
    let p_doc = parse_source_in_memory("src/doc.c", doc_src.as_bytes());
    let tfn = p_doc
        .symbols
        .iter()
        .find(|s| s.symbol_qname == "target_fn")
        .expect("target_fn");
    assert_eq!(tfn.doc_start_line, 2);
}

#[test]
fn test_git_rebase_amend_utc_dates_ticket_scoped_reapply_r100_rename_and_symrefs() {
    let dir = init_git_repo("main");
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[paths]
exclude = ["vendor/**"]
"#,
    );
    write_file(
        root,
        "src/core.rs",
        "pub fn alpha() -> i32 {\n    let a = 1;\n    a + 2\n}\n",
    );
    git(root, &["add", "."]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-40 Base on main"],
        "2026-02-01T01:00:00Z",
    );
    let c_main_base = git(root, &["rev-parse", "HEAD"]);

    // Mixed timezone commits on PROJ-41:
    // Commit 1 at 15:00+09:00 = 06:00Z; Commit 2 at 00:00-08:00 = 08:00Z
    write_file(root, "src/tz1.rs", "pub fn tz1() -> i32 {\n    1\n}\n");
    git(root, &["add", "src/tz1.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-41 TZ Tokyo"],
        "2026-02-01T15:00:00+09:00",
    );

    write_file(root, "src/tz2.rs", "pub fn tz2() -> i32 {\n    2\n}\n");
    git(root, &["add", "src/tz2.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-41 TZ PST"],
        "2026-02-01T00:00:00-08:00",
    );

    // Ticket-scoped reapply test + silent reverse revert test
    write_file(
        root,
        "src/shared.rs",
        "pub fn shared_logic(x: i32) -> i32 {\n    let y = x * 2;\n    y + 1\n}\n",
    );
    git(root, &["add", "src/shared.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-50 Original commit"],
        "2026-02-01T09:00:00Z",
    );
    let c_shared = git(root, &["rev-parse", "HEAD"]);

    // Silent reverse commit with custom message (parent is c_shared)
    write_file(
        root,
        "src/silent.rs",
        "pub fn rev_me() -> i32 {\n    let k = 7;\n    k\n}\n",
    );
    git(root, &["add", "src/silent.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-52 Add silent target"],
        "2026-02-01T10:00:00Z",
    );

    git(root, &["rm", "src/silent.rs"]);
    git_with_date(
        root,
        &[
            "commit",
            "-m",
            "PROJ-52 Clean rollback without Revert prefix",
        ],
        "2026-02-01T11:00:00Z",
    );
    let c_silent_rev = git(root, &["rev-parse", "HEAD"]);

    // Pure R100 file rename
    git(root, &["mv", "src/tz1.rs", "src/tz1_moved.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-53 Pure file rename"],
        "2026-02-01T12:00:00Z",
    );
    let c_r100 = git(root, &["rev-parse", "HEAD"]);

    // Create a symbolic ref `refs/remotes/origin/HEAD` pointing to `refs/remotes/origin/main`
    git(
        root,
        &["update-ref", "refs/remotes/origin/main", &c_main_base],
    );
    git(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );

    // Feature branch before rebase / amend
    git(root, &["checkout", "-b", "feat/rebase-me", &c_main_base]);
    write_file(
        root,
        "src/feat.rs",
        "pub fn feat_step() -> i32 {\n    10\n}\n",
    );
    git(root, &["add", "src/feat.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-60 Feature before amend"],
        "2026-02-02T01:00:00Z",
    );
    let c_orig_feat = git(root, &["rev-parse", "HEAD"]);

    // Cherry-pick `c_shared` onto feat/rebase-me with a DIFFERENT ticket ID PROJ-51 (should NOT become reapply)
    git(root, &["cherry-pick", "--no-commit", &c_shared]);
    git_with_date(
        root,
        &[
            "commit",
            "-m",
            "PROJ-51 Independent ticket with identical patch",
        ],
        "2026-02-02T02:00:00Z",
    );
    let c_diff_ticket_pick = git(root, &["rev-parse", "HEAD"]);

    let cfg = CompiledConfig::load_for_repo_root(root).expect("config");
    let store = Store::open_rw(&cfg.index_path()).expect("store");
    sync_git_history(&cfg, &store).expect("initial sync");

    // Verify symbolic ref excluded from indexed refs and UTC normalization ordered correctly
    let sym_cnt: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM indexed_refs WHERE ref_name LIKE '%/HEAD'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sym_cnt, 0);

    let (first_d, last_d): (String, String) = store
        .conn()
        .query_row(
            "SELECT first_date, last_date FROM tickets WHERE ticket_id = 'PROJ-41'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (first_d.as_str(), last_d.as_str()),
        ("2026-02-01T06:00:00Z", "2026-02-01T08:00:00Z")
    );

    // Verify silent reverse patch detected as revert, R100 rename detected as rename, and cross-ticket cherry-pick stays `code`
    let silent_kind: String = store
        .conn()
        .query_row(
            "SELECT commit_kind FROM commits WHERE commit_sha = ?1",
            [&c_silent_rev],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(silent_kind, "revert");

    let r100_kind: String = store
        .conn()
        .query_row(
            "SELECT change_kind FROM commit_symbols WHERE commit_sha = ?1 AND symbol_qname = 'tz1'",
            [&c_r100],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(r100_kind, "rename");

    let (pick_kind, pick_loc): (String, i64) = store
        .conn()
        .query_row(
            "SELECT (SELECT commit_kind FROM commits WHERE commit_sha = ?1),
                    (SELECT total_effective_loc FROM tickets WHERE ticket_id = 'PROJ-51')",
            [&c_diff_ticket_pick],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(pick_kind, "code");
    assert_eq!(pick_loc, 3);

    // Real git rebase of feat/rebase-me onto current main (replacing c_orig_feat + c_diff_ticket_pick)
    git_with_date(root, &["rebase", "main"], "2026-02-02T03:00:00Z");
    let st_rebase = sync_git_history(&cfg, &store).expect("sync after real rebase");
    assert!(st_rebase.unreachable_marked >= 2);

    let orig_reach: i64 = store
        .conn()
        .query_row(
            "SELECT is_reachable FROM commits WHERE commit_sha = ?1",
            [&c_orig_feat],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(orig_reach, 0);

    // Also test real `git commit --amend` on feat/rebase-me
    let c_before_amend = git(root, &["rev-parse", "HEAD"]);
    write_file(
        root,
        "src/amended.rs",
        "pub fn amended() -> i32 {\n    9\n}\n",
    );
    git(root, &["add", "src/amended.rs"]);
    git_with_date(
        root,
        &["commit", "--amend", "-m", "PROJ-51 Amended rebased commit"],
        "2026-02-02T04:00:00Z",
    );
    let c_after_amend = git(root, &["rev-parse", "HEAD"]);
    sync_git_history(&cfg, &store).expect("sync after amend");

    let (old_amend_reach, new_amend_reach): (i64, i64) = store
        .conn()
        .query_row(
            "SELECT (SELECT is_reachable FROM commits WHERE commit_sha = ?1),
                    (SELECT is_reachable FROM commits WHERE commit_sha = ?2)",
            [&c_before_amend, &c_after_amend],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((old_amend_reach, new_amend_reach), (0, 1));
}

#[test]
fn test_issue23_gitignore_info_exclude_warm_speed_single_tx_and_ref_cache() {
    let dir = init_git_repo("main");
    let root = dir.path();

    // Zero [paths].exclude configuration: `.gitignore` and `.git/info/exclude` alone must exclude generated/ignored trees.
    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "issue23-fixture"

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
        ".gitignore",
        "target/\ndist/\n*.generated.rs\n*_ignored.sql\ndocs/ignored/\n",
    );
    write_file(root, "src/.gitignore", "local_scratch.rs\n");
    write_file(root, ".git/info/exclude", "info_excluded.rs\n");

    // Tracked active source, workflow dotdir, migration, and docs files.
    write_file(
        root,
        "src/billing.rs",
        "pub fn calculate_invoice_total(amount: i32) -> i32 {\n    amount * 2\n}\n",
    );
    write_file(
        root,
        ".github/workflows/ci.yml",
        "name: RealWorkflowToken\non: [push]\n",
    );
    write_file(
        root,
        "db/migrations/001_init.sql",
        "CREATE TABLE invoices (id INT PRIMARY KEY, total INT NOT NULL);\n",
    );
    write_file(
        root,
        "docs/guide.md",
        "# Billing Guide\nDocuments `calculate_invoice_total` behavior.\n",
    );

    git(root, &["add", "."]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-23 Initial active project"],
        "2026-03-01T10:00:00Z",
    );

    // Populate 1,200 ignored dummy files in target/, plus dist/, *.generated.rs, nested .gitignore,
    // .git/info/exclude, ignored migration, and ignored docs.
    for i in 0..1200 {
        write_file(
            root,
            &format!("target/debug/build/pkg_{i}/bindgen_{i}.rs"),
            &format!(
                "pub const BINDGEN_NOISE_{i}: i32 = 1;\npub fn calculate_invoice_total_bindgen_{i}() -> i32 {{ 0 }}\n"
            ),
        );
    }
    write_file(
        root,
        "dist/bundle.js",
        "function calculate_invoice_total_dist() { return 1; }\n",
    );
    write_file(
        root,
        "src/auto.generated.rs",
        "pub fn calculate_invoice_total_generated() -> i32 { 1 }\n",
    );
    write_file(
        root,
        "src/local_scratch.rs",
        "pub fn calculate_invoice_total_scratch() -> i32 { 1 }\n",
    );
    write_file(
        root,
        "info_excluded.rs",
        "pub fn calculate_invoice_total_info_excluded() -> i32 { 1 }\n",
    );
    write_file(
        root,
        "db/migrations/999_ignored.sql",
        "CREATE TABLE ignored_noise_table (id INT PRIMARY KEY);\n",
    );
    write_file(
        root,
        "docs/ignored/secret_doc.md",
        "# Ignored Noise Doc\ncalculate_invoice_total secret doc\n",
    );

    let cfg = CompiledConfig::load_from_dir(root).expect("load cfg");
    let listed = list_files_at_ref(&cfg, None).expect("list worktree files");
    assert!(listed.iter().any(|p| p == "src/billing.rs"));
    assert!(
        listed.iter().any(|p| p == ".github/workflows/ci.yml"),
        "non-ignored dotdir .github/ files must remain visible"
    );
    for forbidden in [
        "target/debug/build/pkg_0/bindgen_0.rs",
        "dist/bundle.js",
        "src/auto.generated.rs",
        "src/local_scratch.rs",
        "info_excluded.rs",
        "db/migrations/999_ignored.sql",
        "docs/ignored/secret_doc.md",
    ] {
        assert!(
            !listed.iter().any(|p| p == forbidden),
            "ignored path `{forbidden}` must not appear in worktree walk"
        );
    }

    let rep = sync_incremental(root).expect("sync_incremental");
    assert!(!rep.skipped);

    {
        let store = Store::open_ro(&cfg.index_path()).expect("open ro");
        let ignored_stat_cnt: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM worktree_stat_cache
                 WHERE file_path LIKE 'target/%'
                    OR file_path LIKE 'dist/%'
                    OR file_path LIKE '%.generated.rs'
                    OR file_path = 'src/local_scratch.rs'
                    OR file_path = 'info_excluded.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ignored_stat_cnt, 0);

        let bindgen_sym_cnt: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM blob_symbols WHERE symbol_qname LIKE '%bindgen%' OR symbol_qname LIKE '%BINDGEN_NOISE%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bindgen_sym_cnt, 0);

        let active_tbl: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM db_tables WHERE table_name = 'invoices'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(active_tbl, 1);

        let ignored_tbl: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM db_tables WHERE table_name = 'ignored_noise_table'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ignored_tbl, 0);

        let active_doc: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM doc_sections WHERE file_path = 'docs/guide.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(active_doc >= 1);

        let ignored_doc: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM doc_sections WHERE file_path = 'docs/ignored/secret_doc.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ignored_doc, 0);
    }

    let brief_noise = run_brief(
        root,
        BriefRequest {
            terms: vec!["BINDGEN_NOISE_0".to_string()],
            exact: false,
            git_ref: None,
            limit: None,
        },
    )
    .expect("brief noise");
    assert_eq!(brief_noise.code_total_hits, 0);

    let t_warm = Instant::now();
    let brief_active = run_brief(
        root,
        BriefRequest {
            terms: vec!["calculate_invoice_total".to_string()],
            exact: false,
            git_ref: None,
            limit: None,
        },
    )
    .expect("warm brief");
    let warm_ms = t_warm.elapsed().as_millis();
    assert!(
        brief_active
            .code_hits
            .iter()
            .any(|h| h.symbol_qname == "calculate_invoice_total"
                && h.display_path == "src/billing.rs"),
        "expected calculate_invoice_total hit in {:?}",
        brief_active.code_hits
    );
    assert!(
        !brief_active
            .code_hits
            .iter()
            .any(|h| h.display_path.starts_with("target/") || h.symbol_qname.contains("bindgen")),
        "ignored hits leaked into brief: {:?}",
        brief_active.code_hits
    );
    assert!(
        warm_ms < 1500,
        "warm run_brief with 1200 gitignored dummy files took too long: {warm_ms}ms"
    );

    let sym_find = run_find(
        root,
        FindRequest {
            terms: vec!["calculate_invoice_total".to_string()],
            axis: Some(FindAxisKind::Symbols),
            agg: false,
            limit: Some(50),
            all: false,
            since: None,
            not_terms: Vec::new(),
            no_files: false,
            funcs: false,
            part: true,
            lines: false,
            ignore_case: true,
            sort: FindSortKind::Relevance,
            git_ref: None,
            exact: false,
            full: false,
        },
    )
    .expect("find symbols");
    match &sym_find.sub_queries[0].result {
        FindAxisResultDto::Symbols(s) => {
            assert!(
                s.shown
                    .iter()
                    .all(|r| r.display_path == "src/billing.rs"
                        && !r.display_path.contains("target/"))
            );
        }
        other => panic!("expected Symbols result, got {other:?}"),
    }

    let ref_find = run_find(
        root,
        FindRequest {
            terms: vec!["RealWorkflowToken".to_string()],
            axis: Some(FindAxisKind::Refs),
            agg: false,
            limit: Some(20),
            all: false,
            since: None,
            not_terms: Vec::new(),
            no_files: false,
            funcs: false,
            part: false,
            lines: false,
            ignore_case: false,
            sort: FindSortKind::Relevance,
            git_ref: None,
            exact: false,
            full: false,
        },
    )
    .expect("find refs workflow");
    match &ref_find.sub_queries[0].result {
        FindAxisResultDto::Refs(r) => {
            assert!(
                r.total_hits >= 1
                    && r.line_hits
                        .iter()
                        .any(|h| h.display_path == ".github/workflows/ci.yml"),
                "expected .github/workflows/ci.yml hit, got {:?}",
                r
            );
        }
        other => panic!("expected Refs result, got {other:?}"),
    }

    // Verify worktree_stat_cache pruning on file deletion and newly added .gitignore entry.
    write_file(root, "src/temp_mod.rs", "pub fn temp_mod_fn() {}\n");
    write_file(root, "src/extra_mod.rs", "pub fn extra_mod_fn() {}\n");
    sync_incremental(root).expect("sync after temp add");
    {
        let store = Store::open_ro(&cfg.index_path()).expect("open ro");
        let cnt: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM worktree_stat_cache WHERE file_path IN ('src/temp_mod.rs', 'src/extra_mod.rs')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cnt, 2);
    }

    fs::remove_file(root.join("src/temp_mod.rs")).expect("remove temp_mod.rs");
    write_file(
        root,
        ".gitignore",
        "target/\ndist/\n*.generated.rs\n*_ignored.sql\ndocs/ignored/\nsrc/extra_mod.rs\n",
    );
    sync_incremental(root).expect("sync after delete and gitignore");
    {
        let store = Store::open_ro(&cfg.index_path()).expect("open ro");
        let cnt: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM worktree_stat_cache WHERE file_path IN ('src/temp_mod.rs', 'src/extra_mod.rs')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cnt, 0, "deleted and newly gitignored files must be pruned");
    }

    // Verify cached `--ref` blob resolution skips `git cat-file` when `blob_meta` hits:
    // insert a synthetic blob_sha not present in git object store.
    let fake_sha = "0000000000000000000000000000000000000042";
    {
        let rw = Store::open_rw(&cfg.index_path()).expect("open rw");
        load_or_parse_blob(&rw, fake_sha, "src/cached_only.rs", || {
            Ok(b"pub fn cached_only_fn() -> i32 { 7 }\n".to_vec())
        })
        .expect("seed synthetic blob_meta");
    }
    {
        let ro = Store::open_ro(&cfg.index_path()).expect("open ro");
        let cached = resolve_git_blob_by_sha_ro(&cfg, &ro, "src/cached_only.rs", fake_sha)
            .expect("resolve cached blob without invoking git cat-file");
        assert!(cached
            .symbols
            .iter()
            .any(|s| s.symbol_qname == "cached_only_fn"));
    }

    // Verify dirty worktree SHA mismatch falls back to `git cat-file blob` for `--ref HEAD`.
    write_file(
        root,
        "src/billing.rs",
        "pub fn calculate_invoice_dirty_only(amount: i32) -> i32 {\n    amount * 99\n}\n",
    );
    sync_incremental(root).expect("sync dirty worktree");
    {
        let ro = Store::open_ro(&cfg.index_path()).expect("open ro");
        let (head_parsed, head_text) =
            resolve_file_at_ref_ro(&cfg, &ro, "src/billing.rs", Some("HEAD"))
                .expect("resolve HEAD file")
                .expect("HEAD file exists");
        assert!(head_parsed
            .symbols
            .iter()
            .any(|s| s.symbol_qname == "calculate_invoice_total"));
        assert!(head_text.contains("calculate_invoice_total"));
        assert!(!head_text.contains("calculate_invoice_dirty_only"));
    }

    let brief_head = run_brief(
        root,
        BriefRequest {
            terms: vec!["calculate_invoice_total".to_string()],
            exact: false,
            git_ref: Some("HEAD".to_string()),
            limit: None,
        },
    )
    .expect("brief @ HEAD");
    assert!(brief_head
        .code_hits
        .iter()
        .any(|h| h.symbol_qname == "calculate_invoice_total"));
}

#[test]
fn test_issue24_batch_ingest_pr_extraction_empty_kind_lcs_overloads_rust_impl_and_pmi_skip() {
    // 1. Order-aware Myers effective line diff: swapped statements must NOT be (0, 0).
    let before_swap =
        "pub fn reorder_bug() -> i32 {\n    let a = step1();\n    let b = step2();\n    a + b\n}\n";
    let after_swap =
        "pub fn reorder_bug() -> i32 {\n    let b = step2();\n    let a = step1();\n    a + b\n}\n";
    assert_eq!(
        compute_effective_diff_counts(before_swap, after_swap),
        (1, 1)
    );

    // Bracket-only AST change where normalized lines match `(0, 0)` still changes `norm_ast_hash`.
    let before_paren = "pub fn paren_ast_change(x: i32) -> i32 {\n    x\n}\n";
    let after_paren = "pub fn paren_ast_change(x: i32) -> i32 {\n    (\n        x\n    )\n}\n";
    assert_eq!(
        compute_effective_diff_counts(before_paren, after_paren),
        (0, 0)
    );

    // 2. Rust scoped/generic `impl<T> outer::MyStruct<T>` and `impl Trait for MyStruct` disambiguation.
    let rust_traits_v1 = r#"
pub struct MyStruct {
    pub val: i32,
}
impl<T> outer::MyStruct<T> {
    pub fn generic_method(&self) -> i32 {
        1
    }
}
impl TraitA for MyStruct {
    fn run(&self) -> i32 {
        10
    }
}
impl TraitB for MyStruct {
    fn run(&self) -> i32 {
        20
    }
}
impl From<i32> for MyStruct {
    fn from(val: i32) -> Self {
        Self { val }
    }
}
impl From<String> for MyStruct {
    fn from(s: String) -> Self {
        Self { val: s.len() as i32 }
    }
}
"#;
    let parsed_traits = parse_source_in_memory("src/traits.rs", rust_traits_v1.as_bytes());
    let qnames: Vec<&str> = parsed_traits
        .symbols
        .iter()
        .map(|s| s.symbol_qname.as_str())
        .collect();
    assert!(
        qnames.contains(&"MyStruct.generic_method"),
        "expected MyStruct.generic_method in {qnames:?}"
    );
    assert!(
        qnames.contains(&"MyStruct.TraitA.run") && qnames.contains(&"MyStruct.TraitB.run"),
        "expected separate TraitA.run and TraitB.run in {qnames:?}"
    );
    assert_eq!(
        qnames
            .iter()
            .filter(|&&q| q == "MyStruct.From.from")
            .count(),
        2,
        "expected both From impl methods preserved in {qnames:?}"
    );

    let dir = init_git_repo("main");
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "issue24-fixture"

[paths]
exclude = ["vendor/**"]
"#,
    );
    write_file(root, "src/reorder.rs", before_swap);
    write_file(root, "src/paren.rs", before_paren);
    write_file(root, "src/traits.rs", rust_traits_v1);
    write_file(
        root,
        "src/Calc.java",
        r#"
public class Calc {
    public int add(int a, int b) {
        return a + b;
    }
    public double add(double a, double b) {
        return a + b;
    }
}
"#,
    );
    git(root, &["add", "."]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-100 Initial base"],
        "2026-03-01T10:00:00Z",
    );
    let c_base = git(root, &["rev-parse", "HEAD"]);

    // 3. Squash-merge PR commits sharing inline `(#1, ...)` references must NOT collapse onto `pr:1`.
    write_file(root, "src/p16.rs", "pub fn feat_16() -> i32 { 16 }\n");
    git(root, &["add", "src/p16.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "feat(phase1): add foo (#1, #2) (#16)"],
        "2026-03-01T11:00:00Z",
    );
    let c_pr16 = git(root, &["rev-parse", "HEAD"]);

    write_file(root, "src/p17.rs", "pub fn fix_17() -> i32 { 17 }\n");
    git(root, &["add", "src/p17.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "fix(phase2): another task (#1, #3) (#17)"],
        "2026-03-01T12:00:00Z",
    );
    let c_pr17 = git(root, &["rev-parse", "HEAD"]);

    write_file(root, "src/p42.rs", "pub fn pr_42() -> i32 { 42 }\n");
    git(root, &["add", "src/p42.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "Merge pull request #42 from user/cleanup"],
        "2026-03-01T13:00:00Z",
    );
    let c_pr42 = git(root, &["rev-parse", "HEAD"]);

    write_file(root, "src/nop.rs", "pub fn ref_only() -> i32 { 0 }\n");
    git(root, &["add", "src/nop.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "chore: ref issues (#1, #2)"],
        "2026-03-01T14:00:00Z",
    );
    let c_no_pr = git(root, &["rev-parse", "HEAD"]);

    // 4. Empty commit and exclude-only commit must classify as `doc_only`.
    git_with_date(
        root,
        &["commit", "--allow-empty", "-m", "PROJ-240 Empty marker"],
        "2026-03-01T15:00:00Z",
    );
    let c_empty = git(root, &["rev-parse", "HEAD"]);

    write_file(
        root,
        "vendor/third_party.rs",
        "pub fn vendor_fn() -> i32 { 1 }\n",
    );
    git(root, &["add", "vendor/third_party.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-241 Excluded only change"],
        "2026-03-01T16:00:00Z",
    );
    let c_excluded = git(root, &["rev-parse", "HEAD"]);

    // 5. Swapped statements commit (`(1, 1)`) and bracket-only AST delta commit (`(0, 0)`).
    write_file(root, "src/reorder.rs", after_swap);
    git(root, &["add", "src/reorder.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-242 Fix statement order"],
        "2026-03-01T17:00:00Z",
    );
    let c_swap = git(root, &["rev-parse", "HEAD"]);

    write_file(root, "src/paren.rs", after_paren);
    git(root, &["add", "src/paren.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "PROJ-243 Parenthesize expression"],
        "2026-03-01T18:00:00Z",
    );
    let c_paren = git(root, &["rev-parse", "HEAD"]);

    // 6. Modify ONLY second TraitB impl, second From<String> impl, and second Java Calc.add overload.
    let rust_traits_v2 = rust_traits_v1
        .replace("20\n", "200\n")
        .replace("s.len() as i32", "(s.len() as i32) + 1");
    write_file(root, "src/traits.rs", &rust_traits_v2);
    write_file(
        root,
        "src/Calc.java",
        r#"
public class Calc {
    public int add(int a, int b) {
        return a + b;
    }
    public double add(double a, double b) {
        return a + b + 0.5;
    }
}
"#,
    );
    git(root, &["add", "src/traits.rs", "src/Calc.java"]);
    git_with_date(
        root,
        &[
            "commit",
            "-m",
            "PROJ-244 Update second trait impl and double overload",
        ],
        "2026-03-01T19:00:00Z",
    );
    let c_overload = git(root, &["rev-parse", "HEAD"]);

    let rep = sync_incremental(root).expect("sync_incremental");
    assert!(!rep.skipped);

    let cfg = CompiledConfig::load_from_dir(root).expect("load cfg");
    let store = Store::open_rw(&cfg.index_path()).expect("open rw");

    // Verify PR extractions.
    let get_ticket_pr = |sha: &str| -> (String, Option<String>) {
        store
            .conn()
            .query_row(
                "SELECT ticket_id, pr_number FROM commits WHERE commit_sha = ?1",
                [sha],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    assert_eq!(
        get_ticket_pr(&c_pr16),
        ("pr:16".to_string(), Some("16".to_string()))
    );
    assert_eq!(
        get_ticket_pr(&c_pr17),
        ("pr:17".to_string(), Some("17".to_string()))
    );
    assert_eq!(
        get_ticket_pr(&c_pr42),
        ("pr:42".to_string(), Some("42".to_string()))
    );
    let (no_pr_tid, no_pr_num) = get_ticket_pr(&c_no_pr);
    assert!(no_pr_tid.starts_with("commit:"), "got {no_pr_tid}");
    assert_eq!(no_pr_num, None);

    let pr1_cnt: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM tickets WHERE ticket_id = 'pr:1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pr1_cnt, 0, "inline (#1, #2) must not create pr:1");

    // Verify empty & exclude-only commit kinds.
    for (sha, tid) in [(&c_empty, "PROJ-240"), (&c_excluded, "PROJ-241")] {
        let (kind, c_cnt, o_cnt): (String, i64, i64) = store
            .conn()
            .query_row(
                "SELECT c.commit_kind, t.code_commit_count, t.other_commit_count
                 FROM commits c JOIN tickets t ON t.ticket_id = c.ticket_id
                 WHERE c.commit_sha = ?1 AND t.ticket_id = ?2",
                [sha, tid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((kind.as_str(), c_cnt, o_cnt), ("doc_only", 0, 1));
    }

    // Verify swapped statements recorded in `commit_symbols`.
    let (swap_kind, swap_add, swap_del): (String, i64, i64) = store
        .conn()
        .query_row(
            "SELECT change_kind, added_lines, deleted_lines
             FROM commit_symbols WHERE commit_sha = ?1 AND symbol_qname = 'reorder_bug'",
            [&c_swap],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (swap_kind.as_str(), swap_add >= 1, swap_del >= 1),
        ("mod", true, true)
    );

    // Verify `(0, 0)` effective diff with changed `norm_ast_hash` is NOT dropped.
    let (paren_kind, paren_add, paren_del): (String, i64, i64) = store
        .conn()
        .query_row(
            "SELECT change_kind, added_lines, deleted_lines
             FROM commit_symbols WHERE commit_sha = ?1 AND symbol_qname = 'paren_ast_change'",
            [&c_paren],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((paren_kind.as_str(), paren_add, paren_del), ("mod", 0, 0));

    // Verify second TraitB.run, second From<String>::from, and second Calc.add overload were all detected.
    for q in ["MyStruct.TraitB.run", "MyStruct.From.from", "Calc.add"] {
        let ckind: String = store
            .conn()
            .query_row(
                "SELECT change_kind FROM commit_symbols WHERE commit_sha = ?1 AND symbol_qname = ?2",
                [&c_overload, q],
                |r| r.get(0),
            )
            .unwrap_or_else(|e| panic!("missing {q} in commit_symbols: {e}"));
        assert_eq!(ckind, "mod", "for symbol {q}");
    }
    let trait_a_cnt: i64 = store
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM commit_symbols WHERE commit_sha = ?1 AND symbol_qname = 'MyStruct.TraitA.run'",
            [&c_overload],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        trait_a_cnt, 0,
        "unchanged TraitA.run must not be marked modified"
    );

    // 7. Verify PMI rebuild is skipped when a ref changes with zero touched tickets.
    store
        .conn()
        .execute(
            "INSERT INTO term_identifier_pmi (nl_term, ident_token, co_ticket_count, pmi_score)
             VALUES ('__pmi_skip_sentinel__', '__tok__', 99, 9.9)",
            [],
        )
        .expect("insert sentinel");
    drop(store);

    git(root, &["branch", "alias-point", &c_base]);
    let rep2 = sync_incremental(root).expect("sync after branch alias");
    assert!(!rep2.skipped, "git refs changed so sync shouldn't skip");

    let ro = Store::open_ro(&cfg.index_path()).expect("open ro");
    let sentinel_present: i64 = ro
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM term_identifier_pmi WHERE nl_term = '__pmi_skip_sentinel__'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        sentinel_present, 1,
        "rebuild_pmi must be skipped when git_stats.touched_tickets == 0"
    );
}
