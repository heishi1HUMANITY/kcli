use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use globset::{Glob, GlobMatcher};
use regex::Regex;
use rusqlite::Connection;
use thiserror::Error;

use crate::code_intel::{
    compute_effective_diff_counts, count_effective_lines, effective_normalized_lines,
    git_cat_file_blob, is_source_code_for_diff, resolve_git_blob_cached, slice_lines,
    symbols_by_qname, BlobSymbol, CodeIntelError, ParsedBlob, SymbolKind,
};
use crate::config::{sanitize_repo_rel_path, CompiledConfig, ConfigError};
use crate::store::{insert_fts_row_on_conn, FtsEntry, Store, StoreError};

static REVERT_COMMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)This reverts commit ([0-9a-fA-F]{7,40})").expect("valid regex")
});
static TICKET_SHAPE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_]*-\d+$").expect("valid regex"));

#[derive(Debug, Error)]
pub enum GitIngestError {
    #[error("config error: {0}")]
    Config(#[from] ConfigError),

    #[error("store error: {0}")]
    Store(#[from] StoreError),

    #[error("code_intel error: {0}")]
    CodeIntel(#[from] CodeIntelError),

    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("git error: {0}")]
    Git(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitSyncStats {
    pub skipped: bool,
    pub total_refs: usize,
    pub new_commits: usize,
    pub unreachable_marked: usize,
    pub touched_tickets: usize,
}

#[derive(Debug, Clone)]
struct RawCommitMeta {
    commit_sha: String,
    author_date: String,
    subject: String,
    body: String,
    parents: Vec<String>,
}

#[derive(Debug, Clone)]
struct DiffFileEntry {
    change_type: String, // "A", "M", "D", "R", "T"
    old_path: Option<String>,
    new_path: String,
    is_sql_doc: bool,
    is_release_note: bool,
}

#[derive(Debug, Clone)]
struct SymbolDiffEntry {
    file_path: String,
    symbol_qname: String,
    symbol_name: String,
    change_kind: &'static str, // "add" | "mod" | "del" | "rename"
    added_lines: i64,
    deleted_lines: i64,
}

#[derive(Debug, Clone)]
struct PreparedCommit {
    meta: RawCommitMeta,
    patch_id: String,
    ticket_id: String,
    pr_number: Option<String>,
    commit_kind: String,
    files: Vec<DiffFileEntry>,
    symbols: Vec<SymbolDiffEntry>,
    overflow_funcs: i64,
}

#[derive(Debug, Clone)]
struct ExistingCommitRow {
    commit_sha: String,
    patch_id: String,
    ticket_id: String,
    subject: String,
    body: String,
    commit_kind: String,
    is_reachable: i64,
}

pub fn is_ready(_cfg: &CompiledConfig, _store: &Store) -> bool {
    true
}

fn normalize_author_date_utc(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return dt
            .with_timezone(&Utc)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
    }
    trimmed.to_string()
}

/// Enumerate all non-symbolic branches, remotes, and detached HEAD tip SHAs as a sorted ref map.
pub fn current_git_refs(repo_root: &Path) -> Result<BTreeMap<String, String>, GitIngestError> {
    let out = Command::new("git")
        .args(["-C", &repo_root.to_string_lossy()])
        .args([
            "for-each-ref",
            "--format=%(refname)%09%(objectname)%09%(symref)",
            "refs/heads",
            "refs/remotes",
        ])
        .output()
        .map_err(|e| GitIngestError::Git(format!("failed to execute git for-each-ref: {e}")))?;

    if !out.status.success() {
        return Err(GitIngestError::Git(format!(
            "git for-each-ref failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }

    let mut refs = BTreeMap::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split('\t');
        let ref_name = parts.next().unwrap_or("").trim();
        let tip_sha = parts.next().unwrap_or("").trim();
        let symref = parts.next().unwrap_or("").trim();
        if ref_name.is_empty()
            || tip_sha.is_empty()
            || !symref.is_empty()
            || ref_name.ends_with("/HEAD")
        {
            continue;
        }
        refs.insert(ref_name.to_string(), tip_sha.to_string());
    }

    // Include detached HEAD if HEAD is not currently a symbolic branch ref.
    let sym_head = Command::new("git")
        .args(["-C", &repo_root.to_string_lossy()])
        .args(["symbolic-ref", "-q", "HEAD"])
        .output()
        .map_err(|e| GitIngestError::Git(format!("failed to execute git symbolic-ref: {e}")))?;
    if !sym_head.status.success() {
        let rev_head = Command::new("git")
            .args(["-C", &repo_root.to_string_lossy()])
            .args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
            .output()
            .map_err(|e| {
                GitIngestError::Git(format!("failed to execute git rev-parse HEAD: {e}"))
            })?;
        if rev_head.status.success() {
            let sha = String::from_utf8_lossy(&rev_head.stdout).trim().to_string();
            if !sha.is_empty() {
                refs.insert("HEAD".to_string(), sha);
            }
        }
    }

    Ok(refs)
}

/// Synchronize Git commit history, AST symbol diffs, release notes, and ticket aggregates atomically.
pub fn sync_git_history(
    cfg: &CompiledConfig,
    store: &Store,
) -> Result<GitSyncStats, GitIngestError> {
    let current_refs = current_git_refs(&cfg.repo_root)?;
    let prev_refs = load_indexed_refs(store)?;

    if current_refs == prev_refs {
        return Ok(GitSyncStats {
            skipped: true,
            total_refs: current_refs.len(),
            new_commits: 0,
            unreachable_marked: 0,
            touched_tickets: 0,
        });
    }

    let mut stats = GitSyncStats {
        skipped: false,
        total_refs: current_refs.len(),
        new_commits: 0,
        unreachable_marked: 0,
        touched_tickets: 0,
    };

    if current_refs.is_empty() {
        let existing_rows = load_existing_commits(store)?;
        let mut touched_tickets = BTreeSet::new();
        for row in &existing_rows {
            if row.is_reachable != 0 {
                touched_tickets.insert(row.ticket_id.clone());
            }
        }
        let rt_ctx = ReleaseBranchContext::empty();
        let release_blob_cache: HashMap<(String, String), String> = HashMap::new();

        let tx = store.conn().unchecked_transaction()?;
        for row in &existing_rows {
            if row.is_reachable != 0 {
                tx.execute(
                    "UPDATE commits SET is_reachable = 0 WHERE commit_sha = ?1",
                    [&row.commit_sha],
                )?;
                stats.unreachable_marked += 1;
            }
        }
        for ticket_id in &touched_tickets {
            reaggregate_ticket_in_tx(&tx, cfg, ticket_id, &rt_ctx, &release_blob_cache)?;
        }
        replace_indexed_refs(&tx, &current_refs)?;
        tx.commit()?;

        stats.touched_tickets = touched_tickets.len();
        return Ok(stats);
    }

    let needs_recompute =
        detect_non_ancestor_or_deleted_ref(&cfg.repo_root, &prev_refs, &current_refs)?;
    let unique_tips: Vec<String> = current_refs
        .values()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let mut existing_rows = load_existing_commits(store)?;
    let existing_by_sha: HashMap<String, usize> = existing_rows
        .iter()
        .enumerate()
        .map(|(idx, r)| (r.commit_sha.clone(), idx))
        .collect();

    let mut touched_tickets: BTreeSet<String> = BTreeSet::new();
    let mut reachability_updates: Vec<(String, i64)> = Vec::new();
    let mut newly_reactivated: HashSet<String> = HashSet::new();
    let mut new_commit_shas: Vec<String> = Vec::new();

    if needs_recompute || prev_refs.is_empty() {
        let reachable_ordered = git_rev_list_stdin(&cfg.repo_root, &unique_tips, &[])?;
        let reachable_set: HashSet<&str> = reachable_ordered.iter().map(|s| s.as_str()).collect();

        if needs_recompute {
            for row in &mut existing_rows {
                let desired = if reachable_set.contains(row.commit_sha.as_str()) {
                    1i64
                } else {
                    0i64
                };
                if row.is_reachable != desired {
                    if row.is_reachable == 1 && desired == 0 {
                        stats.unreachable_marked += 1;
                    } else if row.is_reachable == 0 && desired == 1 {
                        newly_reactivated.insert(row.commit_sha.clone());
                    }
                    row.is_reachable = desired;
                    reachability_updates.push((row.commit_sha.clone(), desired));
                    touched_tickets.insert(row.ticket_id.clone());
                }
            }
        }

        for sha in reachable_ordered {
            if !existing_by_sha.contains_key(&sha) {
                new_commit_shas.push(sha);
            }
        }
    } else {
        let old_tips: Vec<String> = prev_refs
            .values()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let diff_shas = git_rev_list_stdin(&cfg.repo_root, &unique_tips, &old_tips)?;
        for sha in diff_shas {
            if let Some(&idx) = existing_by_sha.get(&sha) {
                if existing_rows[idx].is_reachable == 0 {
                    existing_rows[idx].is_reachable = 1;
                    newly_reactivated.insert(sha.clone());
                    reachability_updates.push((sha, 1));
                    touched_tickets.insert(existing_rows[idx].ticket_id.clone());
                }
            } else {
                new_commit_shas.push(sha);
            }
        }
    }

    // Check changed, newly added, or deleted/rewound release branches.
    let mut release_ctx = ReleaseBranchContext::build(cfg, &current_refs, &prev_refs)?;
    for sha in &release_ctx.newly_reached_release_commits {
        if let Some(&idx) = existing_by_sha.get(sha) {
            if existing_rows[idx].is_reachable == 1 {
                touched_tickets.insert(existing_rows[idx].ticket_id.clone());
            }
        }
    }
    if release_ctx.release_branches_dirty {
        let mut r_stmt = store
            .conn()
            .prepare("SELECT ticket_id FROM tickets WHERE release_targets != ''")?;
        let r_rows = r_stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        touched_tickets.extend(r_rows);
    }

    // Track reachable non-empty `(ticket_id, patch_id)` pairs per SPEC §6.1(4),
    // and track `commit_sha -> patch_id` for reverse-patch revert detection.
    let mut active_patch_ids: HashMap<(String, String), String> = HashMap::new();
    let mut commit_patch_ids: HashMap<String, String> = HashMap::new();
    for row in &existing_rows {
        if !row.patch_id.is_empty() {
            commit_patch_ids.insert(row.commit_sha.clone(), row.patch_id.clone());
        }
        if row.is_reachable == 1
            && !newly_reactivated.contains(&row.commit_sha)
            && !row.patch_id.is_empty()
            && row.commit_kind != "reapply"
        {
            active_patch_ids
                .entry((row.ticket_id.clone(), row.patch_id.clone()))
                .or_insert_with(|| row.commit_sha.clone());
        }
    }

    // Reconcile commit_kind for re-activated commits and promote remaining cherry-picks if originals disappeared.
    let mut kind_promotions: Vec<(String, String)> = Vec::new();
    if !newly_reactivated.is_empty() {
        for row in &mut existing_rows {
            if !newly_reactivated.contains(&row.commit_sha) || row.patch_id.is_empty() {
                continue;
            }
            let key = (row.ticket_id.clone(), row.patch_id.clone());
            match active_patch_ids.entry(key) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    if row.commit_kind == "reapply" {
                        let promoted = infer_base_commit_kind(cfg, store, row)?;
                        row.commit_kind = promoted.clone();
                        kind_promotions.push((row.commit_sha.clone(), promoted));
                        touched_tickets.insert(row.ticket_id.clone());
                    }
                    e.insert(row.commit_sha.clone());
                }
                std::collections::hash_map::Entry::Occupied(_) => {
                    if row.commit_kind != "reapply" {
                        row.commit_kind = "reapply".to_string();
                        kind_promotions.push((row.commit_sha.clone(), "reapply".to_string()));
                        touched_tickets.insert(row.ticket_id.clone());
                    }
                }
            }
        }
    }
    if needs_recompute {
        for row in &mut existing_rows {
            if row.is_reachable == 1 && row.commit_kind == "reapply" && !row.patch_id.is_empty() {
                let key = (row.ticket_id.clone(), row.patch_id.clone());
                if let std::collections::hash_map::Entry::Vacant(e) = active_patch_ids.entry(key) {
                    let promoted_kind = infer_base_commit_kind(cfg, store, row)?;
                    e.insert(row.commit_sha.clone());
                    row.commit_kind = promoted_kind.clone();
                    kind_promotions.push((row.commit_sha.clone(), promoted_kind));
                    touched_tickets.insert(row.ticket_id.clone());
                }
            }
        }
    }

    // Fetch raw commit metadata, compute AST diffs outside TX (since blob caching uses its own TX).
    let raw_metas = fetch_commit_metadata_batch(&cfg.repo_root, &new_commit_shas)?;
    let mut prepared_commits = Vec::with_capacity(raw_metas.len());

    for meta in raw_metas {
        let prepared = prepare_single_commit(
            cfg,
            store,
            meta,
            &mut active_patch_ids,
            &mut commit_patch_ids,
        )?;
        touched_tickets.insert(prepared.ticket_id.clone());
        prepared_commits.push(prepared);
    }

    stats.new_commits = prepared_commits.len();

    // Pre-load release branch membership and all release note blob texts OUTSIDE the SQLite transaction
    // so the commit + ticket + fts_all + indexed_refs write transaction succeeds or rolls back as one unit.
    release_ctx.ensure_loaded(&cfg.repo_root)?;
    let release_blob_cache = preload_release_note_blobs(
        cfg,
        store,
        &touched_tickets,
        &prepared_commits,
        &newly_reactivated,
    )?;

    {
        let tx = store.conn().unchecked_transaction()?;

        for (sha, is_reach) in &reachability_updates {
            tx.execute(
                "UPDATE commits SET is_reachable = ?1 WHERE commit_sha = ?2",
                rusqlite::params![is_reach, sha],
            )?;
        }

        for (sha, new_kind) in &kind_promotions {
            tx.execute(
                "UPDATE commits SET commit_kind = ?1 WHERE commit_sha = ?2",
                rusqlite::params![new_kind, sha],
            )?;
        }

        for pc in &prepared_commits {
            tx.execute(
                "INSERT INTO commits
                 (commit_sha, patch_id, ticket_id, author_date, subject, body, pr_number, commit_kind, is_reachable, changed_files, overflow_funcs)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9, ?10)
                 ON CONFLICT(commit_sha) DO UPDATE SET
                     patch_id = excluded.patch_id,
                     ticket_id = excluded.ticket_id,
                     author_date = excluded.author_date,
                     subject = excluded.subject,
                     body = excluded.body,
                     pr_number = excluded.pr_number,
                     commit_kind = excluded.commit_kind,
                     is_reachable = 1,
                     changed_files = excluded.changed_files,
                     overflow_funcs = excluded.overflow_funcs",
                rusqlite::params![
                    pc.meta.commit_sha,
                    pc.patch_id,
                    pc.ticket_id,
                    pc.meta.author_date,
                    pc.meta.subject,
                    pc.meta.body,
                    pc.pr_number,
                    pc.commit_kind,
                    pc.files.len() as i64,
                    pc.overflow_funcs,
                ],
            )?;

            tx.execute(
                "DELETE FROM commit_files WHERE commit_sha = ?1",
                [&pc.meta.commit_sha],
            )?;
            for f in &pc.files {
                tx.execute(
                    "INSERT INTO commit_files (commit_sha, file_path, change_type, is_sql_doc)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(commit_sha, file_path) DO UPDATE SET
                         change_type = excluded.change_type,
                         is_sql_doc = excluded.is_sql_doc",
                    rusqlite::params![
                        pc.meta.commit_sha,
                        f.new_path,
                        f.change_type,
                        if f.is_sql_doc { 1i64 } else { 0i64 },
                    ],
                )?;
            }

            tx.execute(
                "DELETE FROM commit_symbols WHERE commit_sha = ?1",
                [&pc.meta.commit_sha],
            )?;
            for sym in &pc.symbols {
                tx.execute(
                    "INSERT INTO commit_symbols
                     (commit_sha, file_path, symbol_qname, symbol_name, change_kind, added_lines, deleted_lines)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![
                        pc.meta.commit_sha,
                        sym.file_path,
                        sym.symbol_qname,
                        sym.symbol_name,
                        sym.change_kind,
                        sym.added_lines,
                        sym.deleted_lines,
                    ],
                )?;
            }
        }

        for ticket_id in &touched_tickets {
            reaggregate_ticket_in_tx(&tx, cfg, ticket_id, &release_ctx, &release_blob_cache)?;
        }

        replace_indexed_refs(&tx, &current_refs)?;
        tx.commit()?;
    }

    stats.touched_tickets = touched_tickets.len();
    Ok(stats)
}

fn preload_release_note_blobs(
    cfg: &CompiledConfig,
    store: &Store,
    touched_tickets: &BTreeSet<String>,
    prepared_commits: &[PreparedCommit],
    newly_reactivated: &HashSet<String>,
) -> Result<HashMap<(String, String), String>, GitIngestError> {
    let mut cache = HashMap::new();
    if cfg.release_notes_set.is_none() || touched_tickets.is_empty() {
        return Ok(cache);
    }

    let mut candidate_files: Vec<(String, String)> = Vec::new();

    for pc in prepared_commits {
        if touched_tickets.contains(&pc.ticket_id) {
            for f in &pc.files {
                if f.is_release_note && f.change_type != "D" && !cfg.is_excluded(&f.new_path) {
                    candidate_files.push((pc.meta.commit_sha.clone(), f.new_path.clone()));
                }
            }
        }
    }

    let mut stmt = store.conn().prepare(
        "SELECT cf.commit_sha, cf.file_path, cf.change_type, c.is_reachable
         FROM commit_files cf
         JOIN commits c ON c.commit_sha = cf.commit_sha
         WHERE c.ticket_id = ?1",
    )?;
    for ticket_id in touched_tickets {
        let rows = stmt
            .query_map([ticket_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (sha, fpath, change_type, is_reach) in rows {
            if (is_reach == 1 || newly_reactivated.contains(&sha))
                && change_type != "D"
                && !cfg.is_excluded(&fpath)
                && cfg
                    .release_notes_set
                    .as_ref()
                    .map(|s| s.is_match(&fpath))
                    .unwrap_or(false)
            {
                candidate_files.push((sha, fpath));
            }
        }
    }

    for (sha, fpath) in candidate_files {
        let key = (sha.clone(), fpath.clone());
        if cache.contains_key(&key) {
            continue;
        }
        if let Ok(bytes) = git_cat_file_blob(&cfg.repo_root, &format!("{sha}:{fpath}")) {
            cache.insert(key, String::from_utf8_lossy(&bytes).into_owned());
        }
    }

    Ok(cache)
}

fn load_indexed_refs(store: &Store) -> Result<BTreeMap<String, String>, GitIngestError> {
    let mut stmt = store
        .conn()
        .prepare("SELECT ref_name, tip_sha FROM indexed_refs")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut map = BTreeMap::new();
    for row in rows {
        let (k, v) = row?;
        map.insert(k, v);
    }
    Ok(map)
}

fn replace_indexed_refs(
    conn: &Connection,
    refs: &BTreeMap<String, String>,
) -> Result<(), rusqlite::Error> {
    conn.execute("DELETE FROM indexed_refs", [])?;
    let mut stmt = conn.prepare("INSERT INTO indexed_refs (ref_name, tip_sha) VALUES (?1, ?2)")?;
    for (ref_name, tip_sha) in refs {
        stmt.execute([ref_name, tip_sha])?;
    }
    Ok(())
}

fn load_existing_commits(store: &Store) -> Result<Vec<ExistingCommitRow>, GitIngestError> {
    let mut stmt = store.conn().prepare(
        "SELECT commit_sha, patch_id, ticket_id, subject, body, commit_kind, is_reachable
         FROM commits",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(ExistingCommitRow {
                commit_sha: r.get(0)?,
                patch_id: r.get(1)?,
                ticket_id: r.get(2)?,
                subject: r.get(3)?,
                body: r.get(4)?,
                commit_kind: r.get(5)?,
                is_reachable: r.get(6)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn detect_non_ancestor_or_deleted_ref(
    repo_root: &Path,
    prev_refs: &BTreeMap<String, String>,
    current_refs: &BTreeMap<String, String>,
) -> Result<bool, GitIngestError> {
    if prev_refs.is_empty() {
        return Ok(false);
    }
    for (ref_name, old_sha) in prev_refs {
        match current_refs.get(ref_name) {
            None => return Ok(true),
            Some(new_sha) => {
                if new_sha == old_sha {
                    continue;
                }
                let out = Command::new("git")
                    .args(["-C", &repo_root.to_string_lossy()])
                    .args(["merge-base", "--is-ancestor", old_sha, new_sha])
                    .output()
                    .map_err(|e| {
                        GitIngestError::Git(format!("failed to invoke git merge-base: {e}"))
                    })?;
                if !out.status.success() {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn git_rev_list_stdin(
    repo_root: &Path,
    include_tips: &[String],
    exclude_tips: &[String],
) -> Result<Vec<String>, GitIngestError> {
    if include_tips.is_empty() {
        return Ok(Vec::new());
    }
    let mut child = Command::new("git")
        .args(["-C", &repo_root.to_string_lossy()])
        .args(["rev-list", "--reverse", "--topo-order", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| GitIngestError::Git(format!("failed to spawn git rev-list: {e}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        for sha in include_tips {
            writeln!(stdin, "{sha}")
                .map_err(|e| GitIngestError::Git(format!("stdin write error: {e}")))?;
        }
        for old_sha in exclude_tips {
            writeln!(stdin, "^{old_sha}")
                .map_err(|e| GitIngestError::Git(format!("stdin write error: {e}")))?;
        }
    }

    let out = child
        .wait_with_output()
        .map_err(|e| GitIngestError::Git(format!("failed waiting for git rev-list: {e}")))?;
    if !out.status.success() {
        return Err(GitIngestError::Git(format!(
            "git rev-list failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }

    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect())
}

fn fetch_commit_metadata_batch(
    repo_root: &Path,
    commit_shas: &[String],
) -> Result<Vec<RawCommitMeta>, GitIngestError> {
    if commit_shas.is_empty() {
        return Ok(Vec::new());
    }
    let mut results = Vec::with_capacity(commit_shas.len());
    for chunk in commit_shas.chunks(250) {
        let mut child = Command::new("git")
            .args(["-C", &repo_root.to_string_lossy()])
            .args([
                "log",
                "--no-walk=unsorted",
                "--stdin",
                "--format=%x1e%H%x00%aI%x00%s%x00%b%x00%P",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| GitIngestError::Git(format!("failed to spawn git log: {e}")))?;

        if let Some(mut stdin) = child.stdin.take() {
            for sha in chunk {
                writeln!(stdin, "{sha}")
                    .map_err(|e| GitIngestError::Git(format!("stdin write error: {e}")))?;
            }
        }

        let out = child
            .wait_with_output()
            .map_err(|e| GitIngestError::Git(format!("failed waiting for git log: {e}")))?;
        if !out.status.success() {
            return Err(GitIngestError::Git(format!(
                "git log --no-walk failed: {}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }

        let raw_text = String::from_utf8_lossy(&out.stdout);
        for rec in raw_text.split('\x1e') {
            if rec.trim().is_empty() {
                continue;
            }
            let mut parts = rec.splitn(5, '\0');
            let Some(sha) = parts.next() else { continue };
            let Some(author_date_raw) = parts.next() else {
                continue;
            };
            let Some(subject) = parts.next() else {
                continue;
            };
            let Some(body) = parts.next() else { continue };
            let parents_raw = parts.next().unwrap_or("");

            let parents = parents_raw
                .split_whitespace()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();

            results.push(RawCommitMeta {
                commit_sha: sha.trim().to_string(),
                author_date: normalize_author_date_utc(author_date_raw),
                subject: subject.trim_end_matches(['\r', '\n']).to_string(),
                body: body.trim_matches(['\r', '\n']).to_string(),
                parents,
            });
        }
    }
    Ok(results)
}

fn prepare_single_commit(
    cfg: &CompiledConfig,
    store: &Store,
    meta: RawCommitMeta,
    active_patch_ids: &mut HashMap<(String, String), String>,
    commit_patch_ids: &mut HashMap<String, String>,
) -> Result<PreparedCommit, GitIngestError> {
    let files = collect_commit_diff_files(cfg, &meta.commit_sha, meta.parents.len())?;
    let patch_id = compute_commit_patch_id(&cfg.repo_root, &meta.commit_sha, &files, None)?;

    let pr_number = extract_pr_number(cfg, &meta.subject, &meta.body);
    let ticket_id = extract_ticket_id(cfg, &meta.subject, &meta.body, &pr_number, &meta.commit_sha);

    let patch_key = (ticket_id.clone(), patch_id.clone());
    let is_reapply = !patch_id.is_empty() && active_patch_ids.contains_key(&patch_key);

    let is_reverse_of_parent = if !is_reapply
        && !files.is_empty()
        && !is_revert_commit(&meta.subject, &meta.body)
        && meta.parents.len() == 1
    {
        if let Some(parent_pid) = commit_patch_ids.get(&meta.parents[0]) {
            if !parent_pid.is_empty() {
                let rev_pid = compute_commit_patch_id(
                    &cfg.repo_root,
                    &meta.commit_sha,
                    &files,
                    Some(&meta.parents[0]),
                )?;
                !rev_pid.is_empty() && &rev_pid == parent_pid
            } else {
                false
            }
        } else {
            false
        }
    } else {
        false
    };

    let commit_kind = if is_reapply {
        "reapply".to_string()
    } else if is_revert_commit(&meta.subject, &meta.body) || is_reverse_of_parent {
        "revert".to_string()
    } else if !files.is_empty()
        && files
            .iter()
            .all(|f| cfg.is_doc_only(&f.new_path) || f.is_sql_doc)
    {
        "doc_only".to_string()
    } else {
        "code".to_string()
    };

    if !patch_id.is_empty() {
        commit_patch_ids.insert(meta.commit_sha.clone(), patch_id.clone());
        if !is_reapply {
            active_patch_ids.insert(patch_key, meta.commit_sha.clone());
        }
    }

    // Extract symbol diffs for single-parent and root commits (skip clean multi-parent merge commits).
    let mut symbol_diffs = Vec::new();
    if meta.parents.len() <= 1 {
        let parent_rev = meta.parents.first().map(|s| s.as_str());
        for f in &files {
            if !is_source_code_for_diff(cfg, &f.new_path)
                && !f
                    .old_path
                    .as_deref()
                    .map(|p| is_source_code_for_diff(cfg, p))
                    .unwrap_or(false)
            {
                continue;
            }
            let mut file_syms = diff_file_symbols(cfg, store, &meta.commit_sha, parent_rev, f)?;
            symbol_diffs.append(&mut file_syms);
        }
    }

    let mut deduped: BTreeMap<(String, String), SymbolDiffEntry> = BTreeMap::new();
    for entry in symbol_diffs {
        let key = (entry.file_path.clone(), entry.symbol_qname.clone());
        deduped
            .entry(key)
            .and_modify(|existing| {
                existing.added_lines += entry.added_lines;
                existing.deleted_lines += entry.deleted_lines;
            })
            .or_insert(entry);
    }

    let mut symbols: Vec<SymbolDiffEntry> = deduped.into_values().collect();
    symbols.sort_by(|a, b| {
        let loc_a = a.added_lines + a.deleted_lines;
        let loc_b = b.added_lines + b.deleted_lines;
        loc_b
            .cmp(&loc_a)
            .then_with(|| a.file_path.cmp(&b.file_path))
            .then_with(|| a.symbol_qname.cmp(&b.symbol_qname))
    });

    let cap = cfg.raw.limits.max_commit_functions_tracked;
    let overflow_funcs = if symbols.len() > cap {
        let overflow = (symbols.len() - cap) as i64;
        symbols.truncate(cap);
        overflow
    } else {
        0
    };

    Ok(PreparedCommit {
        meta,
        patch_id,
        ticket_id,
        pr_number,
        commit_kind,
        files,
        symbols,
        overflow_funcs,
    })
}

fn compute_commit_patch_id(
    repo_root: &Path,
    commit_sha: &str,
    files: &[DiffFileEntry],
    reverse_to_parent: Option<&str>,
) -> Result<String, GitIngestError> {
    if files.is_empty() {
        return Ok(String::new());
    }

    let mut pathspecs: BTreeSet<String> = BTreeSet::new();
    for f in files {
        pathspecs.insert(f.new_path.clone());
        if let Some(ref old_p) = f.old_path {
            pathspecs.insert(old_p.clone());
        }
    }
    let ordered_paths: Vec<String> = pathspecs.into_iter().collect();

    let mut combined_diff = Vec::new();
    for chunk in ordered_paths.chunks(300) {
        let mut cmd = Command::new("git");
        cmd.args(["-C", &repo_root.to_string_lossy(), "--literal-pathspecs"]);
        if let Some(parent_sha) = reverse_to_parent {
            cmd.args(["diff", "-p", commit_sha, parent_sha]);
        } else {
            cmd.args(["diff-tree", "--no-commit-id", "-p", "--root", commit_sha]);
        }
        cmd.arg("--");
        for p in chunk {
            cmd.arg(p);
        }
        let diff_out = cmd
            .output()
            .map_err(|e| GitIngestError::Git(format!("failed to invoke git diff-tree -p: {e}")))?;
        if !diff_out.status.success() {
            return Err(GitIngestError::Git(format!(
                "git diff -p {commit_sha} failed: {}",
                String::from_utf8_lossy(&diff_out.stderr)
            )));
        }
        combined_diff.extend_from_slice(&diff_out.stdout);
    }

    if combined_diff.is_empty() {
        return Ok(String::new());
    }

    let mut patch_child = Command::new("git")
        .args(["-C", &repo_root.to_string_lossy()])
        .args(["patch-id", "--stable"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| GitIngestError::Git(format!("failed to spawn git patch-id: {e}")))?;

    if let Some(mut stdin) = patch_child.stdin.take() {
        stdin
            .write_all(&combined_diff)
            .map_err(|e| GitIngestError::Git(format!("failed writing to git patch-id: {e}")))?;
    }

    let patch_out = patch_child
        .wait_with_output()
        .map_err(|e| GitIngestError::Git(format!("failed waiting for git patch-id: {e}")))?;
    if !patch_out.status.success() {
        return Err(GitIngestError::Git(format!(
            "git patch-id failed: {}",
            String::from_utf8_lossy(&patch_out.stderr)
        )));
    }

    let line = String::from_utf8_lossy(&patch_out.stdout);
    Ok(line
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim()
        .to_string())
}

fn is_regular_file_mode(mode: &str) -> bool {
    matches!(mode.trim(), "100644" | "100755")
}

fn collect_commit_diff_files(
    cfg: &CompiledConfig,
    commit_sha: &str,
    parent_count: usize,
) -> Result<Vec<DiffFileEntry>, GitIngestError> {
    let mut cmd = Command::new("git");
    cmd.args(["-C", &cfg.repo_root.to_string_lossy()]);
    if parent_count > 1 {
        cmd.args([
            "diff-tree",
            "--no-commit-id",
            "-r",
            "--first-parent",
            "-M",
            "--raw",
            "-z",
            commit_sha,
        ]);
    } else {
        cmd.args([
            "diff-tree",
            "--no-commit-id",
            "-r",
            "--root",
            "-M",
            "--raw",
            "-z",
            commit_sha,
        ]);
    }

    let out = cmd
        .output()
        .map_err(|e| GitIngestError::Git(format!("failed to run git diff-tree --raw: {e}")))?;
    if !out.status.success() {
        return Err(GitIngestError::Git(format!(
            "git diff-tree --raw {commit_sha} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }

    let tokens: Vec<String> = out
        .stdout
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();

    let mut entries = Vec::new();
    let mut seen_paths = HashSet::new();
    let mut i = 0usize;

    while i < tokens.len() {
        let header = &tokens[i];
        i += 1;
        let parts: Vec<&str> = header.trim_start_matches(':').split_whitespace().collect();
        if parts.len() < 5 {
            continue;
        }
        let old_mode = parts[0];
        let new_mode = parts[1];
        let status_raw = parts[4];
        let kind_char = status_raw.chars().next().unwrap_or('M');
        let old_reg = is_regular_file_mode(old_mode);
        let new_reg = is_regular_file_mode(new_mode);

        match kind_char {
            'R' | 'C' => {
                if i + 1 >= tokens.len() {
                    break;
                }
                let raw_old = &tokens[i];
                let raw_new = &tokens[i + 1];
                i += 2;

                if !old_reg && !new_reg {
                    continue;
                }
                let old_san = sanitize_repo_rel_path(raw_old);
                let new_san = sanitize_repo_rel_path(raw_new);
                let old_norm = old_san.unwrap_or_default();
                let new_norm = new_san.unwrap_or_default();

                let old_usable = old_reg && !old_norm.is_empty() && !cfg.is_excluded(&old_norm);
                let new_usable = new_reg && !new_norm.is_empty() && !cfg.is_excluded(&new_norm);
                if !old_usable && !new_usable {
                    continue;
                }

                if kind_char == 'R' {
                    if !old_usable && new_usable {
                        push_diff_entry(cfg, &mut entries, &mut seen_paths, "A", None, new_norm);
                    } else if old_usable && !new_usable {
                        push_diff_entry(
                            cfg,
                            &mut entries,
                            &mut seen_paths,
                            "D",
                            Some(old_norm.clone()),
                            old_norm,
                        );
                    } else {
                        push_diff_entry(
                            cfg,
                            &mut entries,
                            &mut seen_paths,
                            "R",
                            Some(old_norm),
                            new_norm,
                        );
                    }
                } else if new_usable {
                    let old_opt = if old_usable { Some(old_norm) } else { None };
                    push_diff_entry(cfg, &mut entries, &mut seen_paths, "A", old_opt, new_norm);
                }
            }
            _ => {
                if i >= tokens.len() {
                    break;
                }
                let raw_path = &tokens[i];
                i += 1;

                // Skip pure gitlink (`160000`) / symlink (`120000`) entries.
                if !old_reg && !new_reg {
                    continue;
                }
                let Some(path_norm) = sanitize_repo_rel_path(raw_path) else {
                    continue;
                };
                if path_norm.is_empty() || cfg.is_excluded(&path_norm) {
                    continue;
                }

                let effective_type = if !old_reg && new_reg {
                    "A"
                } else if old_reg && !new_reg {
                    "D"
                } else {
                    match kind_char {
                        'A' => "A",
                        'D' => "D",
                        'T' => "T",
                        _ => "M",
                    }
                };
                let old_opt = if effective_type == "A" {
                    None
                } else {
                    Some(path_norm.clone())
                };
                push_diff_entry(
                    cfg,
                    &mut entries,
                    &mut seen_paths,
                    effective_type,
                    old_opt,
                    path_norm,
                );
            }
        }
    }

    Ok(entries)
}

fn push_diff_entry(
    cfg: &CompiledConfig,
    entries: &mut Vec<DiffFileEntry>,
    seen: &mut HashSet<String>,
    change_type: &str,
    old_path: Option<String>,
    new_path: String,
) {
    if new_path.is_empty() || !seen.insert(new_path.clone()) {
        return;
    }
    let is_release_note = cfg
        .release_notes_set
        .as_ref()
        .map(|s| s.is_match(&new_path))
        .unwrap_or(false);
    let lower = new_path.to_ascii_lowercase();
    let is_sql_doc = lower.ends_with(".sql") && (is_release_note || cfg.is_doc_only(&new_path));

    entries.push(DiffFileEntry {
        change_type: change_type.to_string(),
        old_path,
        new_path,
        is_sql_doc,
        is_release_note,
    });
}

fn diff_file_symbols(
    cfg: &CompiledConfig,
    store: &Store,
    commit_sha: &str,
    parent_rev: Option<&str>,
    file: &DiffFileEntry,
) -> Result<Vec<SymbolDiffEntry>, GitIngestError> {
    let old_parsed = match (parent_rev, &file.old_path) {
        (Some(prev), Some(old_p)) if is_source_code_for_diff(cfg, old_p) => {
            resolve_git_blob_cached(cfg, store, old_p, prev)?
        }
        _ => None,
    };
    let new_parsed = if file.change_type != "D" && is_source_code_for_diff(cfg, &file.new_path) {
        resolve_git_blob_cached(cfg, store, &file.new_path, commit_sha)?
    } else {
        None
    };

    let is_file_rename = file.change_type == "R";
    if !is_file_rename {
        if let (Some(old_p), Some(new_p)) = (&old_parsed, &new_parsed) {
            if old_p.blob_sha == new_p.blob_sha {
                return Ok(Vec::new());
            }
        }
    }

    let old_map = old_parsed
        .as_ref()
        .map(symbols_by_qname)
        .unwrap_or_default();
    let new_map = new_parsed
        .as_ref()
        .map(symbols_by_qname)
        .unwrap_or_default();

    let mut lazy_old_text: Option<String> = None;
    let mut lazy_new_text: Option<String> = None;

    let old_text_loader = |cache: &mut Option<String>| -> Result<String, GitIngestError> {
        if let Some(txt) = cache.as_ref() {
            return Ok(txt.clone());
        }
        if let Some(p) = &old_parsed {
            let bytes = git_cat_file_blob(&cfg.repo_root, &p.blob_sha)?;
            let txt = String::from_utf8_lossy(&bytes).into_owned();
            *cache = Some(txt.clone());
            Ok(txt)
        } else {
            Ok(String::new())
        }
    };
    let new_text_loader = |cache: &mut Option<String>| -> Result<String, GitIngestError> {
        if let Some(txt) = cache.as_ref() {
            return Ok(txt.clone());
        }
        if let Some(p) = &new_parsed {
            let bytes = git_cat_file_blob(&cfg.repo_root, &p.blob_sha)?;
            let txt = String::from_utf8_lossy(&bytes).into_owned();
            *cache = Some(txt.clone());
            Ok(txt)
        } else {
            Ok(String::new())
        }
    };

    let mut results = Vec::new();
    let mut pure_added: Vec<&BlobSymbol> = Vec::new();
    let mut pure_deleted: Vec<&BlobSymbol> = Vec::new();

    for (qname, new_sym) in &new_map {
        if let Some(old_sym) = old_map.get(qname) {
            if !eligible_symbol_for_diff(old_sym, old_parsed.as_ref())
                && !eligible_symbol_for_diff(new_sym, new_parsed.as_ref())
            {
                continue;
            }
            if old_sym.norm_ast_hash == new_sym.norm_ast_hash {
                if is_file_rename && new_sym.kind == SymbolKind::Callable {
                    results.push(SymbolDiffEntry {
                        file_path: file.new_path.clone(),
                        symbol_qname: new_sym.symbol_qname.clone(),
                        symbol_name: new_sym.symbol_name.clone(),
                        change_kind: "rename",
                        added_lines: 0,
                        deleted_lines: 0,
                    });
                }
                continue;
            }

            let old_txt = old_text_loader(&mut lazy_old_text)?;
            let new_txt = new_text_loader(&mut lazy_new_text)?;
            let old_slice = symbol_non_callable_slice(&old_txt, old_sym, old_parsed.as_ref());
            let new_slice = symbol_non_callable_slice(&new_txt, new_sym, new_parsed.as_ref());
            let (added, deleted) = compute_effective_diff_counts(&old_slice, &new_slice);
            if added == 0 && deleted == 0 {
                continue;
            }
            results.push(SymbolDiffEntry {
                file_path: file.new_path.clone(),
                symbol_qname: new_sym.symbol_qname.clone(),
                symbol_name: new_sym.symbol_name.clone(),
                change_kind: "mod",
                added_lines: added,
                deleted_lines: deleted,
            });
        } else if eligible_symbol_for_diff(new_sym, new_parsed.as_ref()) {
            pure_added.push(new_sym);
        }
    }

    for (qname, old_sym) in &old_map {
        if !new_map.contains_key(qname) && eligible_symbol_for_diff(old_sym, old_parsed.as_ref()) {
            pure_deleted.push(old_sym);
        }
    }

    // Match deleted and added symbols sharing identical non-trivial `norm_ast_hash`
    // or identical effective body lines after the signature line (>= 2 lines) as renames.
    let mut old_body_cache: Vec<Option<Vec<String>>> = vec![None; pure_deleted.len()];
    let mut matched_del_idx: HashSet<usize> = HashSet::new();
    for new_sym in pure_added {
        let mut renamed_match = None;
        let mut new_body_opt: Option<Vec<String>> = None;

        for (del_idx, old_sym) in pure_deleted.iter().enumerate() {
            if matched_del_idx.contains(&del_idx) || old_sym.kind != new_sym.kind {
                continue;
            }
            if old_sym.norm_ast_hash == new_sym.norm_ast_hash {
                renamed_match = Some(del_idx);
                break;
            }
            if new_body_opt.is_none() {
                let new_txt = new_text_loader(&mut lazy_new_text)?;
                let body_slice = slice_lines(&new_txt, new_sym.start_line + 1, new_sym.end_line);
                new_body_opt = Some(effective_normalized_lines(&body_slice));
            }
            if let Some(new_body) = new_body_opt.as_ref() {
                if new_body.len() >= 2 {
                    if old_body_cache[del_idx].is_none() {
                        let old_txt = old_text_loader(&mut lazy_old_text)?;
                        let body_slice =
                            slice_lines(&old_txt, old_sym.start_line + 1, old_sym.end_line);
                        old_body_cache[del_idx] = Some(effective_normalized_lines(&body_slice));
                    }
                    if old_body_cache[del_idx].as_ref() == Some(new_body) {
                        renamed_match = Some(del_idx);
                        break;
                    }
                }
            }
        }
        if let Some(del_idx) = renamed_match {
            matched_del_idx.insert(del_idx);
            results.push(SymbolDiffEntry {
                file_path: file.new_path.clone(),
                symbol_qname: new_sym.symbol_qname.clone(),
                symbol_name: new_sym.symbol_name.clone(),
                change_kind: "rename",
                added_lines: 0,
                deleted_lines: 0,
            });
        } else {
            let new_txt = new_text_loader(&mut lazy_new_text)?;
            let slice = symbol_non_callable_slice(&new_txt, new_sym, new_parsed.as_ref());
            let added = count_effective_lines(&slice) as i64;
            if added > 0 || new_sym.kind == SymbolKind::Callable {
                results.push(SymbolDiffEntry {
                    file_path: file.new_path.clone(),
                    symbol_qname: new_sym.symbol_qname.clone(),
                    symbol_name: new_sym.symbol_name.clone(),
                    change_kind: "add",
                    added_lines: added,
                    deleted_lines: 0,
                });
            }
        }
    }

    let del_file_path = file.old_path.as_deref().unwrap_or(&file.new_path);
    for (del_idx, old_sym) in pure_deleted.into_iter().enumerate() {
        if matched_del_idx.contains(&del_idx) {
            continue;
        }
        let old_txt = old_text_loader(&mut lazy_old_text)?;
        let slice = symbol_non_callable_slice(&old_txt, old_sym, old_parsed.as_ref());
        let deleted = count_effective_lines(&slice) as i64;
        if deleted > 0 || old_sym.kind == SymbolKind::Callable {
            results.push(SymbolDiffEntry {
                file_path: del_file_path.to_string(),
                symbol_qname: old_sym.symbol_qname.clone(),
                symbol_name: old_sym.symbol_name.clone(),
                change_kind: "del",
                added_lines: 0,
                deleted_lines: deleted,
            });
        }
    }

    Ok(results)
}

fn eligible_symbol_for_diff(sym: &BlobSymbol, parsed: Option<&ParsedBlob>) -> bool {
    if sym.kind != SymbolKind::Container {
        return true;
    }
    let Some(p) = parsed else {
        return true;
    };
    let has_child_callable = p.symbols.iter().any(|child| {
        child.kind == SymbolKind::Callable
            && child.start_line >= sym.start_line
            && child.end_line <= sym.end_line
    });
    if !has_child_callable {
        return true;
    }
    let total_lines = (sym.end_line - sym.start_line + 1).max(0);
    let child_lines: i64 = p
        .symbols
        .iter()
        .filter(|child| {
            child.kind == SymbolKind::Callable
                && child.start_line >= sym.start_line
                && child.end_line <= sym.end_line
        })
        .map(|child| (child.end_line - child.start_line + 1).max(0))
        .sum();
    (total_lines - child_lines) > 2
}

fn symbol_non_callable_slice(text: &str, sym: &BlobSymbol, parsed: Option<&ParsedBlob>) -> String {
    if sym.kind != SymbolKind::Container {
        return slice_lines(text, sym.start_line, sym.end_line);
    }
    let Some(p) = parsed else {
        return slice_lines(text, sym.start_line, sym.end_line);
    };
    let child_ranges: Vec<(i64, i64)> = p
        .symbols
        .iter()
        .filter(|child| {
            child.kind == SymbolKind::Callable
                && child.start_line >= sym.start_line
                && child.end_line <= sym.end_line
        })
        .map(|child| (child.start_line, child.end_line))
        .collect();
    if child_ranges.is_empty() {
        return slice_lines(text, sym.start_line, sym.end_line);
    }

    let lines: Vec<&str> = text.lines().collect();
    let start = (sym.start_line.max(1) as usize).saturating_sub(1);
    let end = (sym.end_line.max(sym.start_line) as usize).min(lines.len());
    let mut kept = Vec::new();
    for (idx, line) in lines.iter().enumerate().take(end).skip(start) {
        let line_no = idx as i64 + 1;
        let in_child = child_ranges
            .iter()
            .any(|&(cs, ce)| line_no >= cs && line_no <= ce);
        if !in_child {
            kept.push(*line);
        }
    }
    kept.join("\n")
}

fn extract_pr_number(cfg: &CompiledConfig, subject: &str, body: &str) -> Option<String> {
    let re = cfg.pr_merge_regex.as_ref()?;
    for hay in [subject, body] {
        if let Some(caps) = re.captures(hay) {
            let val = caps
                .get(1)
                .or_else(|| caps.get(0))
                .map(|m| m.as_str().trim().to_string())
                .unwrap_or_default();
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

fn normalize_ticket_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if TICKET_SHAPE_RE.is_match(trimmed) {
        trimmed.to_ascii_uppercase()
    } else {
        trimmed.to_string()
    }
}

fn extract_ticket_id(
    cfg: &CompiledConfig,
    subject: &str,
    body: &str,
    pr_number: &Option<String>,
    commit_sha: &str,
) -> String {
    for re in &cfg.ticket_regexes {
        for hay in [subject, body] {
            if let Some(caps) = re.captures(hay) {
                let raw = caps
                    .get(1)
                    .or_else(|| caps.get(0))
                    .map(|m| m.as_str())
                    .unwrap_or("");
                let norm = normalize_ticket_token(raw);
                if !norm.is_empty() {
                    return norm;
                }
            }
        }
    }
    if let Some(pr) = pr_number {
        return format!("pr:{pr}");
    }
    let short_len = commit_sha.len().min(7);
    format!("commit:{}", &commit_sha[..short_len])
}

fn extract_parent_ticket_id(cfg: &CompiledConfig, subject: &str, body: &str) -> Option<String> {
    let re = cfg.parent_ticket_regex.as_ref()?;
    for hay in [body, subject] {
        if let Some(caps) = re.captures(hay) {
            let raw = caps
                .get(1)
                .or_else(|| caps.get(0))
                .map(|m| m.as_str())
                .unwrap_or("");
            let norm = normalize_ticket_token(raw);
            if !norm.is_empty() {
                return Some(norm);
            }
        }
    }
    None
}

fn is_revert_commit(subject: &str, body: &str) -> bool {
    let s = subject.trim();
    s.starts_with("Revert \"") || s.starts_with("revert \"") || REVERT_COMMIT_RE.is_match(body)
}

fn infer_base_commit_kind(
    cfg: &CompiledConfig,
    store: &Store,
    row: &ExistingCommitRow,
) -> Result<String, GitIngestError> {
    if is_revert_commit(&row.subject, &row.body) {
        return Ok("revert".to_string());
    }
    let mut stmt = store
        .conn()
        .prepare("SELECT file_path, is_sql_doc FROM commit_files WHERE commit_sha = ?1")?;
    let files = stmt
        .query_map([&row.commit_sha], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if !files.is_empty()
        && files
            .iter()
            .all(|(p, is_sql)| cfg.is_doc_only(p) || *is_sql)
    {
        Ok("doc_only".to_string())
    } else {
        Ok("code".to_string())
    }
}

struct CompiledBranchPattern {
    priority_idx: usize,
    matcher: GlobMatcher,
}

struct ReleaseBranchRef {
    priority_idx: usize,
    target_label: String,
    tip_sha: String,
}

struct ReleaseBranchContext {
    release_refs: Vec<ReleaseBranchRef>,
    commit_membership: HashMap<String, Vec<(usize, String)>>,
    loaded: bool,
    newly_reached_release_commits: HashSet<String>,
    release_branches_dirty: bool,
}

impl ReleaseBranchContext {
    fn empty() -> Self {
        Self {
            release_refs: Vec::new(),
            commit_membership: HashMap::new(),
            loaded: true,
            newly_reached_release_commits: HashSet::new(),
            release_branches_dirty: false,
        }
    }

    fn build(
        cfg: &CompiledConfig,
        current_refs: &BTreeMap<String, String>,
        prev_refs: &BTreeMap<String, String>,
    ) -> Result<Self, GitIngestError> {
        if cfg.raw.history.release_branches.is_empty() {
            return Ok(Self::empty());
        }

        let mut patterns = Vec::new();
        for (idx, pat) in cfg.raw.history.release_branches.iter().enumerate() {
            if let Ok(glob) = Glob::new(pat.trim()) {
                patterns.push(CompiledBranchPattern {
                    priority_idx: idx,
                    matcher: glob.compile_matcher(),
                });
            }
        }

        let mut release_refs = Vec::new();
        let mut newly_reached = HashSet::new();
        let mut release_branches_dirty = false;

        for ref_name in prev_refs.keys() {
            let candidates = ref_name_candidates(ref_name);
            let was_release = patterns
                .iter()
                .any(|pat| candidates.iter().any(|c| pat.matcher.is_match(c)));
            if was_release && !current_refs.contains_key(ref_name) {
                release_branches_dirty = true;
            }
        }

        for (ref_name, tip_sha) in current_refs {
            let candidates = ref_name_candidates(ref_name);
            // Later entries in `release_branches` take higher priority (SPEC §3).
            let matched_idx = patterns
                .iter()
                .rev()
                .find(|pat| candidates.iter().any(|c| pat.matcher.is_match(c)))
                .map(|pat| pat.priority_idx);
            let Some(priority_idx) = matched_idx else {
                continue;
            };
            let target_label = short_ref_label(ref_name);

            if let Some(old_tip) = prev_refs.get(ref_name) {
                if old_tip != tip_sha {
                    let is_ff = Command::new("git")
                        .args(["-C", &cfg.repo_root.to_string_lossy()])
                        .args(["merge-base", "--is-ancestor", old_tip, tip_sha])
                        .output()
                        .map(|o| o.status.success())
                        .unwrap_or(false);
                    if !is_ff {
                        release_branches_dirty = true;
                    }
                    let commits = if is_ff {
                        git_rev_list_stdin(
                            &cfg.repo_root,
                            std::slice::from_ref(tip_sha),
                            std::slice::from_ref(old_tip),
                        )?
                    } else {
                        git_rev_list_stdin(&cfg.repo_root, std::slice::from_ref(tip_sha), &[])?
                    };
                    newly_reached.extend(commits);
                }
            } else {
                let commits =
                    git_rev_list_stdin(&cfg.repo_root, std::slice::from_ref(tip_sha), &[])?;
                newly_reached.extend(commits);
            }

            release_refs.push(ReleaseBranchRef {
                priority_idx,
                target_label,
                tip_sha: tip_sha.clone(),
            });
        }

        // Order descending by priority_idx so higher-priority overwriting branches come first.
        release_refs.sort_by(|a, b| {
            b.priority_idx
                .cmp(&a.priority_idx)
                .then_with(|| a.target_label.cmp(&b.target_label))
        });

        Ok(Self {
            release_refs,
            commit_membership: HashMap::new(),
            loaded: false,
            newly_reached_release_commits: newly_reached,
            release_branches_dirty,
        })
    }

    fn ensure_loaded(&mut self, repo_root: &Path) -> Result<(), GitIngestError> {
        if self.loaded {
            return Ok(());
        }
        let mut tip_cache: HashMap<String, Vec<String>> = HashMap::new();
        for r in &self.release_refs {
            let commits = if let Some(cached) = tip_cache.get(&r.tip_sha) {
                cached.clone()
            } else {
                let list = git_rev_list_stdin(repo_root, std::slice::from_ref(&r.tip_sha), &[])?;
                tip_cache.insert(r.tip_sha.clone(), list.clone());
                list
            };
            for sha in commits {
                self.commit_membership
                    .entry(sha)
                    .or_default()
                    .push((r.priority_idx, r.target_label.clone()));
            }
        }
        self.loaded = true;
        Ok(())
    }
}

fn ref_name_candidates(ref_name: &str) -> Vec<String> {
    let mut candidates = vec![ref_name.to_string()];
    if let Some(rest) = ref_name.strip_prefix("refs/heads/") {
        candidates.push(rest.to_string());
    } else if let Some(rest) = ref_name.strip_prefix("refs/remotes/") {
        candidates.push(rest.to_string());
        if let Some((_, branch)) = rest.split_once('/') {
            candidates.push(branch.to_string());
        }
    }
    candidates
}

fn short_ref_label(ref_name: &str) -> String {
    if let Some(rest) = ref_name.strip_prefix("refs/heads/") {
        return rest.to_string();
    }
    if let Some(rest) = ref_name.strip_prefix("refs/remotes/") {
        if let Some((_, branch)) = rest.split_once('/') {
            return branch.to_string();
        }
        return rest.to_string();
    }
    ref_name.to_string()
}

fn strip_title_prefixes(cfg: &CompiledConfig, raw_subject: &str) -> String {
    let mut current = raw_subject.trim().to_string();
    loop {
        let prev = current.clone();
        for re in &cfg.strip_title_regexes {
            let replaced = re.replace_all(&current, "");
            current = replaced.trim().to_string();
        }
        if current == prev {
            break;
        }
    }
    current
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}

fn clean_summary_excerpt(raw: &str, max_chars: usize) -> String {
    let mut lines = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim().trim_start_matches('#').trim();
        if trimmed.is_empty() {
            continue;
        }
        lines.push(trimmed.to_string());
        if lines.iter().map(|l| l.len()).sum::<usize>() > max_chars + 120 {
            break;
        }
    }
    truncate_chars(&lines.join(" "), max_chars)
}

fn reaggregate_ticket_in_tx(
    conn: &Connection,
    cfg: &CompiledConfig,
    ticket_id: &str,
    release_ctx: &ReleaseBranchContext,
    release_blob_cache: &HashMap<(String, String), String>,
) -> Result<(), GitIngestError> {
    let mut stmt = conn.prepare(
        "SELECT commit_sha, author_date, subject, body, pr_number, commit_kind
         FROM commits
         WHERE ticket_id = ?1 AND is_reachable = 1
         ORDER BY author_date ASC, commit_sha ASC",
    )?;
    let commits = stmt
        .query_map([ticket_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    if commits.is_empty() {
        conn.execute("DELETE FROM tickets WHERE ticket_id = ?1", [ticket_id])?;
        conn.execute(
            "DELETE FROM fts_all WHERE entity_kind = 'ticket' AND entity_id = ?1",
            [ticket_id],
        )?;
        return Ok(());
    }

    let first_date = commits.first().map(|c| c.1.clone()).unwrap_or_default();
    let last_date = commits.last().map(|c| c.1.clone()).unwrap_or_default();

    let mut code_commit_count = 0i64;
    let mut other_commit_count = 0i64;
    let mut pr_set: BTreeSet<String> = BTreeSet::new();
    let mut parent_ticket_id: Option<String> = None;

    let rep_subject_raw = commits
        .iter()
        .find(|c| c.5 != "revert" && c.5 != "reapply")
        .or_else(|| commits.first())
        .map(|c| c.2.as_str())
        .unwrap_or("");
    let stripped_title = strip_title_prefixes(cfg, rep_subject_raw);
    let title = if stripped_title.is_empty() {
        ticket_id.to_string()
    } else {
        truncate_chars(&stripped_title, 220)
    };

    let mut branch_targets_map: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    let mut release_note_bodies: Vec<(bool, Option<usize>, String, String)> = Vec::new();
    let mut fallback_bodies: Vec<(Option<usize>, String, String)> = Vec::new();

    let mut file_paths: BTreeSet<String> = BTreeSet::new();
    let mut release_doc_texts: Vec<String> = Vec::new();

    let mut f_stmt = conn.prepare(
        "SELECT file_path, change_type, is_sql_doc FROM commit_files WHERE commit_sha = ?1 ORDER BY file_path ASC",
    )?;

    for (sha, author_date, subject, body, pr_num, kind) in &commits {
        if kind == "code" {
            code_commit_count += 1;
        } else {
            other_commit_count += 1;
        }
        if let Some(pr) = pr_num {
            if !pr.is_empty() {
                pr_set.insert(pr.clone());
            }
        }
        if parent_ticket_id.is_none() {
            parent_ticket_id = extract_parent_ticket_id(cfg, subject, body);
        }

        // Higher index in `release_branches` overwrites earlier branches (`Option<usize>::max`).
        let mut max_prio: Option<usize> = None;
        if let Some(memberships) = release_ctx.commit_membership.get(sha) {
            for (prio, label) in memberships {
                max_prio = Some(max_prio.map(|m| m.max(*prio)).unwrap_or(*prio));
                branch_targets_map
                    .entry(*prio)
                    .or_default()
                    .insert(label.clone());
            }
        }

        if !body.trim().is_empty() && kind != "revert" {
            fallback_bodies.push((max_prio, author_date.clone(), body.clone()));
        }

        let c_files = f_stmt
            .query_map([sha], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)? != 0,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        for (fpath, change_type, is_sql_doc) in c_files {
            if cfg.is_excluded(&fpath) {
                continue;
            }
            file_paths.insert(fpath.clone());

            let matches_release_glob = cfg
                .release_notes_set
                .as_ref()
                .map(|s| s.is_match(&fpath))
                .unwrap_or(false);
            if matches_release_glob && change_type != "D" {
                if let Some(content) = release_blob_cache.get(&(sha.clone(), fpath.clone())) {
                    let excerpt = clean_summary_excerpt(content, 300);
                    if !excerpt.is_empty() {
                        release_note_bodies.push((
                            !is_sql_doc,
                            max_prio,
                            author_date.clone(),
                            excerpt,
                        ));
                    }
                    let body_snippet = truncate_chars(content, 2000);
                    if !body_snippet.is_empty() {
                        release_doc_texts.push(body_snippet);
                    }
                }
            }
        }
    }

    // Priority sort (SPEC §3):
    // 1. Non-SQL release note > SQL release note
    // 2. Highest priority index in `release_branches` (`Some(later)` > `Some(earlier)` > `None`)
    // 3. Newest author_date (UTC Z)
    let summary = if !release_note_bodies.is_empty() {
        release_note_bodies.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
        });
        release_note_bodies[0].3.clone()
    } else if !fallback_bodies.is_empty() {
        fallback_bodies.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        clean_summary_excerpt(&fallback_bodies[0].2, 300)
    } else {
        String::new()
    };

    // List release branch target labels starting from highest-priority overwriting branch.
    let mut release_targets_vec = Vec::new();
    let mut seen_labels = HashSet::new();
    for (_prio, labels) in branch_targets_map.into_iter().rev() {
        for label in labels {
            if seen_labels.insert(label.clone()) {
                release_targets_vec.push(label);
            }
        }
    }
    let release_targets = release_targets_vec.join(",");
    let pr_numbers = pr_set.into_iter().collect::<Vec<_>>().join(",");
    let is_synthetic = if ticket_id.starts_with("pr:") || ticket_id.starts_with("commit:") {
        1i64
    } else {
        0i64
    };

    let total_effective_loc: i64 = conn.query_row(
        "SELECT COALESCE(SUM(cs.added_lines + cs.deleted_lines), 0)
         FROM commit_symbols cs
         JOIN commits c ON c.commit_sha = cs.commit_sha
         WHERE c.ticket_id = ?1 AND c.is_reachable = 1 AND c.commit_kind != 'reapply'",
        [ticket_id],
        |r| r.get(0),
    )?;

    let mut sym_stmt = conn.prepare(
        "SELECT DISTINCT cs.symbol_qname, cs.symbol_name
         FROM commit_symbols cs
         JOIN commits c ON c.commit_sha = cs.commit_sha
         WHERE c.ticket_id = ?1 AND c.is_reachable = 1
         ORDER BY cs.symbol_qname ASC",
    )?;
    let sym_pairs = sym_stmt
        .query_map([ticket_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut symbol_tokens = BTreeSet::new();
    for (qname, sname) in &sym_pairs {
        symbol_tokens.insert(qname.clone());
        if sname != qname {
            symbol_tokens.insert(sname.clone());
        }
    }
    let symbols_text = symbol_tokens.into_iter().collect::<Vec<_>>().join(" ");

    let mut body_parts = Vec::new();
    for (_sha, _date, subject, body, _pr, _kind) in &commits {
        if !subject.is_empty() {
            body_parts.push(subject.clone());
        }
        if !body.is_empty() {
            body_parts.push(body.clone());
        }
    }
    body_parts.extend(release_doc_texts);
    if !file_paths.is_empty() {
        body_parts.push(file_paths.into_iter().collect::<Vec<_>>().join("\n"));
    }
    let search_body = truncate_chars(
        &body_parts.join("\n"),
        cfg.raw.limits.max_indexed_ticket_body_chars,
    );

    let mut alias_parts = vec![ticket_id.to_string()];
    if let Some(ref p) = parent_ticket_id {
        alias_parts.push(p.clone());
    }
    if !pr_numbers.is_empty() {
        for pr in pr_numbers.split(',') {
            alias_parts.push(format!("PR #{pr} pr:{pr}"));
        }
    }
    if !release_targets.is_empty() {
        alias_parts.push(release_targets.replace(',', " "));
    }
    let alias_text = alias_parts.join(" ");

    conn.execute(
        "INSERT INTO tickets
         (ticket_id, is_synthetic, title, summary, search_body, parent_ticket_id, release_targets, pr_numbers, first_date, last_date, code_commit_count, other_commit_count, total_effective_loc)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(ticket_id) DO UPDATE SET
             is_synthetic = excluded.is_synthetic,
             title = excluded.title,
             summary = excluded.summary,
             search_body = excluded.search_body,
             parent_ticket_id = excluded.parent_ticket_id,
             release_targets = excluded.release_targets,
             pr_numbers = excluded.pr_numbers,
             first_date = excluded.first_date,
             last_date = excluded.last_date,
             code_commit_count = excluded.code_commit_count,
             other_commit_count = excluded.other_commit_count,
             total_effective_loc = excluded.total_effective_loc",
        rusqlite::params![
            ticket_id,
            is_synthetic,
            title,
            summary,
            search_body,
            parent_ticket_id,
            release_targets,
            pr_numbers,
            first_date,
            last_date,
            code_commit_count,
            other_commit_count,
            total_effective_loc,
        ],
    )?;

    conn.execute(
        "DELETE FROM fts_all WHERE entity_kind = 'ticket' AND entity_id = ?1",
        [ticket_id],
    )?;
    insert_fts_row_on_conn(
        conn,
        &FtsEntry {
            entity_kind: "ticket",
            entity_id: ticket_id,
            title: &title,
            alias: &alias_text,
            summary: &summary,
            symbol: &symbols_text,
            body: &search_body,
        },
    )?;

    Ok(())
}

/// Helper for validating comment/whitespace invariance in AST diffing tests or callers.
pub fn has_effective_changes(old_slice: &str, new_slice: &str) -> bool {
    effective_normalized_lines(old_slice) != effective_normalized_lines(new_slice)
}
