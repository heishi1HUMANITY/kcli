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

    // Verify alias_groups includes x-kcli-aliases ONLY (tags must NOT pollute alias_groups)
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
    assert!(!alias_terms.contains("gacha"));
    assert!(!alias_terms.contains("compensation"));

    // Verify Domain Term title IS registered in alias_groups alongside x-kcli-aliases
    let term_aliases: BTreeSet<String> = ro
        .conn()
        .prepare("SELECT term_lower FROM alias_groups WHERE group_id='glossary/pity-term'")
        .expect("prep term aliases")
        .query_map([], |r| r.get::<_, String>(0))
        .expect("q")
        .collect::<Result<Vec<_>, _>>()
        .expect("collect")
        .into_iter()
        .collect();
    assert!(term_aliases.contains("ceiling term"));
    assert!(term_aliases.contains("pitylimit"));

    // Verify FTS5 entity_kind='okf' matches CJK and tags are still searchable in fts_all.alias_tok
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
    let q_tag = encode_fts_term("gacha").expect("fts tag");
    let tag_hits: i64 = ro
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM fts_all WHERE entity_kind='okf' AND fts_all MATCH ?1",
            [&q_tag],
            |r| r.get(0),
        )
        .expect("fts tag match");
    assert_eq!(tag_hits, 1);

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
            "--body",
            "-",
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

#[test]
fn test_audit_regressions_ro_exclusions_anchors_and_history() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "audit-reg-1"
okf_bundle = "knowledge"

[paths]
exclude = ["knowledge/secrets/**"]
strip_prefixes = ["src/"]

