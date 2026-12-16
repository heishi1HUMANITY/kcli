use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use globset::{Glob, GlobMatcher};
use regex::Regex;
use rusqlite::Connection;
use thiserror::Error;

use crate::code_intel::{
    compute_effective_diff_counts, count_effective_lines, effective_normalized_lines,
    is_probably_binary, is_source_code_for_diff, load_cached_blob_if_present, myers_diff_hunks,
    parse_source_in_memory, persist_parsed_blob_on_conn, sha256_16hex, slice_lines,
    symbols_grouped_by_qname, BlobSymbol, CodeIntelError, GitBlobBatchReader, ParsedBlob,
    SymbolKind, PARSER_VER,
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
    old_blob_sha: Option<String>,
    new_blob_sha: Option<String>,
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
                        let promoted = infer_base_commit_kind(cfg, store, &row.commit_sha)?;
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
                    let promoted_kind = infer_base_commit_kind(cfg, store, &row.commit_sha)?;
                    e.insert(row.commit_sha.clone());
                    row.commit_kind = promoted_kind.clone();
                    kind_promotions.push((row.commit_sha.clone(), promoted_kind));
                    touched_tickets.insert(row.ticket_id.clone());
                }
            }
        }
    }

    // Batch-fetch commit metadata + raw diff entries, compute AST diffs & patch IDs outside TX
    // using one persistent `git cat-file --batch` reader and buffered `pending_blobs`.
    let raw_commits_with_files = fetch_commits_with_diffs_batch(cfg, &new_commit_shas)?;
    let mut prepared_commits = Vec::with_capacity(raw_commits_with_files.len());
    let mut blob_ctx = BatchBlobContext::new(&cfg.repo_root, store)?;

    for (meta, files) in raw_commits_with_files {
        let prepared = prepare_single_commit(
            cfg,
            store,
            &mut blob_ctx,
            meta,
            files,
            &mut active_patch_ids,
            &mut commit_patch_ids,
        )?;
        touched_tickets.insert(prepared.ticket_id.clone());
        prepared_commits.push(prepared);
    }

    stats.new_commits = prepared_commits.len();

    // Pre-load release branch membership and all release note blob texts OUTSIDE the SQLite transaction
    // so blob_meta + commit + ticket + fts_all + indexed_refs write transaction succeeds or rolls back as one unit.
    release_ctx.ensure_loaded(&cfg.repo_root)?;
    let release_blob_cache = preload_release_note_blobs(
        cfg,
        store,
        &mut blob_ctx,
        &touched_tickets,
        &prepared_commits,
        &newly_reactivated,
    )?;
    let pending_blobs = blob_ctx.into_pending_blobs();

    {
        let tx = store.conn().unchecked_transaction()?;

        for parsed in &pending_blobs {
            persist_parsed_blob_on_conn(&tx, parsed)?;
        }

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
    blob_ctx: &mut BatchBlobContext,
    touched_tickets: &BTreeSet<String>,
    prepared_commits: &[PreparedCommit],
    newly_reactivated: &HashSet<String>,
) -> Result<HashMap<(String, String), String>, GitIngestError> {
    let mut cache = HashMap::new();
    if cfg.release_notes_set.is_none() || touched_tickets.is_empty() {
        return Ok(cache);
    }

    let mut candidate_files: Vec<(String, String, Option<String>)> = Vec::new();

    for pc in prepared_commits {
        if touched_tickets.contains(&pc.ticket_id) {
            for f in &pc.files {
                if f.is_release_note && f.change_type != "D" && !cfg.is_excluded(&f.new_path) {
                    candidate_files.push((
                        pc.meta.commit_sha.clone(),
                        f.new_path.clone(),
                        f.new_blob_sha.clone(),
                    ));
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
                candidate_files.push((sha, fpath, None));
            }
        }
    }

    for (sha, fpath, blob_sha_opt) in candidate_files {
        let key = (sha.clone(), fpath.clone());
        if cache.contains_key(&key) {
            continue;
        }
        let bytes_opt = if let Some(bsha) = blob_sha_opt.as_deref() {
            blob_ctx.get_blob_bytes(bsha).ok()
        } else {
            blob_ctx
                .get_object_bytes_uncached(&format!("{sha}:{fpath}"))
                .ok()
                .flatten()
        };
        if let Some(bytes) = bytes_opt {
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
        "SELECT commit_sha, patch_id, ticket_id, commit_kind, is_reachable
         FROM commits",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(ExistingCommitRow {
                commit_sha: r.get(0)?,
                patch_id: r.get(1)?,
                ticket_id: r.get(2)?,
                commit_kind: r.get(3)?,
                is_reachable: r.get(4)?,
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

struct BatchBlobContext {
    repo_root: PathBuf,
    reader: Option<GitBlobBatchReader>,
    valid_blobs: HashSet<String>,
    pending_blobs: HashMap<String, ParsedBlob>,
    raw_cache: HashMap<String, Vec<u8>>,
    raw_order: VecDeque<String>,
    raw_bytes_total: usize,
}

impl BatchBlobContext {
    const MAX_CACHE_ENTRIES: usize = 64;
    const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;

    fn new(repo_root: &Path, store: &Store) -> Result<Self, GitIngestError> {
        let valid_blobs: HashSet<String> = {
            let mut stmt = store
                .conn()
                .prepare("SELECT blob_sha FROM blob_meta WHERE parser_ver = ?1")?;
            let rows = stmt
                .query_map([PARSER_VER], |r| r.get::<_, String>(0))?
                .collect::<Result<HashSet<_>, _>>()?;
            rows
        };
        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            reader: None,
            valid_blobs,
            pending_blobs: HashMap::new(),
            raw_cache: HashMap::new(),
            raw_order: VecDeque::new(),
            raw_bytes_total: 0,
        })
    }

    fn ensure_reader(&mut self) -> Result<&mut GitBlobBatchReader, GitIngestError> {
        if self.reader.is_none() {
            self.reader = Some(GitBlobBatchReader::new(&self.repo_root)?);
        }
        Ok(self.reader.as_mut().expect("reader initialized"))
    }

    fn get_object_bytes_uncached(&mut self, spec: &str) -> Result<Option<Vec<u8>>, GitIngestError> {
        Ok(self.ensure_reader()?.read_object(spec)?)
    }

    fn get_blob_bytes(&mut self, blob_sha: &str) -> Result<Vec<u8>, GitIngestError> {
        if let Some(cached) = self.raw_cache.get(blob_sha) {
            return Ok(cached.clone());
        }
        let bytes = self
            .ensure_reader()?
            .read_object(blob_sha)?
            .ok_or_else(|| GitIngestError::Git(format!("missing git blob `{blob_sha}`")))?;
        if bytes.len() <= Self::MAX_CACHE_BYTES {
            while !self.raw_order.is_empty()
                && (self.raw_cache.len() >= Self::MAX_CACHE_ENTRIES
                    || self.raw_bytes_total + bytes.len() > Self::MAX_CACHE_BYTES)
            {
                if let Some(evict) = self.raw_order.pop_front() {
                    if let Some(old) = self.raw_cache.remove(&evict) {
                        self.raw_bytes_total = self.raw_bytes_total.saturating_sub(old.len());
                    }
                }
            }
            self.raw_bytes_total += bytes.len();
            self.raw_order.push_back(blob_sha.to_string());
            self.raw_cache.insert(blob_sha.to_string(), bytes.clone());
        }
        Ok(bytes)
    }

    fn resolve_parsed(
        &mut self,
        store: &Store,
        rel_path: &str,
        blob_sha: &str,
    ) -> Result<ParsedBlob, GitIngestError> {
        if let Some(pending) = self.pending_blobs.get(blob_sha) {
            return Ok(pending.clone());
        }
        if self.valid_blobs.contains(blob_sha) {
            if let Some(cached) = load_cached_blob_if_present(store, blob_sha)? {
                return Ok(cached);
            }
        }
        let bytes = self.get_blob_bytes(blob_sha)?;
        let mut parsed = parse_source_in_memory(rel_path, &bytes);
        parsed.blob_sha = blob_sha.to_string();
        self.pending_blobs
            .insert(blob_sha.to_string(), parsed.clone());
        Ok(parsed)
    }

    fn into_pending_blobs(self) -> Vec<ParsedBlob> {
        self.pending_blobs.into_values().collect()
    }
}

fn fetch_commits_with_diffs_batch(
    cfg: &CompiledConfig,
    commit_shas: &[String],
) -> Result<Vec<(RawCommitMeta, Vec<DiffFileEntry>)>, GitIngestError> {
    if commit_shas.is_empty() {
        return Ok(Vec::new());
    }
    let mut results = Vec::with_capacity(commit_shas.len());
    for chunk in commit_shas.chunks(250) {
        let mut child = Command::new("git")
            .args(["-C", &cfg.repo_root.to_string_lossy()])
            .args([
                "log",
                "--no-walk=unsorted",
                "--stdin",
                "-r",
                "--root",
                "-M",
                "--raw",
                "--no-abbrev",
                "-z",
                "-m",
                "--first-parent",
                "--format=%x1e%H%x00%aI%x00%s%x00%b%x00%P%x1f",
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
                "git log --no-walk --raw failed: {}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }

        for rec in out.stdout.split(|&b| b == 0x1e) {
            if rec.is_empty() {
                continue;
            }
            let Some(sep_idx) = rec.iter().position(|&b| b == 0x1f) else {
                continue;
            };
            let meta_bytes = &rec[..sep_idx];
            let diff_bytes = &rec[sep_idx + 1..];

            let mut parts = meta_bytes.splitn(5, |&b| b == 0);
            let Some(sha_b) = parts.next() else { continue };
            let Some(author_b) = parts.next() else {
                continue;
            };
            let Some(subject_b) = parts.next() else {
                continue;
            };
            let Some(body_b) = parts.next() else {
                continue;
            };
            let parents_b = parts.next().unwrap_or(&[]);

            let commit_sha = String::from_utf8_lossy(sha_b).trim().to_string();
            if commit_sha.is_empty() {
                continue;
            }
            let author_date_raw = String::from_utf8_lossy(author_b);
            let subject_raw = String::from_utf8_lossy(subject_b);
            let body_raw = String::from_utf8_lossy(body_b);
            let parents_raw = String::from_utf8_lossy(parents_b);

            let parents = parents_raw
                .split_whitespace()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();

            let meta = RawCommitMeta {
                commit_sha,
                author_date: normalize_author_date_utc(&author_date_raw),
                subject: subject_raw.trim_end_matches(['\r', '\n']).to_string(),
                body: body_raw.trim_matches(['\r', '\n']).to_string(),
                parents,
            };

            let files = parse_raw_diff_bytes(cfg, diff_bytes);
            results.push((meta, files));
        }
    }
    Ok(results)
}

fn is_regular_file_mode(mode: &str) -> bool {
    matches!(mode.trim(), "100644" | "100755")
}

fn is_valid_blob_sha(sha: &str) -> Option<String> {
    let clean = sha.trim();
    if clean.len() >= 40 && !clean.bytes().all(|b| b == b'0') {
        Some(clean.to_string())
    } else {
        None
    }
}

fn parse_raw_diff_bytes(cfg: &CompiledConfig, diff_bytes: &[u8]) -> Vec<DiffFileEntry> {
    let tokens: Vec<String> = diff_bytes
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
        let trimmed_lead = header.trim_start_matches(['\r', '\n']);
        if !trimmed_lead.starts_with(':') {
            continue;
        }
        let parts: Vec<&str> = trimmed_lead
            .trim_start_matches(':')
            .split_whitespace()
            .collect();
        if parts.len() < 5 {
            continue;
        }
        let old_mode = parts[0];
        let new_mode = parts[1];
        let old_sha = parts[2];
        let new_sha = parts[3];
        let status_raw = parts[4];
        let kind_char = status_raw.chars().next().unwrap_or('M');
        let old_reg = is_regular_file_mode(old_mode);
        let new_reg = is_regular_file_mode(new_mode);
        let old_sha_opt = if old_reg {
            is_valid_blob_sha(old_sha)
        } else {
            None
        };
        let new_sha_opt = if new_reg {
            is_valid_blob_sha(new_sha)
        } else {
            None
        };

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
                        push_diff_entry(
                            cfg,
                            &mut entries,
                            &mut seen_paths,
                            "A",
                            None,
                            new_norm,
                            None,
                            new_sha_opt,
                        );
                    } else if old_usable && !new_usable {
                        push_diff_entry(
                            cfg,
                            &mut entries,
                            &mut seen_paths,
                            "D",
                            Some(old_norm.clone()),
                            old_norm,
                            old_sha_opt,
                            None,
                        );
                    } else {
                        push_diff_entry(
                            cfg,
                            &mut entries,
                            &mut seen_paths,
                            "R",
                            Some(old_norm),
                            new_norm,
                            old_sha_opt,
                            new_sha_opt,
                        );
                    }
                } else if new_usable {
                    let old_opt = if old_usable { Some(old_norm) } else { None };
                    let old_blob = if old_opt.is_some() { old_sha_opt } else { None };
                    push_diff_entry(
                        cfg,
                        &mut entries,
                        &mut seen_paths,
                        "A",
                        old_opt,
                        new_norm,
                        old_blob,
                        new_sha_opt,
                    );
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
                let (old_opt, old_blob, new_blob) = match effective_type {
                    "A" => (None, None, new_sha_opt),
                    "D" => (Some(path_norm.clone()), old_sha_opt, None),
                    _ => (Some(path_norm.clone()), old_sha_opt, new_sha_opt),
                };
                push_diff_entry(
                    cfg,
                    &mut entries,
                    &mut seen_paths,
                    effective_type,
                    old_opt,
                    path_norm,
                    old_blob,
                    new_blob,
                );
            }
        }
    }

    entries
}

