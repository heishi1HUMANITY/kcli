use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use flate2::write::GzEncoder;
use flate2::Compression;
use kcli::config::CompiledConfig;
use kcli::store::tokenizer::encode_fts_term;
use kcli::store::Store;
use rusqlite::Connection;
use serde_yaml_ng::Value as YamlValue;
use tar::{Builder, EntryType, Header};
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
fn test_okf_bundle_parsing_trust_tiers_links_aliases_footnotes_and_lossless_writer() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "okf-parse-test"
okf_bundle = "knowledge"

[history]
ticket_patterns = ['OKF-\d+']
"#,
    );

    write_file(
        root,
        "src/lottery.rs",
        r#"
pub fn expire_points(cur: i32) -> i32 {
    cur * 2
}
"#,
    );

    // Reserved index.md with custom frontmatter keys that MUST survive index.md regeneration
    write_file(
        root,
        "knowledge/index.md",
        r#"---
okf_version: "0.3"
title: "Custom Game KB"
description: "Gameplay and billing specifications"
license: "CC-BY-4.0"
x-custom-index:
  maintainer: "platform-team"
  retention_days: 90
---
# Placeholder
"#,
    );
    write_file(
        root,
        "knowledge/log.md",
        "# Knowledge Log\n\n## 2026-01-01\n- 00:00:00Z init: seeded bundle\n",
    );

    // Non-concept Markdown (no YAML frontmatter) must be skipped cleanly
    write_file(
        root,
        "knowledge/scratch_notes.md",
        "# Unstructured Notes\n\nJust plain markdown without OKF frontmatter.\n",
    );

    // 1. human_verified concept with unknown keys (both top-level and inside sources[]), links, aliases, tags, and footnote
    write_file(
        root,
        "knowledge/features/gacha-pity.md",
        r#"---
type: Feature
title: "ガチャ天井仕様"
description: "未使用交換Ptの期限切れ変換ルール"
tags:
  - gacha
  - compensation
status: stable
x-custom-tool:
  owner: gameplay
  priority: 1
generated:
  by: kcli/1.0
  at: "2026-12-01T10:00:00Z"
verified:
  - by: "human:alice"
    at: "2026-12-01T12:00:00Z"
x-kcli-aliases:
  - 天井
  - 交換Pt
sources:
  - id: expire-fn
    resource: "code://src/lottery.rs#expire_points"
    title: "Expiration function"
    x-extra-source-key: "preserve-me"
---
# Gacha Pity Overview

## Expiration Rule
Unused points expire automatically[^expire-fn].
See [Currency Rules](/glossary/currency.md) and [Pity Term](../glossary/pity-term.md) or [Docs](https://example.com).
"#,
    );

    // 2. machine_verified + deprecated + superseded_by concept
    write_file(
        root,
        "knowledge/glossary/currency.md",
        r#"---
type: Domain Term
title: "Currency Definition"
description: "Deprecated currency term"
status: deprecated
superseded_by: "glossary/pity-term"
generated:
  by: kcli/1.0
  at: "2026-12-01T10:00:00Z"
verified:
  - by: "process:ci-bot"
    at: "2026-12-01T10:05:00Z"
x-kcli-aliases:
  - 通貨
---
Deprecated currency definition.
"#,
    );

    // 3. unverified concept (verified[].at < generated.at) + stale_after
    write_file(
        root,
        "knowledge/glossary/pity-term.md",
        r#"---
type: Domain Term
title: "Ceiling Term"
description: "Canonical ceiling definition"
stale_after: "2099-12-31"
generated:
  by: kcli/1.0
  at: "2026-12-05T10:00:00Z"
verified:
  - by: "human:bob"
    at: "2026-12-01T08:00:00Z"
x-kcli-aliases:
  - PityLimit
---
Canonical term body.
"#,
    );

    git(root, &["add", "."]);
    git(root, &["commit", "-m", "OKF-1: seed OKF v0.3 bundle"]);

    let sync_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync", "--json"])
        .output()
        .expect("kcli sync");
    assert_eq!(sync_out.status.code(), Some(0));

    let cfg = CompiledConfig::load_from_dir(root).expect("load cfg");
    let ro = Store::open_ro(&cfg.index_path()).expect("open ro");

    // Verify exact okf_concepts rows & trust tiers
    let concepts: BTreeMap<String, (String, String, Option<String>, Option<String>)> = ro
        .conn()
        .prepare(
            "SELECT concept_id, trust_tier, status, superseded_by, stale_after FROM okf_concepts",
        )
        .expect("prep concepts")
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ),
            ))
        })
        .expect("query")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect")
        .into_iter()
        .collect();

    assert_eq!(concepts.len(), 3, "index/log/non-concept plain md skipped");
    assert!(!concepts.contains_key("scratch_notes"));
    assert!(!concepts.contains_key("index"));
    assert!(!concepts.contains_key("log"));

    assert_eq!(concepts["features/gacha-pity"].0, "human_verified");
    assert_eq!(concepts["glossary/currency"].0, "machine_verified");
    assert_eq!(concepts["glossary/currency"].1, "deprecated");
    assert_eq!(
        concepts["glossary/currency"].2.as_deref(),
        Some("glossary/pity-term")
    );
    assert_eq!(
        concepts["glossary/pity-term"].0, "unverified",
        "verified.at < generated.at must be unverified"
    );
    assert_eq!(
        concepts["glossary/pity-term"].3.as_deref(),
        Some("2099-12-31")
    );

    // Verify okf_sources.cited_lines heading + line number pinpoint
    let cited_json: String = ro
        .conn()
        .query_row(
            "SELECT cited_lines FROM okf_sources WHERE concept_id='features/gacha-pity' AND source_id='expire-fn'",
            [],
            |r| r.get(0),
        )
        .expect("cited_lines");
    let cited: serde_json::Value = serde_json::from_str(&cited_json).expect("valid cited json");
    let first_cite = &cited.as_array().expect("array")[0];
    assert_eq!(first_cite["heading"], "Expiration Rule");
    assert!(first_cite["line"].as_u64().unwrap_or(0) >= 24);

    // Verify okf_links resolved both bundle-absolute and file-relative links cleanly (ignoring https)
    let links: BTreeSet<String> = ro
        .conn()
        .prepare("SELECT to_concept_id FROM okf_links WHERE from_concept_id='features/gacha-pity'")
        .expect("prep links")
        .query_map([], |r| r.get::<_, String>(0))
        .expect("q")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect")
        .into_iter()
        .collect();
    assert_eq!(
        links,
        BTreeSet::from([
            "glossary/currency".to_string(),
            "glossary/pity-term".to_string()
        ])
    );

    // Verify alias_groups includes x-kcli-aliases and tags
    let alias_terms: BTreeSet<String> = ro
        .conn()
        .prepare("SELECT term_lower FROM alias_groups WHERE group_id='features/gacha-pity'")
        .expect("prep aliases")
        .query_map([], |r| r.get::<_, String>(0))
        .expect("q")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect")
        .into_iter()
        .collect();
    assert!(alias_terms.contains("天井"));
    assert!(alias_terms.contains("交換pt"));
    assert!(alias_terms.contains("gacha"));
    assert!(alias_terms.contains("compensation"));

    // Verify FTS5 entity_kind='okf' matches CJK
    let q_pity = encode_fts_term("天井").expect("fts term");
    let okf_hits: i64 = ro
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM fts_all WHERE entity_kind='okf' AND fts_all MATCH ?1",
            [&q_pity],
            |r| r.get(0),
        )
        .expect("fts okf match");
    assert_eq!(okf_hits, 1);

    // Now test lossless mutations: alias, anchor --refresh-hashes, verify, deprecate
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "alias", "features/gacha-pity", "ceiling_point"])
            .status()
            .expect("kb alias")
            .code(),
        Some(0)
    );
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "anchor", "features/gacha-pity", "--refresh-hashes"])
            .status()
            .expect("kb anchor")
            .code(),
        Some(0)
    );
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "verify", "glossary/pity-term", "--by", "human:carol"])
            .status()
            .expect("kb verify")
            .code(),
        Some(0)
    );

    // Verify unknown custom keys survived untouched on features/gacha-pity.md!
    let updated_raw =
        fs::read_to_string(root.join("knowledge/features/gacha-pity.md")).expect("read updated md");
    let yaml_end = updated_raw[4..].find("\n---\n").expect("closing fence") + 4;
    let parsed_yaml: YamlValue =
        serde_yaml_ng::from_str(&updated_raw[4..yaml_end]).expect("valid updated yaml");
    assert_eq!(parsed_yaml["x-custom-tool"]["owner"], "gameplay");
    assert_eq!(parsed_yaml["x-custom-tool"]["priority"], 1);
    assert_eq!(
        parsed_yaml["sources"][0]["x-extra-source-key"],
        "preserve-me"
    );
    assert!(parsed_yaml["sources"][0]["x-kcli-hash"]
        .as_str()
        .is_some_and(|h| h.len() == 16));

    // Verify index.md kept license & custom metadata while regenerating TOC cleanly
    let idx_raw = fs::read_to_string(root.join("knowledge/index.md")).expect("read index.md");
    assert!(idx_raw.contains("CC-BY-4.0"));
    assert!(idx_raw.contains("platform-team"));
    assert!(idx_raw.contains("[ガチャ天井仕様](features/gacha-pity.md)"));

    // Verify log.md has ## YYYY-MM-DD entries
    let log_raw = fs::read_to_string(root.join("knowledge/log.md")).expect("read log.md");
    assert!(log_raw.contains("kb verify: verified `glossary/pity-term` by `human:carol`"));

    // Verify no built-in lock files or quarantine dirs exist inside knowledge/
    assert!(!root.join("knowledge/.lock").exists());
    assert!(!root.join("knowledge/quarantine").exists());
}