[history]
ticket_patterns = ['AUD-\d+']
downstream_branch = "origin/nonexistent-downstream"
"#,
    );

    write_file(
        root,
        "src/bonus.rs",
        r#"
pub fn calc_bonus(x: i32) -> i32 {
    x + 10
}

pub fn calc_bonus_v2(x: i32) -> i32 {
    x + 20
}

pub fn legacy_fee(x: i32) -> i32 {
    x + 1
}
"#,
    );
    write_file(root, "knowledge/secrets/s.md", "secret token do not read\n");

    git(root, &["add", "."]);
    git_with_date(
        root,
        &["commit", "-m", "AUD-101 initial commit with bonus and fee"],
        "2026-01-01T10:00:00Z",
    );

    // Create a commit only reachable from a tag (`unindexed_tag`) on an alternate branch
    // before deleting the branch, so `unindexed_tag`'s blob is never indexed in `blob_meta`.
    git(root, &["checkout", "-b", "temp-tag-branch"]);
    write_file(
        root,
        "src/tagged.rs",
        r#"
pub fn tagged_only(v: i32) -> i32 {
    v * 99
}
"#,
    );
    git(root, &["add", "src/tagged.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "AUD-102 tagged snapshot"],
        "2026-01-02T10:00:00Z",
    );
    git(root, &["tag", "unindexed_tag"]);
    git(root, &["checkout", "main"]);
    git(root, &["branch", "-D", "temp-tag-branch"]);

    // Modify bonus & remove legacy_fee on main so `calc_bonus_v2` has a commit after concept generated_at,
    // and `legacy_fee` has commit_symbols change_kind = 'del'.
    write_file(
        root,
        "src/bonus.rs",
        r#"
pub fn calc_bonus(x: i32) -> i32 {
    x + 10
}

pub fn calc_bonus_v2(x: i32) -> i32 {
    x + 21
}
"#,
    );
    git(root, &["add", "src/bonus.rs"]);
    git_with_date(
        root,
        &["commit", "-m", "AUD-103 update v2 and delete legacy_fee"],
        "2026-01-05T10:00:00Z",
    );

    // Sync index (only indexes main, NOT `unindexed_tag`).
    let sync = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync"])
        .output()
        .expect("sync");
    assert_eq!(sync.status.code(), Some(0));

    // 1. Write a concept anchored to `calc_bonus` generated BEFORE 2026-01-05, mentioning `calc_bonus_v2`
    // and verify `calc_bonus_v2` is NOT suppressed by `calc_bonus` substring match.
    write_file(
        root,
        "knowledge/features/bonus.md",
        r#"---
type: Feature
title: Bonus Feature
description: Covers bonus rules
status: stable
generated:
  by: manual
  at: 2026-01-03T00:00:00Z
  custom_meta: keep-me
sources:
  - id: bonus-v1
    resource: code://bonus.rs#calc_bonus
    x-kcli-hash: "placeholder"
---
Uses `calc_bonus`[^bonus-v1] and also calls `calc_bonus_v2`.
"#,
    );
    let anchor_res = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "anchor", "features/bonus", "--refresh-hashes"])
        .output()
        .expect("anchor refresh");
    assert_eq!(anchor_res.status.code(), Some(0));

    // Check Layer 3 detects UNANCHORED `calc_bonus_v2` without substring suppression
    // and does NOT emit false positive for unfetched `downstream_branch`.
    let chk_bonus = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check", "features/bonus"])
        .output()
        .expect("check bonus");
    assert_eq!(chk_bonus.status.code(), Some(1));
    let chk_out = String::from_utf8_lossy(&chk_bonus.stdout);
    assert!(
        chk_out.contains("UNANCHORED") && chk_out.contains("calc_bonus_v2"),
        "expected Layer 3 UNANCHORED for calc_bonus_v2 without calc_bonus substring suppression, got:\n{chk_out}"
    );
    assert!(
        !chk_out.contains("UPSTREAM-CHANGED"),
        "unfetched downstream_branch must not trigger UPSTREAM-CHANGED, got:\n{chk_out}"
    );

    // Check `kb anchor --discover` also discovers `calc_bonus_v2` (not suppressed by `calc_bonus`).
    let disc = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "anchor", "features/bonus", "--discover"])
        .output()
        .expect("discover");
    assert_eq!(disc.status.code(), Some(0));
    let bonus_after = fs::read_to_string(root.join("knowledge/features/bonus.md")).unwrap();
    assert!(
        bonus_after.contains("calc_bonus_v2"),
        "expected discover to anchor calc_bonus_v2, got:\n{bonus_after}"
    );

    // Check `[paths].exclude`: `secrets/s.md` ignored by `kb check`, `kb pack`, `overview`, and rejected on `kb write`.
    let ov = Command::new(kcli_bin())
        .current_dir(root)
        .output()
        .expect("overview");
    assert_eq!(ov.status.code(), Some(0));
    let ov_s = String::from_utf8_lossy(&ov.stdout);
    assert!(
        ov_s.contains("OKF concepts: 1"),
        "excluded knowledge/secrets/s.md must not be counted in overview, got:\n{ov_s}"
    );

    let chk_all = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check"])
        .output()
        .expect("check all");
    assert_eq!(
        chk_all.status.code(),
        Some(0),
        "excluded knowledge/secrets/s.md must be ignored in kb check: stdout={}, stderr={}",
        String::from_utf8_lossy(&chk_all.stdout),
        String::from_utf8_lossy(&chk_all.stderr)
    );

    let pack_tmp = tempfile::tempdir().expect("pack tmp");
    let pack_tgz = pack_tmp.path().join("bundle.tar.gz");
    let pack = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "pack", pack_tgz.to_str().unwrap()])
        .output()
        .expect("pack");
    assert_eq!(pack.status.code(), Some(0));
    let pack_out = String::from_utf8_lossy(&pack.stdout);
    assert!(
        !pack_out.contains("secrets/s.md"),
        "excluded secrets/s.md must not be packed: {pack_out}"
    );

    let write_excl = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "secrets/s",
            "--type",
            "Feature",
            "--body",
            "x",
        ])
        .output()
        .expect("write excluded");
    assert_eq!(write_excl.status.code(), Some(2));
    assert_eq!(
        fs::read_to_string(root.join("knowledge/secrets/s.md")).unwrap(),
        "secret token do not read\n"
    );

    // 2. Test `--ref unindexed_tag` on CLI RO store (previously crashed with SQLITE_READONLY).
    let cfg = CompiledConfig::load_for_repo_root(root).unwrap();
    let ro = Store::open_ro(&cfg.index_path()).unwrap();
    let tag_parsed =
        kcli::code_intel::resolve_file_at_ref_ro(&cfg, &ro, "src/tagged.rs", Some("unindexed_tag"))
            .unwrap()
            .expect("tagged blob resolves RO");
    let tagged_hash = tag_parsed.0.symbols[0].norm_ast_hash.clone();
    write_file(
        root,
        "knowledge/features/tagged.md",
        &format!(
            "---\ntype: Feature\ntitle: Tagged\nstatus: stable\nsources:\n  - id: tg\n    resource: code://tagged.rs#tagged_only\n    x-kcli-hash: \"{tagged_hash}\"\n---\nTagged `tagged_only`[^tg].\n"
        ),
    );
    let chk_tag = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check", "features/tagged", "--ref", "unindexed_tag"])
        .output()
        .expect("check --ref unindexed_tag");
    assert_eq!(
        chk_tag.status.code(),
        Some(0),
        "kb check --ref unindexed_tag must succeed cleanly on RO store: stdout={}, stderr={}",
        String::from_utf8_lossy(&chk_tag.stdout),
        String::from_utf8_lossy(&chk_tag.stderr)
    );

    // 3. Test dash-prefixed `--ref` rejection (`--ref=--all`).
    let bad_ref = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check", "--ref=--all"])
        .output()
        .expect("bad ref");
    assert_eq!(bad_ref.status.code(), Some(2));

    // 4. Test non-code file anchor `code://kcli.toml` modified in worktree checked on RO store.
    let w_toml = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "features/cfgdoc",
            "--type",
            "Feature",
            "--source",
            "cfg=code://kcli.toml",
            "--body",
            "Tracks `kcli.toml`[^cfg].",
        ])
        .output()
        .expect("write cfgdoc");
    assert_eq!(w_toml.status.code(), Some(0));
    let mut kcli_toml_text = fs::read_to_string(root.join("kcli.toml")).unwrap();
    kcli_toml_text.push_str("\n# modified after anchor\n");
    fs::write(root.join("kcli.toml"), kcli_toml_text).unwrap();
    let chk_toml = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check", "features/cfgdoc"])
        .output()
        .expect("check cfgdoc");
    assert_eq!(
        chk_toml.status.code(),
        Some(1),
        "modified code://kcli.toml should exit 1 STALE (never SQLITE_READONLY exit 2): stdout={}, stderr={}",
        String::from_utf8_lossy(&chk_toml.stdout),
        String::from_utf8_lossy(&chk_toml.stderr)
    );
    assert!(String::from_utf8_lossy(&chk_toml.stdout).contains("STALE"));

    // 5. Test `strip_prefixes = ["src/"]` + deleted symbol reports `MISSING-HISTORY`.
    write_file(
        root,
        "knowledge/features/deleted_sym.md",
        "---\ntype: Feature\ntitle: Deleted Sym\nstatus: stable\nsources:\n  - id: del\n    resource: code://bonus.rs#legacy_fee\n    x-kcli-hash: \"deadbeefdeadbeef\"\n---\nCalls `legacy_fee`[^del].\n",
    );
    let chk_del = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check", "features/deleted_sym"])
        .output()
        .expect("check deleted sym");
    assert_eq!(chk_del.status.code(), Some(1));
    let del_out = String::from_utf8_lossy(&chk_del.stdout);
    assert!(
        del_out.contains("MISSING-HISTORY") && del_out.contains("AUD-103"),
        "expected MISSING-HISTORY via strip_prefixes + del change_kind, got:\n{del_out}"
    );
}