#[allow(clippy::too_many_arguments)]
fn push_diff_entry(
    cfg: &CompiledConfig,
    entries: &mut Vec<DiffFileEntry>,
    seen: &mut HashSet<String>,
    change_type: &str,
    old_path: Option<String>,
    new_path: String,
    old_blob_sha: Option<String>,
    new_blob_sha: Option<String>,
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
        old_blob_sha,
        new_blob_sha,
        is_sql_doc,
        is_release_note,
    });
}

fn prepare_single_commit(
    cfg: &CompiledConfig,
    store: &Store,
    blob_ctx: &mut BatchBlobContext,
    meta: RawCommitMeta,
    files: Vec<DiffFileEntry>,
    active_patch_ids: &mut HashMap<(String, String), String>,
    commit_patch_ids: &mut HashMap<String, String>,
) -> Result<PreparedCommit, GitIngestError> {
    let patch_id = compute_patch_id_from_blobs(blob_ctx, &files, false)?;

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
                let rev_pid = compute_patch_id_from_blobs(blob_ctx, &files, true)?;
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
    } else if files.is_empty()
        || files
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
            let mut file_syms = diff_file_symbols(cfg, store, blob_ctx, f)?;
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
                if existing.change_kind == "rename" && entry.change_kind == "mod" {
                    existing.change_kind = "mod";
                }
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