#[test]
fn test_kb_check_4_layers_pinpoint_downstream_3way_missing_and_quiet_ok() {
    let dir = init_git_repo();
    let root = dir.path();

    let live_db_dir = tempfile::tempdir().expect("db tempdir");
    let live_db_path = live_db_dir.path().join("game_kb.sqlite");
    {
        let conn = Connection::open(&live_db_path).expect("open live sqlite");
        conn.execute_batch(
            "CREATE TABLE mst_lotteries (id INTEGER PRIMARY KEY, pity_limit INTEGER NOT NULL);",
        )
        .expect("seed sqlite");
    }

    let db_env = "KCLI_TEST_KB_CHECK_SQLITE";
    std::env::set_var(db_env, &live_db_path);

    write_file(
        root,
        "kcli.toml",
        &format!(
            r#"
[project]
name = "kb-check-4layer"
okf_bundle = "knowledge"

[history]
ticket_patterns = ['CHK-\d+']
downstream_branch = "downstream"

[limits]
max_okf_concept_chars = 120

[[schemas]]
driver = "sqlite"
dsn_env = "{db_env}"

[[docs]]
name = "manual"
glob = "docs/**/*.md"
"#
        ),
    );
    write_file(
        root,
        "src/pity.rs",
        "pub fn compute_pity(x: i32) -> i32 { x + 1 }\npub fn old_unchanged() -> i32 { 7 }\n",
    );
    write_file(
        root,
        "src/upstream_watch.rs",
        "pub fn watch_fn(v: i32) -> i32 { v * 10 }\n",
    );
    write_file(
        root,
        "src/deleted_forever.rs",
        "pub fn ephemeral() -> i32 { 1 }\n",
    );
    write_file(
        root,
        "docs/spec.md",
        "## Ceiling Spec\nInitial threshold is 200.\n",
    );
    git_with_date(root, &["add", "."], "2026-01-01T10:00:00Z");
    git_with_date(
        root,
        &["commit", "-m", "CHK-1: initial codebase"],
        "2026-01-01T10:00:00Z",
    );

    // Delete `src/deleted_forever.rs` on `main` BEFORE creating other branches so it is absent everywhere except git history!
    git(root, &["rm", "src/deleted_forever.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "CHK-4: delete legacy file"],
        "2026-01-02T10:00:00Z",
    );

    // Create another branch `feature-other` containing `src/only_on_other.rs`
    git(root, &["checkout", "-b", "feature-other"]);
    write_file(
        root,
        "src/only_on_other.rs",
        "pub fn branch_secret() -> i32 { 99 }\n",
    );
    git_with_date(
        root,
        &["add", "src/only_on_other.rs"],
        "2026-01-03T10:00:00Z",
    );
    git_with_date(
        root,
        &["commit", "-m", "CHK-2: branch only file"],
        "2026-01-03T10:00:00Z",
    );
    git(root, &["checkout", "main"]);

    // Create `downstream` branch modifying `src/upstream_watch.rs` ahead of main
    git(root, &["checkout", "-b", "downstream"]);
    write_file(
        root,
        "src/upstream_watch.rs",
        "pub fn watch_fn(v: i32) -> i32 { v * 99 + 5 }\n",
    );
    git_with_date(
        root,
        &["add", "src/upstream_watch.rs"],
        "2026-01-04T10:00:00Z",
    );
    git_with_date(
        root,
        &["commit", "-m", "CHK-3: downstream watch modification"],
        "2026-01-04T10:00:00Z",
    );
    git(root, &["checkout", "main"]);

    // Sync initial repo and create valid anchored concepts via `kb write`
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .env(db_env, &live_db_path)
            .args(["sync"])
            .status()
            .expect("sync")
            .code(),
        Some(0)
    );

    // Concept 1: clean unchanged concept -> `--quiet-ok` must print ZERO bytes and exit 0
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .env(db_env, &live_db_path)
            .args([
                "kb",
                "write",
                "concepts/clean",
                "--type",
                "Feature",
                "--source",
                "unchanged=code://src/pity.rs#old_unchanged",
                "--body",
                "## Clean\nStill fresh[^unchanged].\n",
            ])
            .status()
            .expect("write clean")
            .code(),
        Some(0)
    );
    let quiet_clean = Command::new(kcli_bin())
        .current_dir(root)
        .env(db_env, &live_db_path)
        .args(["kb", "check", "concepts/clean", "--quiet-ok"])
        .output()
        .expect("check clean quiet");
    assert_eq!(quiet_clean.status.code(), Some(0));
    assert!(
        quiet_clean.stdout.is_empty(),
        "--quiet-ok on clean file must emit empty stdout, got {:?}",
        String::from_utf8_lossy(&quiet_clean.stdout)
    );

    // Concept 2: upstream_watch matches `main` locally, but changed on `downstream` -> `[UPSTREAM-CHANGED in downstream]`
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .env(db_env, &live_db_path)
            .args([
                "kb",
                "write",
                "concepts/upstream",
                "--type",
                "Feature",
                "--source",
                "watch=code://src/upstream_watch.rs#watch_fn",
                "--body",
                "## Downstream Watch\nWatching upstream function[^watch].\n",
            ])
            .status()
            .expect("write upstream")
            .code(),
        Some(0)
    );
    let upstream_chk = Command::new(kcli_bin())
        .current_dir(root)
        .env(db_env, &live_db_path)
        .args(["kb", "check", "concepts/upstream", "--quiet-ok"])
        .output()
        .expect("check upstream");
    assert_eq!(upstream_chk.status.code(), Some(1));
    let upstream_txt = String::from_utf8_lossy(&upstream_chk.stdout);
    assert!(
        upstream_txt.contains("UPSTREAM-CHANGED in downstream"),
        "expected upstream warning, got:\n{upstream_txt}"
    );

    // Concept 3: write pinpoint concept anchoring code + db + doc, THEN mutate code, DB, and doc!
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .env(db_env, &live_db_path)
            .args([
                "kb",
                "write",
                "concepts/pinpoint",
                "--type",
                "Feature",
                "--source",
                "fn-pity=code://src/pity.rs#compute_pity",
                "--source",
                "tbl-mst=db://mst_lotteries#id,pity_limit",
                "--source",
                "doc-spec=doc://docs/spec.md#ceiling-spec",
                "--body",
                "## Core Pity\nLogic here[^fn-pity].\n\n## Table\nSchema[^tbl-mst] and doc[^doc-spec].\n",
            ])
            .status()
            .expect("write pinpoint")
            .code(),
        Some(0)
    );

    // Now mutate src/pity.rs `compute_pity` (CHK-5), SQLite table column type, and docs/spec.md!
    write_file(
        root,
        "src/pity.rs",
        "pub fn compute_pity(x: i32) -> i32 { x + 42 }\npub fn old_unchanged() -> i32 { 7 }\n",
    );
    git_with_date(root, &["add", "src/pity.rs"], "2026-01-10T10:00:00Z");
    git_with_date(
        root,
        &["commit", "-m", "CHK-5: change compute_pity offset"],
        "2026-01-10T10:00:00Z",
    );
    {
        // Recreate table with altered column type in SQLite to trigger column hash drift
        let conn = Connection::open(&live_db_path).expect("reopen sqlite");
        conn.execute_batch(
            "DROP TABLE mst_lotteries; CREATE TABLE mst_lotteries (id INTEGER PRIMARY KEY, pity_limit TEXT NOT NULL);",
        )
        .expect("alter live sqlite");
    }
    write_file(
        root,
        "docs/spec.md",
        "## Ceiling Spec\nUpdated threshold is 300.\n",
    );
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .env(db_env, &live_db_path)
            .args(["sync", "--full"])
            .status()
            .expect("sync full")
            .code(),
        Some(0)
    );

    let pin_chk = Command::new(kcli_bin())
        .current_dir(root)
        .env(db_env, &live_db_path)
        .args(["kb", "check", "concepts/pinpoint", "--quiet-ok"])
        .output()
        .expect("check pinpoint");
    assert_eq!(pin_chk.status.code(), Some(1));
    let pin_out = String::from_utf8_lossy(&pin_chk.stdout);
    assert!(
        pin_out.contains("CHK-5"),
        "expected commit ticket CHK-5 in:\n{pin_out}"
    );
    assert!(
        pin_out.contains("Core Pity"),
        "expected heading pinpoint in:\n{pin_out}"
    );
    assert!(
        pin_out.contains("line "),
        "expected line number pinpoint in:\n{pin_out}"
    );
    assert!(
        pin_out.contains("[^fn-pity]"),
        "expected footnote id in:\n{pin_out}"
    );
    assert!(
        pin_out.contains("[^tbl-mst]"),
        "expected db footnote staleness in:\n{pin_out}"
    );
    assert!(
        pin_out.contains("[^doc-spec]"),
        "expected doc footnote staleness in:\n{pin_out}"
    );

    // Layer 2 (3-way missing diagnosis)
    write_file(
        root,
        "knowledge/concepts/missing.md",
        r#"---
type: Feature
title: "Missing Cases"
sources:
  - id: m-branch
    resource: "code://src/only_on_other.rs#branch_secret"
  - id: m-hist
    resource: "code://src/deleted_forever.rs"
  - id: m-typo-sym
    resource: "code://src/pity.rs#compute_piti"
  - id: m-typo-db
    resource: "db://mst_lotteris"
---
Refs[^m-branch][^m-hist][^m-typo-sym][^m-typo-db].
"#,
    );
    let miss_chk = Command::new(kcli_bin())
        .current_dir(root)
        .env(db_env, &live_db_path)
        .args(["kb", "check", "concepts/missing"])
        .output()
        .expect("check missing");
    assert_eq!(miss_chk.status.code(), Some(1));
    let miss_out = String::from_utf8_lossy(&miss_chk.stdout);
    assert!(
        miss_out.contains("MISSING-OTHER-BRANCH") && miss_out.contains("feature-other"),
        "expected branch diagnosis in:\n{miss_out}"
    );
    assert!(
        miss_out.contains("MISSING-HISTORY") && miss_out.contains("CHK-4"),
        "expected history deletion diagnosis in:\n{miss_out}"
    );
    assert!(
        miss_out.contains("MISSING-NOT-FOUND") && miss_out.contains("compute_pity"),
        "expected symbol typo suggestions in:\n{miss_out}"
    );
    assert!(
        miss_out.contains("MISSING-NOT-FOUND") && miss_out.contains("mst_lotteries"),
        "expected db table typo suggestions in:\n{miss_out}"
    );

    // Layer 3 (unanchored backtick modified after generated_at) + Layer 4 checks
    write_file(
        root,
        "knowledge/concepts/unanchored.md",
        r#"---
type: Feature
title: "Unanchored Advisory"
stale_after: "2020-01-01"
generated:
  by: kcli/1.0
  at: "2026-01-05T00:00:00Z"
---
Talks about `compute_pity` without an explicit source anchor, and exceeds the tiny 120 character body limit set in kcli.toml for testing Layer 4 split recommendations cleanly!
"#,
    );
    write_file(
        root,
        "knowledge/concepts/broken_yaml.md",
        "---\ntype: [unclosed\n---\nbad\n",
    );
    write_file(
        root,
        "knowledge/concepts/no_type.md",
        "---\ntitle: Missing Type\n---\nBody\n",
    );

    let l34_chk = Command::new(kcli_bin())
        .current_dir(root)
        .env(db_env, &live_db_path)
        .args([
            "kb",
            "check",
            "concepts/unanchored",
            "concepts/broken_yaml",
            "concepts/no_type",
        ])
        .output()
        .expect("check layer 3 & 4");
    assert_eq!(l34_chk.status.code(), Some(1));
    let l34_out = String::from_utf8_lossy(&l34_chk.stdout);
    assert!(l34_out.contains("UNANCHORED") && l34_out.contains("compute_pity"));
    assert!(l34_out.contains("STALE-AFTER"));
    assert!(l34_out.contains("TOO-LARGE"));
    assert!(l34_out.contains("INVALID-OKF"));

    std::env::remove_var(db_env);
}