#[test]
fn test_audit_regressions_metadata_fences_import_and_validation() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "audit-reg-2"
okf_bundle = "knowledge"
"#,
    );
    write_file(
        root,
        "src/core.rs",
        r#"
pub fn compute_x(a: i32) -> i32 {
    a + 7
}
"#,
    );
    git(root, &["add", "."]);
    git_with_date(root, &["commit", "-m", "initial"], "2026-02-01T10:00:00Z");

    let sync = Command::new(kcli_bin())
        .current_dir(root)
        .args(["sync"])
        .output()
        .expect("sync");
    assert_eq!(sync.status.code(), Some(0));

    // 1. Preserve `generated:` unknown nested key & `sources:` key position on `kb write`.
    write_file(
        root,
        "knowledge/features/preserve.md",
        r#"---
type: Feature
title: Preserve Layout
status: stable
generated:
  by: earlier-tool
  at: 2026-02-01T00:00:00Z
  custom_meta: keep-nested
sources:
  - id: existing
    resource: code://src/core.rs#compute_x
custom_tail: keep-order
---
```rust
let example = `compute_x`;
```

Real call site is `compute_x`.
"#,
    );
    let wr = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "features/preserve",
            "--desc",
            "Updated",
            "--source",
            "cx=code://src/core.rs#compute_x",
        ])
        .output()
        .expect("kb write preserve");
    assert_eq!(wr.status.code(), Some(0));
    let pres_txt = fs::read_to_string(root.join("knowledge/features/preserve.md")).unwrap();
    assert!(
        pres_txt.contains("custom_meta: keep-nested"),
        "generated.custom_meta must be preserved:\n{pres_txt}"
    );
    let pos_sources = pres_txt.find("sources:").expect("sources present");
    let pos_tail = pres_txt.find("custom_tail:").expect("custom_tail present");
    assert!(
        pos_sources < pos_tail,
        "sources: key position must remain before custom_tail:\n{pres_txt}"
    );

    // 2. Fence-safe `--discover` must NOT inject footnotes inside fenced blocks.
    write_file(
        root,
        "knowledge/features/fence_disc.md",
        r#"---
type: Feature
title: Fence Discover
status: stable
---
```rust
`compute_x`
```

Real prose mentions `compute_x` here.
"#,
    );
    let disc = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "anchor", "features/fence_disc", "--discover"])
        .output()
        .expect("discover fence");
    assert_eq!(disc.status.code(), Some(0));
    let fence_after = fs::read_to_string(root.join("knowledge/features/fence_disc.md")).unwrap();
    assert!(
        fence_after.contains("```rust\n`compute_x`\n```"),
        "fenced block must remain untouched:\n{fence_after}"
    );
    assert!(
        fence_after.contains("Real prose mentions `compute_x`[^"),
        "footnote must be placed on prose line outside fence:\n{fence_after}"
    );

    // 3. Invalid `stale_after` and invalid `log.md` missing date headings.
    write_file(
        root,
        "knowledge/features/bad_date.md",
        "---\ntype: Feature\ntitle: Bad Date\nstale_after: not-a-timestamp\n---\nBody\n",
    );
    write_file(
        root,
        "knowledge/log.md",
        "# Knowledge Log\n- missing date heading bullet\n",
    );
    let chk_bad = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check"])
        .output()
        .expect("check invalid stale_after and log.md");
    assert_eq!(chk_bad.status.code(), Some(1));
    let bad_out = String::from_utf8_lossy(&chk_bad.stdout);
    assert!(
        bad_out.contains("unparseable `stale_after`") && bad_out.contains("date headings"),
        "expected INVALID-OKF for bad stale_after and missing log date heading:\n{bad_out}"
    );

    // Fix bad_date & log.md, create an intentionally stale host concept to test empty-concept import --check.
    fs::remove_file(root.join("knowledge/features/bad_date.md")).unwrap();
    fs::remove_file(root.join("knowledge/log.md")).unwrap();
    write_file(
        root,
        "knowledge/features/unrelated_stale.md",
        "---\ntype: Feature\ntitle: Unrelated Stale\nstatus: stable\nsources:\n  - id: old\n    resource: code://src/core.rs#compute_x\n    x-kcli-hash: \"0000000000000000\"\n---\nBody `compute_x`[^old]\n",
    );

    // 4. `kb import --check` with 0 concepts (only `knowledge/index.md`) skips host check & strips prefix.
    let tmp = tempfile::tempdir().expect("tmp");
    let empty_tgz = tmp.path().join("only_idx.tar.gz");
    {
        let f = fs::File::create(&empty_tgz).unwrap();
        let enc = GzEncoder::new(f, Compression::default());
        let mut builder = Builder::new(enc);
        let payload = b"---\nokf_version: \"0.3\"\n---\n# Index\n";
        let mut hdr = Header::new_gnu();
        hdr.set_entry_type(EntryType::Regular);
        hdr.set_size(payload.len() as u64);
        hdr.set_mode(0o644);
        hdr.set_cksum();
        builder
            .append_data(&mut hdr, "knowledge/index.md", &payload[..])
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap();
    }
    let imp_empty = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "import", "--check", empty_tgz.to_str().unwrap()])
        .output()
        .expect("import empty archive --check");
    assert_eq!(
        imp_empty.status.code(),
        Some(0),
        "0-concept archive with --check must exit 0 cleanly: stdout={}, stderr={}",
        String::from_utf8_lossy(&imp_empty.stdout),
        String::from_utf8_lossy(&imp_empty.stderr)
    );
    assert!(
        !root.join("knowledge/knowledge").exists(),
        "must not create nested knowledge/knowledge directory"
    );

    // 5. Prefixed `knowledge/features/prefixed.md` imports cleanly to `knowledge/features/prefixed.md`.
    let pref_tgz = tmp.path().join("prefixed.tar.gz");
    {
        let f = fs::File::create(&pref_tgz).unwrap();
        let enc = GzEncoder::new(f, Compression::default());
        let mut builder = Builder::new(enc);
        let payload = b"---\ntype: Feature\ntitle: Prefixed\nstatus: stable\n---\nClean body\n";
        let mut hdr = Header::new_gnu();
        hdr.set_entry_type(EntryType::Regular);
        hdr.set_size(payload.len() as u64);
        hdr.set_mode(0o644);
        hdr.set_cksum();
        builder
            .append_data(&mut hdr, "knowledge/features/prefixed.md", &payload[..])
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap();
    }
    let imp_pref = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "import", "--check", pref_tgz.to_str().unwrap()])
        .output()
        .expect("import prefixed archive --check");
    assert_eq!(imp_pref.status.code(), Some(0));
    assert!(root.join("knowledge/features/prefixed.md").is_file());
    assert!(!root
        .join("knowledge/knowledge/features/prefixed.md")
        .exists());
}