fn compute_patch_id_from_blobs(
    blob_ctx: &mut BatchBlobContext,
    files: &[DiffFileEntry],
    reverse: bool,
) -> Result<String, GitIngestError> {
    if files.is_empty() {
        return Ok(String::new());
    }

    let mut per_file_hashes = Vec::new();
    for f in files {
        let canon_old = f.old_path.as_deref().unwrap_or(f.new_path.as_str());
        let canon_new = f.new_path.as_str();
        let (a_path, a_sha, b_path, b_sha) = if !reverse {
            (
                canon_old,
                f.old_blob_sha.as_deref(),
                canon_new,
                f.new_blob_sha.as_deref(),
            )
        } else {
            (
                canon_new,
                f.new_blob_sha.as_deref(),
                canon_old,
                f.old_blob_sha.as_deref(),
            )
        };

        if let (Some(sa), Some(sb)) = (a_sha, b_sha) {
            if sa == sb {
                if a_path != b_path {
                    per_file_hashes.push(sha256_16hex(
                        format!("R\0{a_path}\0{b_path}\0{sa}").as_bytes(),
                    ));
                }
                continue;
            }
        }

        let a_bytes = match a_sha {
            Some(sha) => blob_ctx.get_blob_bytes(sha)?,
            None => Vec::new(),
        };
        let b_bytes = match b_sha {
            Some(sha) => blob_ctx.get_blob_bytes(sha)?,
            None => Vec::new(),
        };

        if is_probably_binary(&a_bytes) || is_probably_binary(&b_bytes) {
            per_file_hashes.push(sha256_16hex(
                format!(
                    "B\0{a_path}\0{b_path}\0{}\0{}",
                    a_sha.unwrap_or(""),
                    b_sha.unwrap_or("")
                )
                .as_bytes(),
            ));
            continue;
        }

        let a_norm: Vec<String> = String::from_utf8_lossy(&a_bytes)
            .lines()
            .map(|l| l.chars().filter(|c| !c.is_whitespace()).collect::<String>())
            .filter(|l| !l.is_empty())
            .collect();
        let b_norm: Vec<String> = String::from_utf8_lossy(&b_bytes)
            .lines()
            .map(|l| l.chars().filter(|c| !c.is_whitespace()).collect::<String>())
            .filter(|l| !l.is_empty())
            .collect();

        let a_refs: Vec<&str> = a_norm.iter().map(String::as_str).collect();
        let b_refs: Vec<&str> = b_norm.iter().map(String::as_str).collect();
        let hunks = myers_diff_hunks(&a_refs, &b_refs);
        if hunks.is_empty() && a_path == b_path {
            continue;
        }

        let mut hunk_buf = format!("F\0{a_path}\0{b_path}\n");
        for (dels, adds) in hunks {
            hunk_buf.push_str("@@\n");
            for d in dels {
                hunk_buf.push('-');
                hunk_buf.push_str(d);
                hunk_buf.push('\n');
            }
            for a in adds {
                hunk_buf.push('+');
                hunk_buf.push_str(a);
                hunk_buf.push('\n');
            }
        }
        per_file_hashes.push(sha256_16hex(hunk_buf.as_bytes()));
    }

    if per_file_hashes.is_empty() {
        return Ok(String::new());
    }
    per_file_hashes.sort();
    Ok(sha256_16hex(per_file_hashes.join("\n").as_bytes()))
}

