use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

use kcli::code_intel::{
    compute_effective_diff_counts, detect_language, list_files_at_ref, load_or_parse_blob,
    parse_source_in_memory, resolve_file_at_ref, resolve_worktree_file, sync_worktree_code,
    CodeIntelError, SymbolKind,
};
use kcli::config::CompiledConfig;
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
release_branches = ["release/*", "main"]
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

    // Also verify `release_branches` priority (`release/*` beats `main` per config order `["release/*", "main"]`)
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
        "2026-01-11T09:00:00Z", // Older timestamp than main, yet higher branch priority!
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