#[cfg(unix)]
#[test]
fn test_audit_re_review_symlinks_empty_ref_and_post_sync_exclusions() {
    use std::os::unix::fs::symlink;

    // 1. Symlinked OKF bundle root: sync/overview must not index external concepts;
    //    kb check / pack / anchor must fail closed with exit 2.
    {
        let dir = init_git_repo();
        let root = dir.path();
        let ext_dir = tempfile::tempdir().expect("ext dir");
        write_file(
            ext_dir.path(),
            "features/leaked.md",
            "---\ntype: Feature\ntitle: Leaked\nstatus: stable\n---\nExternal body\n",
        );
        write_file(
            root,
            "kcli.toml",
            "[project]\nname = \"sym-root\"\nokf_bundle = \"knowledge\"\n",
        );
        write_file(root, "src/lib.rs", "pub fn ok() {}\n");
        git(root, &["add", "."]);
        git_with_date(root, &["commit", "-m", "init"], "2026-03-01T10:00:00Z");

        symlink(ext_dir.path(), root.join("knowledge")).expect("symlink knowledge");

        let sync = Command::new(kcli_bin())
            .current_dir(root)
            .args(["sync"])
            .output()
            .expect("sync");
        assert_eq!(sync.status.code(), Some(0));

        let ov = Command::new(kcli_bin())
            .current_dir(root)
            .output()
            .expect("overview");
        assert_eq!(ov.status.code(), Some(0));
        assert!(
            String::from_utf8_lossy(&ov.stdout).contains("OKF concepts: 0"),
            "symlinked bundle must not be scanned/counted by sync or overview:\n{}",
            String::from_utf8_lossy(&ov.stdout)
        );

        let chk = Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "check"])
            .output()
            .expect("kb check");
        assert_eq!(chk.status.code(), Some(2));

        let pack_tgz = ext_dir.path().join("out.tar.gz");
        let pack = Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "pack", pack_tgz.to_str().unwrap()])
            .output()
            .expect("kb pack");
        assert_eq!(pack.status.code(), Some(2));

        let anchor = Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "anchor"])
            .output()
            .expect("kb anchor");
        assert_eq!(anchor.status.code(), Some(2));
        assert!(!ext_dir.path().join("index.md").exists());
    }

    // 2. Nested `okf_bundle = "docs/knowledge"` where ancestor `docs` is a symlink.
    {
        let dir = init_git_repo();
        let root = dir.path();
        let ext_dir = tempfile::tempdir().expect("ext nested dir");
        write_file(
            ext_dir.path(),
            "knowledge/features/secret.md",
            "---\ntype: Feature\ntitle: Secret\nstatus: stable\n---\nExternal\n",
        );
        write_file(
            root,
            "kcli.toml",
            "[project]\nname = \"sym-ancestor\"\nokf_bundle = \"docs/knowledge\"\n",
        );
        write_file(root, "src/lib.rs", "pub fn ok() {}\n");
        git(root, &["add", "."]);
        git_with_date(root, &["commit", "-m", "init"], "2026-03-01T10:00:00Z");

        symlink(ext_dir.path(), root.join("docs")).expect("symlink docs ancestor");

        let ov = Command::new(kcli_bin())
            .current_dir(root)
            .output()
            .expect("overview nested");
        assert_eq!(ov.status.code(), Some(0));
        assert!(String::from_utf8_lossy(&ov.stdout).contains("OKF concepts: 0"));

        let chk = Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "check"])
            .output()
            .expect("kb check nested");
        assert_eq!(chk.status.code(), Some(2));

        let wr = Command::new(kcli_bin())
            .current_dir(root)
            .args([
                "kb",
                "write",
                "features/x",
                "--type",
                "Feature",
                "--body",
                "hi",
            ])
            .output()
            .expect("kb write nested");
        assert_eq!(wr.status.code(), Some(2));
    }

    // 3. Symlinked `knowledge/index.md` and `knowledge/log.md` rejected on `kb check`,
    //    plus empty-bundle `kb check --ref=--all` rejected with exit 2.
    {
        let dir = init_git_repo();
        let root = dir.path();
        let ext_dir = tempfile::tempdir().expect("ext files");
        write_file(
            root,
            "kcli.toml",
            "[project]\nname = \"sym-reserved\"\nokf_bundle = \"knowledge\"\n",
        );
        write_file(root, "src/lib.rs", "pub fn ok() {}\n");
        git(root, &["add", "."]);
        git_with_date(root, &["commit", "-m", "init"], "2026-03-01T10:00:00Z");

        let sync = Command::new(kcli_bin())
            .current_dir(root)
            .args(["sync"])
            .output()
            .expect("sync");
        assert_eq!(sync.status.code(), Some(0));

        let bad_ref_empty = Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "check", "--ref=--all"])
            .output()
            .expect("empty bundle --ref=--all");
        assert_eq!(bad_ref_empty.status.code(), Some(2));

        fs::create_dir_all(root.join("knowledge")).unwrap();
        write_file(
            ext_dir.path(),
            "ext_idx.md",
            "---\nokf_version: \"0.3\"\n---\n# Ext\n",
        );
        symlink(
            ext_dir.path().join("ext_idx.md"),
            root.join("knowledge/index.md"),
        )
        .expect("symlink index.md");
        let chk_idx = Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "check"])
            .output()
            .expect("chk sym index");
        assert_eq!(chk_idx.status.code(), Some(2));
        fs::remove_file(root.join("knowledge/index.md")).unwrap();

        write_file(ext_dir.path(), "ext_log.md", "## 2026-03-01\n- ext\n");
        symlink(
            ext_dir.path().join("ext_log.md"),
            root.join("knowledge/log.md"),
        )
        .expect("symlink log.md");
        let chk_log = Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "check"])
            .output()
            .expect("chk sym log");
        assert_eq!(chk_log.status.code(), Some(2));
    }

    // 4. Tightened `[paths].exclude` after earlier sync + `strip_prefixes` exact-path discover priority.
    {
        let dir = init_git_repo();
        let root = dir.path();
        write_file(
            root,
            "kcli.toml",
            r#"
[project]
name = "post-sync-excl"
okf_bundle = "knowledge"

[paths]
strip_prefixes = ["app/"]

[history]
ticket_patterns = ['PSE-\d+']

[[docs]]
name = "spec"
glob = "docs/**/*.md"
"#,
        );
        write_file(root, "foo.rs", "pub fn root_foo() -> i32 { 1 }\n");
        write_file(root, "app/foo.rs", "pub fn app_foo() -> i32 { 2 }\n");
        write_file(
            root,
            "src/secret_vault.rs",
            "pub fn vault_secret_fn() -> i32 { 42 }\n",
        );
        write_file(
            root,
            "docs/secret_doc.md",
            "## Secret Heading\nVault text\n",
        );
        git(root, &["add", "."]);
        git_with_date(
            root,
            &["commit", "-m", "PSE-1 initial"],
            "2026-03-01T10:00:00Z",
        );

        // Second commit modifies secret_vault.rs AFTER our concept `generated_at`.
        write_file(
            root,
            "src/secret_vault.rs",
            "pub fn vault_secret_fn() -> i32 { 43 }\n",
        );
        git(root, &["add", "src/secret_vault.rs"]);
        git_with_date(
            root,
            &["commit", "-m", "PSE-2 update secret_vault"],
            "2026-03-05T10:00:00Z",
        );

        // Initial sync indexes everything before tightening `[paths].exclude`.
        let sync1 = Command::new(kcli_bin())
            .current_dir(root)
            .args(["sync"])
            .output()
            .expect("sync1");
        assert_eq!(sync1.status.code(), Some(0));

        // Now tighten `[paths].exclude` in `kcli.toml` WITHOUT re-syncing.
        write_file(
            root,
            "kcli.toml",
            r#"
[project]
name = "post-sync-excl"
okf_bundle = "knowledge"

[paths]
exclude = ["src/secret_vault.rs", "docs/secret_doc.md"]
strip_prefixes = ["app/"]

[history]
ticket_patterns = ['PSE-\d+']

[[docs]]
name = "spec"
glob = "docs/**/*.md"
"#,
        );

        // Concept mentions `vault_secret_fn` in body and has `foo.rs` for priority discover.
        write_file(
            root,
            "knowledge/features/prior.md",
            r#"---
type: Feature
title: Priority And Exclusions
status: stable
generated:
  by: kcli/1.0
  at: 2026-03-02T00:00:00Z
---
Calls `vault_secret_fn` and uses `foo.rs`.
"#,
        );
        let disc = Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "anchor", "features/prior", "--discover"])
            .output()
            .expect("discover priority");
        assert_eq!(disc.status.code(), Some(0));
        let prior_txt = fs::read_to_string(root.join("knowledge/features/prior.md")).unwrap();
        assert!(
            prior_txt.contains("code://foo.rs"),
            "exact path foo.rs must take priority over app/foo.rs:\n{prior_txt}"
        );
        assert!(
            !prior_txt.contains("secret_vault"),
            "newly excluded secret_vault.rs symbol must not be discovered:\n{prior_txt}"
        );

        // Layer 3 check must NOT leak newly excluded `vault_secret_fn`.
        let chk_prior = Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "check", "features/prior"])
            .output()
            .expect("check prior");
        assert_eq!(chk_prior.status.code(), Some(0));

        // `did you mean:` must NOT leak `secret_vault.rs` or `vault_secret_fn`,
        // and `doc://docs/secret_doc.md#secret-heading` must emit `MISSING-DOC`.
        write_file(
            root,
            "knowledge/features/miss.md",
            r#"---
type: Feature
title: Missing Suggestion
status: stable
sources:
  - id: badfile
    resource: code://src/secret_vault_typo.rs
    x-kcli-hash: "0000000000000000"
  - id: badsym
    resource: code://foo.rs#vault_secret_fx
    x-kcli-hash: "0000000000000000"
  - id: baddoc
    resource: doc://docs/secret_doc.md#secret-heading
    x-kcli-hash: "0000000000000000"
---
Missing checks [^badfile] [^badsym] [^baddoc].
"#,
        );
        let chk_miss = Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "check", "features/miss"])
            .output()
            .expect("check miss");
        assert_eq!(chk_miss.status.code(), Some(1));
        let miss_out = String::from_utf8_lossy(&chk_miss.stdout);
        assert!(
            !miss_out.contains("src/secret_vault.rs") && !miss_out.contains("vault_secret_fn"),
            "did-you-mean must not leak excluded path/symbol:\n{miss_out}"
        );
        assert!(
            miss_out.contains("MISSING-DOC"),
            "excluded doc:// must not resolve as present:\n{miss_out}"
        );
    }
}