fn diff_file_symbols(
    cfg: &CompiledConfig,
    store: &Store,
    blob_ctx: &mut BatchBlobContext,
    file: &DiffFileEntry,
) -> Result<Vec<SymbolDiffEntry>, GitIngestError> {
    let old_parsed = match (&file.old_path, &file.old_blob_sha) {
        (Some(old_p), Some(old_sha)) if is_source_code_for_diff(cfg, old_p) => {
            Some(blob_ctx.resolve_parsed(store, old_p, old_sha)?)
        }
        _ => None,
    };
    let new_parsed = match &file.new_blob_sha {
        Some(new_sha)
            if file.change_type != "D" && is_source_code_for_diff(cfg, &file.new_path) =>
        {
            Some(blob_ctx.resolve_parsed(store, &file.new_path, new_sha)?)
        }
        _ => None,
    };

    let is_file_rename = file.change_type == "R";
    if !is_file_rename {
        if let (Some(old_p), Some(new_p)) = (&old_parsed, &new_parsed) {
            if old_p.blob_sha == new_p.blob_sha {
                return Ok(Vec::new());
            }
        }
    }

    let old_groups = old_parsed
        .as_ref()
        .map(symbols_grouped_by_qname)
        .unwrap_or_default();
    let new_groups = new_parsed
        .as_ref()
        .map(symbols_grouped_by_qname)
        .unwrap_or_default();

    let mut lazy_old_text: Option<String> = None;
    let mut lazy_new_text: Option<String> = None;

    let load_old_text = |cache: &mut Option<String>,
                         bctx: &mut BatchBlobContext|
     -> Result<String, GitIngestError> {
        if let Some(txt) = cache.as_ref() {
            return Ok(txt.clone());
        }
        if let Some(p) = &old_parsed {
            let bytes = bctx.get_blob_bytes(&p.blob_sha)?;
            let txt = String::from_utf8_lossy(&bytes).into_owned();
            *cache = Some(txt.clone());
            Ok(txt)
        } else {
            Ok(String::new())
        }
    };
    let load_new_text = |cache: &mut Option<String>,
                         bctx: &mut BatchBlobContext|
     -> Result<String, GitIngestError> {
        if let Some(txt) = cache.as_ref() {
            return Ok(txt.clone());
        }
        if let Some(p) = &new_parsed {
            let bytes = bctx.get_blob_bytes(&p.blob_sha)?;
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

    for (qname, new_syms) in &new_groups {
        let new_elig: Vec<&BlobSymbol> = new_syms
            .iter()
            .filter(|s| eligible_symbol_for_diff(s, new_parsed.as_ref()))
            .collect();
        if let Some(old_syms) = old_groups.get(qname) {
            let old_elig: Vec<&BlobSymbol> = old_syms
                .iter()
                .filter(|s| eligible_symbol_for_diff(s, old_parsed.as_ref()))
                .collect();
            let mut old_used = vec![false; old_elig.len()];
            let mut new_used = vec![false; new_elig.len()];

            // 1. Pair identical `norm_ast_hash` overloads 1-to-1 first.
            for (ni, new_sym) in new_elig.iter().enumerate() {
                if let Some(oi) = (0..old_elig.len())
                    .find(|&i| !old_used[i] && old_elig[i].norm_ast_hash == new_sym.norm_ast_hash)
                {
                    old_used[oi] = true;
                    new_used[ni] = true;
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
                }
            }

            // 2. Pair remaining unmatched overloads by signature first, then positional order.
            let mut pairs: Vec<(usize, usize)> = Vec::new();
            for (ni, new_sym) in new_elig.iter().enumerate() {
                if new_used[ni] {
                    continue;
                }
                if let Some(oi) = (0..old_elig.len())
                    .find(|&i| !old_used[i] && old_elig[i].signature == new_sym.signature)
                {
                    old_used[oi] = true;
                    new_used[ni] = true;
                    pairs.push((oi, ni));
                }
            }
            let rem_old: Vec<usize> = (0..old_elig.len()).filter(|&i| !old_used[i]).collect();
            let rem_new: Vec<usize> = (0..new_elig.len()).filter(|&i| !new_used[i]).collect();
            for (&oi, &ni) in rem_old.iter().zip(rem_new.iter()) {
                old_used[oi] = true;
                new_used[ni] = true;
                pairs.push((oi, ni));
            }

            for (oi, ni) in pairs {
                let old_sym = old_elig[oi];
                let new_sym = new_elig[ni];
                let old_txt = load_old_text(&mut lazy_old_text, blob_ctx)?;
                let new_txt = load_new_text(&mut lazy_new_text, blob_ctx)?;
                let old_slice = symbol_non_callable_slice(&old_txt, old_sym, old_parsed.as_ref());
                let new_slice = symbol_non_callable_slice(&new_txt, new_sym, new_parsed.as_ref());
                let (added, deleted) = compute_effective_diff_counts(&old_slice, &new_slice);
                let wrapper_container = container_wraps_callables(new_sym, new_parsed.as_ref())
                    || container_wraps_callables(old_sym, old_parsed.as_ref());
                if added == 0 && deleted == 0 && wrapper_container {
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
            }

            // 3. Any remaining unmatched symbols in same qname are added/removed overloads.
            for (ni, new_sym) in new_elig.iter().enumerate() {
                if new_used[ni] {
                    continue;
                }
                let new_txt = load_new_text(&mut lazy_new_text, blob_ctx)?;
                let slice = symbol_non_callable_slice(&new_txt, new_sym, new_parsed.as_ref());
                let added = count_effective_lines(&slice) as i64;
                if added > 0 || new_sym.kind == SymbolKind::Callable {
                    results.push(SymbolDiffEntry {
                        file_path: file.new_path.clone(),
                        symbol_qname: new_sym.symbol_qname.clone(),
                        symbol_name: new_sym.symbol_name.clone(),
                        change_kind: "mod",
                        added_lines: added,
                        deleted_lines: 0,
                    });
                }
            }
            for (oi, old_sym) in old_elig.iter().enumerate() {
                if old_used[oi] {
                    continue;
                }
                let old_txt = load_old_text(&mut lazy_old_text, blob_ctx)?;
                let slice = symbol_non_callable_slice(&old_txt, old_sym, old_parsed.as_ref());
                let deleted = count_effective_lines(&slice) as i64;
                if deleted > 0 || old_sym.kind == SymbolKind::Callable {
                    results.push(SymbolDiffEntry {
                        file_path: file.new_path.clone(),
                        symbol_qname: old_sym.symbol_qname.clone(),
                        symbol_name: old_sym.symbol_name.clone(),
                        change_kind: "mod",
                        added_lines: 0,
                        deleted_lines: deleted,
                    });
                }
            }
        } else {
            pure_added.extend(new_elig);
        }
    }

    for (qname, old_syms) in &old_groups {
        if !new_groups.contains_key(qname) {
            pure_deleted.extend(
                old_syms
                    .iter()
                    .filter(|s| eligible_symbol_for_diff(s, old_parsed.as_ref())),
            );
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
                let new_txt = load_new_text(&mut lazy_new_text, blob_ctx)?;
                let body_slice = slice_lines(&new_txt, new_sym.start_line + 1, new_sym.end_line);
                new_body_opt = Some(effective_normalized_lines(&body_slice));
            }
            if let Some(new_body) = new_body_opt.as_ref() {
                if new_body.len() >= 2 {
                    if old_body_cache[del_idx].is_none() {
                        let old_txt = load_old_text(&mut lazy_old_text, blob_ctx)?;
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
            let new_txt = load_new_text(&mut lazy_new_text, blob_ctx)?;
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
        let old_txt = load_old_text(&mut lazy_old_text, blob_ctx)?;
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

fn container_wraps_callables(sym: &BlobSymbol, parsed: Option<&ParsedBlob>) -> bool {
    if sym.kind != SymbolKind::Container {
        return false;
    }
    let Some(p) = parsed else {
        return false;
    };
    p.symbols.iter().any(|child| {
        child.kind == SymbolKind::Callable
            && child.start_line >= sym.start_line
            && child.end_line <= sym.end_line
    })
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
                .iter()
                .skip(1)
                .flatten()
                .next()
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
    commit_sha: &str,
) -> Result<String, GitIngestError> {
    let (subject, body): (String, String) = store.conn().query_row(
        "SELECT subject, body FROM commits WHERE commit_sha = ?1",
        [commit_sha],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if is_revert_commit(&subject, &body) {
        return Ok("revert".to_string());
    }
    let mut stmt = store
        .conn()
        .prepare("SELECT file_path, is_sql_doc FROM commit_files WHERE commit_sha = ?1")?;
    let files = stmt
        .query_map([commit_sha], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if files.is_empty()
        || files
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