#[test]
fn test_cli_kb_write_stdin_anchor_discover_alias_pack_import_and_security() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "kb-cmds-e2e"
okf_bundle = "knowledge"

[history]
ticket_patterns = ['CMD-\d+']

[[schemas]]
driver = "ddl_only"
migrations_dir = "db/migrations"
"#,
    );
    write_file(
        root,
        "src/calc.rs",
        "pub fn calc_bonus(base: i32) -> i32 { base + 10 }\n",
    );
    write_file(
        root,
        "db/migrations/001.sql",
        "CREATE TABLE reward_rules (id INT PRIMARY KEY, bonus_rate INT NOT NULL);\n",
    );
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "CMD-1: seed calc and reward_rules"]);

    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["sync"])
            .status()
            .expect("sync")
            .code(),
        Some(0)
    );

    // 1. `kb write` reading body from piped stdin + --source + --tags + --aliases
    let mut write_child = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "features/bonus",
            "--type",
            "Feature",
            "--title",
            "Daily Bonus Rules",
            "--desc",
            "Computes daily login bonus",
            "--tags",
            "rewards,daily",
            "--aliases",
            "ボーナス,ログイン報酬",
            "--source",
            "calc=code://src/calc.rs#calc_bonus",
            "--by",
            "human:alice",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kb write");
    {
        let stdin = write_child.stdin.as_mut().expect("stdin");
        stdin
            .write_all(b"## Bonus Formula\nCalls `calc_bonus`[^calc].\n")
            .expect("write stdin");
    }
    let write_res = write_child.wait_with_output().expect("wait kb write");
    assert_eq!(
        write_res.status.code(),
        Some(0),
        "kb write failed: stderr={}",
        String::from_utf8_lossy(&write_res.stderr)
    );
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "check", "features/bonus", "--quiet-ok"])
            .status()
            .expect("check bonus")
            .code(),
        Some(0)
    );

    // 2. `kb anchor --discover` automatically binds unanchored backtick refs (`calc_bonus`, `reward_rules`) + footnotes
    write_file(
        root,
        "knowledge/features/rewards.md",
        r#"---
type: Feature
title: "Reward Discovery"
description: "Uses calc_bonus and reward_rules"
---
## Rule
Reads `reward_rules` and invokes `calc_bonus`.
"#,
    );
    let anchor_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "anchor", "features/rewards", "--discover"])
        .output()
        .expect("kb anchor --discover");
    assert_eq!(anchor_out.status.code(), Some(0));
    let rewards_md =
        fs::read_to_string(root.join("knowledge/features/rewards.md")).expect("read rewards.md");
    assert!(rewards_md.contains("code://src/calc.rs#calc_bonus"));
    assert!(rewards_md.contains("db://reward_rules"));
    assert!(rewards_md.contains("`reward_rules`[^"));
    assert!(rewards_md.contains("`calc_bonus`[^"));
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "check", "features/rewards", "--quiet-ok"])
            .status()
            .expect("check discovered")
            .code(),
        Some(0)
    );

    // 3. `kb alias` immediate add & --remove in SQLite alias_groups
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "alias", "features/bonus", "特典報酬"])
            .status()
            .expect("alias add")
            .code(),
        Some(0)
    );
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "alias", "features/bonus", "ボーナス", "--remove"])
            .status()
            .expect("alias remove")
            .code(),
        Some(0)
    );
    {
        let cfg = CompiledConfig::load_from_dir(root).expect("load cfg");
        let ro = Store::open_ro(&cfg.index_path()).expect("open ro");
        let terms: BTreeSet<String> = ro
            .conn()
            .prepare("SELECT term_lower FROM alias_groups WHERE group_id='features/bonus'")
            .expect("prep")
            .query_map([], |r| r.get::<_, String>(0))
            .expect("q")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect")
            .into_iter()
            .collect();
        assert!(terms.contains("特典報酬"));
        assert!(terms.contains("ログイン報酬"));
        assert!(!terms.contains("ボーナス"));
    }

    // 4. `kb deprecate --superseded-by`
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args([
                "kb",
                "deprecate",
                "features/rewards",
                "--superseded-by",
                "features/bonus",
            ])
            .status()
            .expect("kb deprecate")
            .code(),
        Some(0)
    );
    let idx_content = fs::read_to_string(root.join("knowledge/index.md")).expect("read index");
    assert!(idx_content.contains("deprecated -> features/bonus"));

    // 5. `kb pack` & `kb import --check` into a second repository
    let archive_dir = tempfile::tempdir().expect("archive dir");
    let archive_path = archive_dir.path().join("shared_kb.tar.gz");
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "pack", archive_path.to_str().unwrap()])
            .status()
            .expect("kb pack")
            .code(),
        Some(0)
    );
    assert!(archive_path.is_file());

    // Repo B with identical code -> `kb import --check` passes (exit 0)
    let dir2 = init_git_repo();
    let root2 = dir2.path();
    write_file(
        root2,
        "kcli.toml",
        r#"
[project]
name = "repo-b"
[[schemas]]
driver = "ddl_only"
migrations_dir = "db/migrations"
"#,
    );
    write_file(
        root2,
        "src/calc.rs",
        "pub fn calc_bonus(base: i32) -> i32 { base + 10 }\n",
    );
    write_file(
        root2,
        "db/migrations/001.sql",
        "CREATE TABLE reward_rules (id INT PRIMARY KEY, bonus_rate INT NOT NULL);\n",
    );
    git(root2, &["add", "."]);
    git(root2, &["commit", "-m", "init repo B"]);

    let imp_clean = Command::new(kcli_bin())
        .current_dir(root2)
        .args(["kb", "import", archive_path.to_str().unwrap(), "--check"])
        .output()
        .expect("kb import clean");
    assert_eq!(
        imp_clean.status.code(),
        Some(0),
        "import --check on matching repo B should exit 0: stdout={}, stderr={}",
        String::from_utf8_lossy(&imp_clean.stdout),
        String::from_utf8_lossy(&imp_clean.stderr)
    );

    // Mutate `src/calc.rs` in repo B -> `kb import --check` catches stale anchor and exits 1
    write_file(
        root2,
        "src/calc.rs",
        "pub fn calc_bonus(base: i32) -> i32 { base + 999 }\n",
    );
    git(root2, &["add", "src/calc.rs"]);
    git(root2, &["commit", "-m", "diverge calc"]);
    let imp_stale = Command::new(kcli_bin())
        .current_dir(root2)
        .args(["kb", "import", archive_path.to_str().unwrap(), "--check"])
        .output()
        .expect("kb import stale");
    assert_eq!(imp_stale.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&imp_stale.stdout).contains("STALE-ANCHOR"));

    // 6. Security confinement: reject path traversal & symlink/tar-slip attacks (exit 2)
    let bad_write = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "../evil_outside",
            "--type",
            "Concept",
            "--body",
            "nope",
        ])
        .output()
        .expect("bad write");
    assert_eq!(bad_write.status.code(), Some(2));
    assert!(!root.join("evil_outside.md").exists());

    // Craft malicious .tar.gz with symlink entry
    let symlink_tar = archive_dir.path().join("evil_sym.tar.gz");
    {
        let f = fs::File::create(&symlink_tar).expect("create evil tar");
        let enc = GzEncoder::new(f, Compression::default());
        let mut builder = Builder::new(enc);
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        builder
            .append_link(&mut header, "features/sym.md", "/etc/passwd")
            .expect("append symlink");
        builder
            .into_inner()
            .expect("finish")
            .finish()
            .expect("gzip");
    }
    let sym_import = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "import", symlink_tar.to_str().unwrap()])
        .output()
        .expect("sym import");
    assert_eq!(sym_import.status.code(), Some(2));
    assert!(!root.join("knowledge/features/sym.md").exists());

    // Craft malicious .tar.gz with raw `../escape.md` GNU header name
    let slip_tar = archive_dir.path().join("evil_slip.tar.gz");
    {
        let f = fs::File::create(&slip_tar).expect("create slip tar");
        let enc = GzEncoder::new(f, Compression::default());
        let mut builder = Builder::new(enc);
        let payload = b"escaped!";
        let mut header = Header::new_gnu();
        let name_bytes = b"../escape.md";
        let raw_hdr = header.as_gnu_mut().expect("gnu hdr");
        raw_hdr.name[..name_bytes.len()].copy_from_slice(name_bytes);
        header.set_entry_type(EntryType::Regular);
        header.set_size(payload.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append(&header, &payload[..])
            .expect("append slip entry");
        builder
            .into_inner()
            .expect("finish")
            .finish()
            .expect("gzip");
    }
    let slip_import = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "import", slip_tar.to_str().unwrap()])
        .output()
        .expect("slip import");
    assert_eq!(slip_import.status.code(), Some(2));
    assert!(!root.join("escape.md").exists());
}