#[test]
fn test_issue26_kb_write_non_tty_no_hang_stdin_and_metadata_preservation() {
    use std::time::{Duration, Instant};

    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "kb-stdin-meta-test"
okf_bundle = "knowledge"
"#,
    );
    write_file(root, "src/lib.rs", "pub fn seed() -> i32 { 1 }\n");
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "SEED-1: initial"]);

    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["sync"])
            .status()
            .expect("sync")
            .code(),
        Some(0)
    );

    // 1. Create concept & verify as human:alice.
    let create = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "features/meta",
            "--type",
            "Feature",
            "--title",
            "Metadata Preservation",
            "--tags",
            "one",
            "--body",
            "## Initial\nKeeps body.",
        ])
        .output()
        .expect("create");
    assert_eq!(create.status.code(), Some(0));

    let verify = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "verify", "features/meta", "--by", "human:alice"])
        .output()
        .expect("verify");
    assert_eq!(verify.status.code(), Some(0));

    let before_md = fs::read_to_string(root.join("knowledge/features/meta.md")).expect("read meta");
    let before_fm_end = before_md[4..].find("\n---").expect("closing fm") + 4;
    let before_yaml: YamlValue = serde_yaml_ng::from_str(&before_md[4..before_fm_end]).unwrap();
    let before_gen_at = before_yaml["generated"]["at"].as_str().unwrap().to_string();

    // Sleep >1s so an unintended timestamp overwrite at 1s RFC3339 precision would be observable.
    std::thread::sleep(Duration::from_millis(1100));

    // 2. Spawn metadata-only update with non-TTY stdin KEPT OPEN (must NOT block/hang).
    let mut meta_child = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "features/meta",
            "--status",
            "draft",
            "--tags",
            "one,two",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn metadata kb write");
    let _open_stdin = meta_child.stdin.take().expect("keep stdin pipe open");

    let deadline = Instant::now() + Duration::from_secs(5);
    let exit_status = loop {
        if let Some(st) = meta_child.try_wait().expect("try_wait") {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "kcli kb write hung waiting on open non-TTY stdin during metadata-only update"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    drop(_open_stdin);
    let out = meta_child.wait_with_output().expect("wait output");
    assert_eq!(
        exit_status.code(),
        Some(0),
        "metadata-only kb write failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let after_md = fs::read_to_string(root.join("knowledge/features/meta.md")).expect("read meta");
    let after_fm_end = after_md[4..].find("\n---").expect("closing fm") + 4;
    let after_yaml: YamlValue = serde_yaml_ng::from_str(&after_md[4..after_fm_end]).unwrap();
    let after_body = &after_md[after_fm_end + 5..];
    assert_eq!(after_body, "## Initial\nKeeps body.\n");
    assert_eq!(after_yaml["status"].as_str(), Some("draft"));
    assert_eq!(
        after_yaml["generated"]["at"].as_str(),
        Some(before_gen_at.as_str()),
        "metadata-only update must preserve existing generated.at"
    );

    let cfg = CompiledConfig::load_from_dir(root).expect("load cfg");
    let ro = Store::open_ro(&cfg.index_path()).expect("open ro");
    let tier: String = ro
        .conn()
        .query_row(
            "SELECT trust_tier FROM okf_concepts WHERE concept_id = 'features/meta'",
            [],
            |r| r.get(0),
        )
        .expect("trust_tier");
    assert_eq!(
        tier, "human_verified",
        "metadata-only update must preserve existing human_verified tier"
    );

    // 3. Explicit `--stdin` reads body and updates generated.at; `--body -something` parses cleanly.
    let mut stdin_child = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "features/meta",
            "--stdin",
            "--desc",
            "Stdin body",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn --stdin");
    stdin_child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"## Replaced\nFrom explicit stdin.")
        .unwrap();
    let stdin_out = stdin_child.wait_with_output().expect("wait --stdin");
    assert_eq!(
        stdin_out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&stdin_out.stderr)
    );
    let stdin_md = fs::read_to_string(root.join("knowledge/features/meta.md")).unwrap();
    let stdin_fm_end = stdin_md[4..].find("\n---").unwrap() + 4;
    let stdin_yaml: YamlValue = serde_yaml_ng::from_str(&stdin_md[4..stdin_fm_end]).unwrap();
    assert!(stdin_md.contains("## Replaced\nFrom explicit stdin."));
    assert_ne!(
        stdin_yaml["generated"]["at"].as_str(),
        Some(before_gen_at.as_str()),
        "body change via --stdin must refresh generated.at"
    );

    let hyphen_body = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "features/meta",
            "--body",
            "- bullet starts with hyphen",
        ])
        .output()
        .expect("hyphen body");
    assert_eq!(
        hyphen_body.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&hyphen_body.stderr)
    );
    let hb_md = fs::read_to_string(root.join("knowledge/features/meta.md")).unwrap();
    assert!(hb_md.contains("- bullet starts with hyphen"));
}

#[test]
fn test_issue26_tags_no_synonym_pollution_and_domain_term_title() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "alias-tags-isolation"
okf_bundle = "knowledge"
"#,
    );
    write_file(root, "src/batch.rs", "pub fn nightly_cleanup() {}\n");
    write_file(root, "src/gacha.rs", "pub fn roll_gacha() {}\n");
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "SYN-1: seed"]);

    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["sync"])
            .status()
            .expect("sync")
            .code(),
        Some(0)
    );

    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args([
                "kb",
                "write",
                "glossary/ceiling",
                "--type",
                "Domain Term",
                "--title",
                "天井",
                "--tags",
                "gacha,batch",
                "--aliases",
                "pity",
                "--body",
                "Gacha pity counter limit.",
            ])
            .status()
            .expect("write domain term")
            .code(),
        Some(0)
    );
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args([
                "kb",
                "write",
                "features/night-batch",
                "--type",
                "Feature",
                "--title",
                "Nightly Job",
                "--tags",
                "batch",
                "--aliases",
                "日次バッチ",
                "--body",
                "Runs `nightly_cleanup`.",
            ])
            .status()
            .expect("write feature")
            .code(),
        Some(0)
    );

    let cfg = CompiledConfig::load_from_dir(root).expect("load cfg");
    let ro = Store::open_ro(&cfg.index_path()).expect("open ro");
    let ceiling_aliases: BTreeSet<String> = ro
        .conn()
        .prepare("SELECT term_lower FROM alias_groups WHERE group_id = 'glossary/ceiling'")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .into_iter()
        .collect();
    assert_eq!(
        ceiling_aliases,
        BTreeSet::from(["pity".to_string(), "天井".to_string()])
    );

    let brief_out = Command::new(kcli_bin())
        .current_dir(root)
        .args(["brief", "天井", "--json"])
        .output()
        .expect("brief 天井");
    assert_eq!(brief_out.status.code(), Some(0));
    let brief_json: serde_json::Value =
        serde_json::from_slice(&brief_out.stdout).expect("valid brief json");
    let expanded: Vec<String> = brief_json["expanded_aliases"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(ToString::to_string))
        .collect();
    assert!(
        expanded.iter().any(|s| s == "pity"),
        "Domain Term title `天井` must expand to `pity`, got {:?}",
        expanded
    );
    assert!(
        !expanded
            .iter()
            .any(|s| s == "batch" || s == "gacha" || s == "日次バッチ"),
        "tags must not pollute alias_groups expansion, got {:?}",
        expanded
    );

    let brief_tag = Command::new(kcli_bin())
        .current_dir(root)
        .args(["brief", "batch", "--json"])
        .output()
        .expect("brief batch");
    assert_eq!(brief_tag.status.code(), Some(0));
    let tag_json: serde_json::Value =
        serde_json::from_slice(&brief_tag.stdout).expect("valid tag brief json");
    assert!(
        tag_json["okf_total_hits"].as_u64().unwrap_or(0) >= 2,
        "tag search must still hit OKF concepts via FTS5: {tag_json}"
    );
}

#[test]
fn test_issue26_unhashed_anchors_layer3_verify_baseline_and_doc_ref_downstream() {
    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "okf-unhashed-doc-ref"
okf_bundle = "knowledge"

[history]
ticket_patterns = ['ISS-\d+']
downstream_branch = "downstream"

[[schemas]]
driver = "ddl_only"
migrations_dir = "db/migrations"

[[docs]]
name = "spec"
glob = "docs/**/*.md"
"#,
    );
    write_file(
        root,
        "src/app.rs",
        "pub fn run_app() -> i32 { 1 }\npub fn helper_fn() -> i32 { 2 }\n",
    );
    write_file(
        root,
        "db/migrations/001.sql",
        "CREATE TABLE users (id INT PRIMARY KEY);\n",
    );
    write_file(
        root,
        "docs/spec.md",
        "## Ceiling Spec\nOriginal ceiling doc rules.\n",
    );
    git_with_date(root, &["add", "."], "2025-06-01T10:00:00Z");
    git_with_date(
        root,
        &["commit", "-m", "ISS-1: initial app, db, doc"],
        "2025-06-01T10:00:00Z",
    );

    // Downstream branch modifies `docs/spec.md` section `Ceiling Spec`.
    git(root, &["checkout", "-b", "downstream"]);
    write_file(
        root,
        "docs/spec.md",
        "## Ceiling Spec\nDownstream changed ceiling doc rules!\n",
    );
    git_with_date(root, &["add", "docs/spec.md"], "2025-06-02T10:00:00Z");
    git_with_date(
        root,
        &["commit", "-m", "ISS-2: modify doc downstream"],
        "2025-06-02T10:00:00Z",
    );
    git(root, &["checkout", "main"]);

    // Hand-written concept with unhashed internal code://, db://, and doc:// sources.
    write_file(
        root,
        "knowledge/features/unhashed.md",
        r#"---
type: Feature
title: Unhashed Spec Anchor
status: stable
sources:
  - id: c1
    resource: code://src/app.rs#run_app
  - id: d1
    resource: db://users
  - id: doc1
    resource: doc://docs/spec.md#ceiling-spec
---
Code[^c1], table[^d1], doc[^doc1].
"#,
    );

    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["sync", "--full"])
            .status()
            .expect("sync")
            .code(),
        Some(0)
    );

    let chk_unhashed = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check", "features/unhashed"])
        .output()
        .expect("check unhashed");
    assert_eq!(chk_unhashed.status.code(), Some(1));
    let unhashed_txt = String::from_utf8_lossy(&chk_unhashed.stdout);
    assert!(unhashed_txt.contains("UNHASHED-ANCHOR"));
    assert!(unhashed_txt.contains("c1"));
    assert!(unhashed_txt.contains("d1"));
    assert!(unhashed_txt.contains("doc1"));

    let brief_unhashed = Command::new(kcli_bin())
        .current_dir(root)
        .args(["brief", "Unhashed Spec Anchor", "--json"])
        .output()
        .expect("brief unhashed");
    assert_eq!(brief_unhashed.status.code(), Some(0));
    let brief_val: serde_json::Value = serde_json::from_slice(&brief_unhashed.stdout).unwrap();
    let badge = brief_val["okf_hits"][0]["freshness_badge"]
        .as_str()
        .unwrap_or("");
    assert!(
        badge.contains("UNHASHED") && !badge.starts_with("FRESH"),
        "expected UNHASHED badge in brief, got `{badge}`"
    );

    // Anchor hashes -> now matches main/HEAD, but downstream_branch altered `doc://docs/spec.md#ceiling-spec`.
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "anchor", "features/unhashed", "--refresh-hashes"])
            .status()
            .expect("refresh hashes")
            .code(),
        Some(0)
    );

    let chk_ds = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check", "features/unhashed"])
        .output()
        .expect("check downstream doc");
    assert_eq!(chk_ds.status.code(), Some(1));
    let ds_txt = String::from_utf8_lossy(&chk_ds.stdout);
    assert!(
        ds_txt.contains("UPSTREAM-CHANGED in downstream") && ds_txt.contains("doc1"),
        "expected doc:// UPSTREAM-CHANGED in downstream, got:\n{ds_txt}"
    );

    let chk_ref_ds = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check", "features/unhashed", "--ref", "downstream"])
        .output()
        .expect("check --ref downstream");
    assert_eq!(chk_ref_ds.status.code(), Some(1));
    let ref_ds_txt = String::from_utf8_lossy(&chk_ref_ds.stdout);
    assert!(
        ref_ds_txt.contains("[STALE]") && ref_ds_txt.contains("doc1"),
        "expected doc:// STALE under --ref downstream, got:\n{ref_ds_txt}"
    );

    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args([
                "kb",
                "check",
                "features/unhashed",
                "--ref",
                "HEAD",
                "--quiet-ok"
            ])
            .status()
            .expect("check --ref HEAD")
            .code(),
        Some(0)
    );

    // Layer 3 baseline = max(generated_at, verified_at): `kb verify` silences prior UNANCHORED.
    write_file(
        root,
        "knowledge/features/layer3.md",
        r#"---
type: Feature
title: Layer3 Baseline Check
status: stable
generated:
  by: kcli/1.0
  at: "2020-01-01T00:00:00Z"
---
Mentions `helper_fn` directly.
"#,
    );
    let chk_l3 = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "check", "features/layer3"])
        .output()
        .expect("check layer3");
    assert_eq!(chk_l3.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&chk_l3.stdout).contains("UNANCHORED"));

    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "verify", "features/layer3", "--by", "human:carol"])
            .status()
            .expect("kb verify layer3")
            .code(),
        Some(0)
    );
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "check", "features/layer3", "--quiet-ok"])
            .status()
            .expect("check after verify")
            .code(),
        Some(0),
        "kb verify must advance Layer 3 baseline to verified_at"
    );
}

#[test]
fn test_issue26_write_lock_required_and_kb_alias_appends_log() {
    use fs2::FileExt;
    use std::fs::OpenOptions;
    use std::time::{Duration, Instant};

    let dir = init_git_repo();
    let root = dir.path();

    write_file(
        root,
        "kcli.toml",
        r#"
[project]
name = "kb-lock-test"
okf_bundle = "knowledge"
"#,
    );
    write_file(root, "src/lib.rs", "pub fn ok() -> bool { true }\n");
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "LCK-1: seed"]);

    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["sync"])
            .status()
            .expect("sync")
            .code(),
        Some(0)
    );
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args([
                "kb",
                "write",
                "features/locked",
                "--type",
                "Feature",
                "--title",
                "Locked Feature",
                "--body",
                "Original locked body.",
            ])
            .status()
            .expect("write locked")
            .code(),
        Some(0)
    );

    let locked_path = root.join("knowledge/features/locked.md");
    let before_content = fs::read_to_string(&locked_path).expect("read locked");

    // Acquire exclusive flock on .git/kcli/sync.lock cleanly in test process.
    let cfg = CompiledConfig::load_from_dir(root).expect("load cfg");
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(cfg.lock_path())
        .expect("open lock file");
    lock_file.try_lock_exclusive().expect("hold sync lock");

    let t0 = Instant::now();
    let blocked_write = Command::new(kcli_bin())
        .current_dir(root)
        .args([
            "kb",
            "write",
            "features/locked",
            "--desc",
            "Should Not Mutate Disk",
        ])
        .output()
        .expect("run blocked kb write");
    let elapsed = t0.elapsed();
    assert_eq!(
        blocked_write.status.code(),
        Some(2),
        "kb write must fail with exit code 2 when lock times out; stderr={}",
        String::from_utf8_lossy(&blocked_write.stderr)
    );
    assert!(
        elapsed < Duration::from_millis(5500),
        "kb write must wait once (~3s), not double-wait (~6s); took {:?}",
        elapsed
    );
    assert_eq!(
        fs::read_to_string(&locked_path).expect("read after blocked write"),
        before_content,
        "file on disk must remain untouched when lock is held"
    );

    let blocked_alias = Command::new(kcli_bin())
        .current_dir(root)
        .args(["kb", "alias", "features/locked", "blocked_alias"])
        .output()
        .expect("run blocked kb alias");
    assert_eq!(blocked_alias.status.code(), Some(2));
    assert_eq!(
        fs::read_to_string(&locked_path).expect("read after blocked alias"),
        before_content
    );

    lock_file.unlock().expect("release lock");
    drop(lock_file);

    // After lock is released, kb alias succeeds AND appends to log.md.
    assert_eq!(
        Command::new(kcli_bin())
            .current_dir(root)
            .args(["kb", "alias", "features/locked", "real_alias"])
            .status()
            .expect("kb alias")
            .code(),
        Some(0)
    );
    let log_txt = fs::read_to_string(root.join("knowledge/log.md")).expect("read log.md");
    assert!(
        log_txt.contains("kb alias: added aliases [real_alias] on `features/locked`"),
        "expected kb alias entry in log.md:\n{log_txt}"
    );
}
