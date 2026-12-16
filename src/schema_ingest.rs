use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use mysql::prelude::Queryable;
use postgres::config::{SslMode, SslNegotiation};
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::code_intel::{
    git_cat_file_blob, is_source_code_for_diff, safe_resolve_worktree_path, sha256_16hex,
    walk_worktree_entries_in_subdir, WorktreeEntry,
};
use crate::config::{sanitize_repo_rel_path, CompiledConfig, ConfigError, SchemaConfig};
use crate::store::{insert_fts_row_on_conn, FtsEntry, Store, StoreError};
static COMMENT_CLAUSE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bCOMMENT\s*(?:=\s*)?'((?:''|\\'|[^'])*)'").expect("regex"));
static DEFAULT_CLAUSE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bDEFAULT\s+((?:'(?:''|\\'|[^'])*')|[^\s,)]+(?:\([^)]*\))?)")
        .expect("valid regex")
});

#[derive(Debug, Error)]
pub enum SchemaIngestError {
    #[error("config error: {0}")]
    Config(#[from] ConfigError),

    #[error("store error: {0}")]
    Store(#[from] StoreError),

    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("schema ingest I/O error: {0}")]
    Io(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaSyncStats {
    pub db_status: String,
    pub tables_indexed: usize,
    pub columns_indexed: usize,
    pub ddl_events_indexed: usize,
    pub migration_only_tables: usize,
    pub fallback_tables: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnSpec {
    pub ordinal_pos: i64,
    pub column_name: String,
    pub column_type: String,
    pub is_nullable: bool,
    pub key_kind: String, // "PRI" | "UNI" | "MUL" | ""
    pub default_val: Option<String>,
    pub column_comment: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableSpec {
    pub table_name: String,
    pub table_comment: String,
    pub columns: Vec<ColumnSpec>,
}

#[derive(Debug, Clone)]
pub struct DdlEventRecord {
    pub table_name: String,
    pub op_kind: String, // "CREATE" | "ALTER" | "DROP" | "RENAME"
    pub source_path: String,
    pub ticket_id: Option<String>,
    pub commit_sha: Option<String>,
    pub event_date: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct DdlState {
    /// Keyed by canonical lowercase table name to handle case-insensitive ALTER/DROP/RENAME.
    tables: BTreeMap<String, TableSpec>,
}

impl DdlState {
    fn get_or_insert_empty(&mut self, table_name: &str) -> &mut TableSpec {
        let key = table_name.to_ascii_lowercase();
        self.tables.entry(key).or_insert_with(|| TableSpec {
            table_name: table_name.to_string(),
            table_comment: String::new(),
            columns: Vec::new(),
        })
    }

    fn rename_table(&mut self, old_name: &str, new_name: &str) {
        let old_key = old_name.to_ascii_lowercase();
        let new_key = new_name.to_ascii_lowercase();
        if let Some(mut spec) = self.tables.remove(&old_key) {
            spec.table_name = new_name.to_string();
            self.tables.insert(new_key, spec);
        }
    }

    fn drop_table(&mut self, name: &str) {
        self.tables.remove(&name.to_ascii_lowercase());
    }
}

pub fn is_ready(_cfg: &CompiledConfig, _store: &Store) -> bool {
    true
}

/// Inspect schema configuration, live DB metadata (if reachable), SQL migrations/release DDL,
/// `[roles.data]`, code reference counts, and persist to SQLite + `fts_all`.
/// Live DB failures never error out cleanly: they downgrade gracefully to `ddl_fallback` + warnings.
pub fn sync_schemas(
    cfg: &CompiledConfig,
    store: &Store,
    allow_live_db: bool,
) -> Result<SchemaSyncStats, SchemaIngestError> {
    let mut warnings = Vec::new();
    let prev_db_status = store.get_meta("db_status")?;

    // 1. Parse all SQL migrations (in config order) + SQL release notes to derive `DdlState`, `ddl_events`, and per-schema ownership.
    let commit_lookup = load_sql_commit_metadata(store)?;
    let (ddl_state, ddl_events, ddl_owners) =
        collect_ddl_state_and_events(cfg, store, &commit_lookup, &mut warnings)?;

    // 2. Collect live schemas across configured adapters (or hydrate cached live snapshot when `allow_live_db == false`).
    let mut live_by_schema: BTreeMap<usize, Vec<TableSpec>> = BTreeMap::new();
    let mut entry_live_ok: HashMap<usize, bool> = HashMap::new();
    let mut live_tables: BTreeMap<String, TableSpec> = BTreeMap::new();
    let mut live_attempted = false;
    let mut live_succeeded = false;
    let mut saw_ddl_only = false;

    if allow_live_db {
        for (idx, schema_cfg) in cfg.raw.schemas.iter().enumerate() {
            let drv = schema_cfg.driver.trim().to_ascii_lowercase();
            if drv == "ddl_only" {
                saw_ddl_only = true;
                entry_live_ok.insert(idx, false);
                continue;
            }
            live_attempted = true;
            match fetch_live_schema(cfg, schema_cfg) {
                Ok(tables) => {
                    live_succeeded = true;
                    entry_live_ok.insert(idx, true);
                    for tbl in &tables {
                        live_tables.insert(tbl.table_name.to_ascii_lowercase(), tbl.clone());
                    }
                    live_by_schema.insert(idx, tables);
                }
                Err(warn_msg) => {
                    entry_live_ok.insert(idx, false);
                    warnings.push(warn_msg);
                }
            }
        }
    } else {
        for (idx, schema_cfg) in cfg.raw.schemas.iter().enumerate() {
            if schema_cfg.driver.trim().eq_ignore_ascii_case("ddl_only") {
                saw_ddl_only = true;
            }
            entry_live_ok.insert(idx, false);
        }
        if let Some(raw_snapshot) = store.get_meta("live_schema_snapshot")? {
            if let Ok(cached) =
                serde_json::from_str::<BTreeMap<usize, Vec<TableSpec>>>(&raw_snapshot)
            {
                for (idx, tables) in cached {
                    let is_live_driver = cfg
                        .raw
                        .schemas
                        .get(idx)
                        .is_some_and(|s| !s.driver.trim().eq_ignore_ascii_case("ddl_only"));
                    if !is_live_driver {
                        continue;
                    }
                    live_succeeded = true;
                    entry_live_ok.insert(idx, true);
                    for tbl in &tables {
                        live_tables.insert(tbl.table_name.to_ascii_lowercase(), tbl.clone());
                    }
                    live_by_schema.insert(idx, tables);
                }
            }
        }
    }

    // 3. Reconcile live DB tables vs DDL state to identify `live`, `migration_only`, or `ddl_fallback`.
    let mut final_tables: BTreeMap<String, (TableSpec, &'static str)> = BTreeMap::new();

    if live_succeeded {
        for (key, mut live_tbl) in live_tables {
            if let Some(ddl_tbl) = ddl_state.tables.get(&key) {
                let live_cols: HashSet<String> = live_tbl
                    .columns
                    .iter()
                    .map(|c| c.column_name.to_ascii_lowercase())
                    .collect();
                let mut unapplied_cols: Vec<ColumnSpec> = ddl_tbl
                    .columns
                    .iter()
                    .filter(|c| !live_cols.contains(&c.column_name.to_ascii_lowercase()))
                    .cloned()
                    .collect();

                if live_tbl.table_comment.is_empty() && !ddl_tbl.table_comment.is_empty() {
                    live_tbl.table_comment = ddl_tbl.table_comment.clone();
                }

                // Merge unapplied column comments/defaults from DDL when absent from live metadata
                let ddl_col_map: HashMap<String, &ColumnSpec> = ddl_tbl
                    .columns
                    .iter()
                    .map(|c| (c.column_name.to_ascii_lowercase(), c))
                    .collect();
                for col in &mut live_tbl.columns {
                    if let Some(dcol) = ddl_col_map.get(&col.column_name.to_ascii_lowercase()) {
                        if col.column_comment.is_empty() && !dcol.column_comment.is_empty() {
                            col.column_comment = dcol.column_comment.clone();
                        }
                    }
                }

                if !unapplied_cols.is_empty() {
                    let base_ord = live_tbl
                        .columns
                        .iter()
                        .map(|c| c.ordinal_pos)
                        .max()
                        .unwrap_or(0)
                        + 1;
                    for (offset, uc) in unapplied_cols.iter_mut().enumerate() {
                        uc.ordinal_pos = base_ord + i64::try_from(offset).unwrap_or(0);
                    }
                    live_tbl.columns.extend(unapplied_cols);
                    final_tables.insert(key, (live_tbl, "migration_only"));
                } else {
                    final_tables.insert(key, (live_tbl, "live"));
                }
            } else {
                final_tables.insert(key, (live_tbl, "live"));
            }
        }
    }

    let prev_partial_or_fallback = prev_db_status
        .as_deref()
        .is_some_and(|s| s.starts_with("partial_live") || s.starts_with("ddl_fallback"));
    let all_live_healthy = live_succeeded
        && warnings.is_empty()
        && !saw_ddl_only
        && (allow_live_db || !prev_partial_or_fallback);

    for (key, ddl_tbl) in ddl_state.tables {
        if final_tables.contains_key(&key) {
            continue;
        }
        let owner_live = match ddl_owners.get(&key) {
            Some(owner_idx) => entry_live_ok.get(owner_idx).copied().unwrap_or(false),
            None => all_live_healthy,
        };
        let source_state = if owner_live {
            "migration_only"
        } else {
            "ddl_fallback"
        };
        final_tables.insert(key, (ddl_tbl, source_state));
    }

    // 4. Compute reference file counts across non-excluded worktree code files from SQLite `blob_refs`.
    let table_names: Vec<String> = final_tables
        .values()
        .map(|(t, _)| t.table_name.clone())
        .collect();
    let ref_counts = count_table_references_from_store(cfg, store, &table_names)?;

    // 5. Build status summary string.
    let db_status = if cfg.raw.schemas.is_empty() {
        if ddl_events.is_empty() && final_tables.is_empty() {
            "not_configured".to_string()
        } else {
            "ddl_fallback".to_string()
        }
    } else if !allow_live_db {
        prev_db_status.unwrap_or_else(|| {
            if live_succeeded {
                "live".to_string()
            } else if saw_ddl_only {
                "ddl_only".to_string()
            } else {
                "ddl_fallback".to_string()
            }
        })
    } else if live_succeeded && warnings.is_empty() && !saw_ddl_only {
        "live".to_string()
    } else if live_succeeded {
        if warnings.is_empty() {
            "partial_live (mixed ddl_only)".to_string()
        } else {
            format!("partial_live (warn: {})", warnings.join("; "))
        }
    } else if live_attempted {
        format!("ddl_fallback (warn: {})", warnings.join("; "))
    } else if saw_ddl_only {
        "ddl_only".to_string()
    } else {
        "not_configured".to_string()
    };

    // 6. Persist atomically into SQLite & FTS5.
    let mut stats = SchemaSyncStats {
        db_status: db_status.clone(),
        tables_indexed: final_tables.len(),
        columns_indexed: 0,
        ddl_events_indexed: ddl_events.len(),
        migration_only_tables: 0,
        fallback_tables: 0,
        warnings,
    };

    let tx = store.conn().unchecked_transaction()?;
    tx.execute("DELETE FROM db_columns", [])?;
    tx.execute("DELETE FROM db_tables", [])?;
    tx.execute("DELETE FROM ddl_events", [])?;
    tx.execute(
        "DELETE FROM fts_all WHERE entity_kind IN ('db_table', 'db_col')",
        [],
    )?;

    for ev in &ddl_events {
        tx.execute(
            "INSERT INTO ddl_events (table_name, op_kind, source_path, ticket_id, commit_sha, event_date)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                ev.table_name,
                ev.op_kind,
                ev.source_path,
                ev.ticket_id,
                ev.commit_sha,
                ev.event_date,
            ],
        )?;
    }

    let mut ddl_summary_by_table: HashMap<String, Vec<String>> = HashMap::new();
    for ev in &ddl_events {
        ddl_summary_by_table
            .entry(ev.table_name.to_ascii_lowercase())
            .or_default()
            .push(format!("{}:{}", ev.op_kind, ev.source_path));
    }

    for (_key, (tbl, source_state)) in final_tables {
        if source_state == "migration_only" {
            stats.migration_only_tables += 1;
        } else if source_state == "ddl_fallback" {
            stats.fallback_tables += 1;
        }

        let role_label = cfg
            .classify_data_role(&tbl.table_name)
            .unwrap_or("")
            .to_string();
        let ref_file_count = *ref_counts
            .get(&tbl.table_name.to_ascii_lowercase())
            .unwrap_or(&0) as i64;
        let norm_schema_hash = compute_norm_schema_hash(&tbl);

        tx.execute(
            "INSERT INTO db_tables (table_name, role_label, source_state, table_comment, ref_file_count, norm_schema_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                tbl.table_name,
                role_label,
                source_state,
                tbl.table_comment,
                ref_file_count,
                norm_schema_hash,
            ],
        )?;

        let mut col_names_vec = Vec::with_capacity(tbl.columns.len());
        let mut col_body_parts = Vec::with_capacity(tbl.columns.len());

        for col in &tbl.columns {
            stats.columns_indexed += 1;
            let norm_col_hash = compute_norm_col_hash(col);
            tx.execute(
                "INSERT INTO db_columns
                 (table_name, ordinal_pos, column_name, column_type, is_nullable, key_kind, default_val, column_comment, norm_col_hash)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                rusqlite::params![
                    tbl.table_name,
                    col.ordinal_pos,
                    col.column_name,
                    col.column_type,
                    if col.is_nullable { 1i64 } else { 0i64 },
                    col.key_kind,
                    col.default_val,
                    col.column_comment,
                    norm_col_hash,
                ],
            )?;

            col_names_vec.push(col.column_name.clone());
            col_body_parts.push(format!(
                "{} {} {}",
                col.column_name, col.column_type, col.column_comment
            ));

            let col_entity_id = format!("{}.{}", tbl.table_name, col.column_name);
            let col_sym = format!("{} {} {}", tbl.table_name, col.column_name, col.column_type);
            let col_body = format!(
                "{}.{} {} {} {}",
                tbl.table_name, col.column_name, col.column_type, col.key_kind, col.column_comment
            );
            insert_fts_row_on_conn(
                &tx,
                &FtsEntry {
                    entity_kind: "db_col",
                    entity_id: &col_entity_id,
                    title: &col_entity_id,
                    alias: &col.column_name,
                    summary: &col.column_comment,
                    symbol: &col_sym,
                    body: &col_body,
                },
            )?;
        }

        let ddl_notes = ddl_summary_by_table
            .get(&tbl.table_name.to_ascii_lowercase())
            .map(|v| v.join(" "))
            .unwrap_or_default();
        let tbl_alias = if role_label.is_empty() {
            tbl.table_name.clone()
        } else {
            format!("{role_label} {}", tbl.table_name)
        };
        let tbl_symbols = col_names_vec.join(" ");
        let tbl_body = format!(
            "{} {} {} {}",
            tbl.table_name,
            tbl.table_comment,
            col_body_parts.join(" "),
            ddl_notes
        );
        insert_fts_row_on_conn(
            &tx,
            &FtsEntry {
                entity_kind: "db_table",
                entity_id: &tbl.table_name,
                title: &tbl.table_name,
                alias: &tbl_alias,
                summary: &tbl.table_comment,
                symbol: &tbl_symbols,
                body: &tbl_body,
            },
        )?;
    }

    if allow_live_db {
        let snapshot_json =
            serde_json::to_string(&live_by_schema).unwrap_or_else(|_| "{}".to_string());
        tx.execute(
            "INSERT INTO index_meta (key, value) VALUES ('live_schema_snapshot', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [&snapshot_json],
        )?;
    }

    tx.execute(
        "INSERT INTO index_meta (key, value) VALUES ('db_status', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [&db_status],
    )?;
    tx.commit()?;

    Ok(stats)
}

#[derive(Debug, Clone)]
struct FileCommitMeta {
    ticket_id: String,
    commit_sha: String,
    author_date: String,
}

fn load_sql_commit_metadata(
    store: &Store,
) -> Result<HashMap<String, FileCommitMeta>, SchemaIngestError> {
    let mut stmt = store.conn().prepare(
        "SELECT cf.file_path, c.ticket_id, c.commit_sha, c.author_date
         FROM commit_files cf
         JOIN commits c ON c.commit_sha = cf.commit_sha
         WHERE c.is_reachable = 1 AND lower(cf.file_path) LIKE '%.sql'
         ORDER BY c.author_date ASC",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                FileCommitMeta {
                    ticket_id: r.get(1)?,
                    commit_sha: r.get(2)?,
                    author_date: r.get(3)?,
                },
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut map = HashMap::new();
    for (fpath, meta) in rows {
        // Keep earliest creating/introducing commit or update; wait: latest commit touching the file or earliest?
        // Using `or_insert` keeps first introducing commit (e.g. migration introduction), which is ideal.
        map.entry(fpath).or_insert(meta);
    }
    Ok(map)
}

type CollectedDdlTuple = (DdlState, Vec<DdlEventRecord>, HashMap<String, usize>);

fn collect_ddl_state_and_events(
    cfg: &CompiledConfig,
    store: &Store,
    commit_lookup: &HashMap<String, FileCommitMeta>,
    warnings: &mut Vec<String>,
) -> Result<CollectedDdlTuple, SchemaIngestError> {
    let mut state = DdlState::default();
    let mut events = Vec::new();
    let mut ddl_owners: HashMap<String, usize> = HashMap::new();
    let mut seen_migration_files: BTreeSet<String> = BTreeSet::new();

    for (schema_idx, schema_cfg) in cfg.raw.schemas.iter().enumerate() {
        let Some(ref raw_dir) = schema_cfg.migrations_dir else {
            continue;
        };
        let Some(dir_norm) = sanitize_repo_rel_path(raw_dir) else {
            warnings.push(format!("skipped invalid migrations_dir `{raw_dir}`"));
            continue;
        };
        if dir_norm.is_empty() || cfg.is_excluded(&dir_norm) {
            continue;
        }
        let dir_abs = cfg.repo_root.join(&dir_norm);
        if !dir_abs.is_dir() {
            continue;
        }

        let mut sql_files = collect_safe_sql_files(cfg, &dir_norm)?;
        sql_files.sort();
        for rel_path in sql_files {
            if !seen_migration_files.insert(rel_path.clone()) {
                continue;
            }
            let Some((_, full_path)) = safe_resolve_worktree_path(cfg, &rel_path) else {
                continue;
            };
            let bytes = match fs::read(&full_path) {
                Ok(b) => b,
                Err(e) => {
                    warnings.push(format!("failed reading migration `{rel_path}`: {e}"));
                    continue;
                }
            };
            let sql_text = String::from_utf8_lossy(&bytes);
            let meta = commit_lookup.get(&rel_path);
            let ops = apply_sql_ddl(&sql_text, &mut state);
            for (table_name, op_kind) in ops {
                ddl_owners.insert(table_name.to_ascii_lowercase(), schema_idx);
                events.push(DdlEventRecord {
                    table_name,
                    op_kind,
                    source_path: rel_path.clone(),
                    ticket_id: meta.map(|m| m.ticket_id.clone()),
                    commit_sha: meta.map(|m| m.commit_sha.clone()),
                    event_date: meta.map(|m| m.author_date.clone()),
                });
            }
        }
    }

    // Also inspect reachable release SQL docs (`is_sql_doc = 1`) for `ddl_events` (avoid re-parsing already seen migrations).
    let mut stmt = store.conn().prepare(
        "SELECT cf.file_path, c.ticket_id, c.commit_sha, c.author_date
         FROM commit_files cf
         JOIN commits c ON c.commit_sha = cf.commit_sha
         WHERE c.is_reachable = 1 AND cf.is_sql_doc = 1 AND cf.change_type != 'D'
         ORDER BY c.author_date ASC, cf.file_path ASC",
    )?;
    let doc_sqls = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let no_migrations_dir = cfg.raw.schemas.iter().all(|s| s.migrations_dir.is_none());
    for (rel_path, ticket_id, commit_sha, event_date) in doc_sqls {
        let Some(norm) = sanitize_repo_rel_path(&rel_path) else {
            continue;
        };
        if cfg.is_excluded(&norm) || seen_migration_files.contains(&norm) {
            continue;
        }
        let sql_text =
            if let Ok(bytes) = git_cat_file_blob(&cfg.repo_root, &format!("{commit_sha}:{norm}")) {
                String::from_utf8_lossy(&bytes).into_owned()
            } else if let Some((_, full_path)) = safe_resolve_worktree_path(cfg, &norm) {
                match fs::read(&full_path) {
                    Ok(b) => String::from_utf8_lossy(&b).into_owned(),
                    Err(_) => continue,
                }
            } else {
                continue;
            };
        let ops = if no_migrations_dir {
            apply_sql_ddl(&sql_text, &mut state)
        } else {
            let mut scratch_state = state.clone();
            apply_sql_ddl(&sql_text, &mut scratch_state)
        };
        for (table_name, op_kind) in ops {
            events.push(DdlEventRecord {
                table_name,
                op_kind,
                source_path: norm.clone(),
                ticket_id: Some(ticket_id.clone()),
                commit_sha: Some(commit_sha.clone()),
                event_date: Some(event_date.clone()),
            });
        }
    }

    Ok((state, events, ddl_owners))
}

fn collect_safe_sql_entries(
    cfg: &CompiledConfig,
    rel_dir: &str,
) -> Result<Vec<WorktreeEntry>, SchemaIngestError> {
    let mut entries = walk_worktree_entries_in_subdir(cfg, rel_dir)
        .map_err(|e| SchemaIngestError::Io(e.to_string()))?;
    entries.retain(|entry| entry.rel_path.to_ascii_lowercase().ends_with(".sql"));
    Ok(entries)
}

fn collect_safe_sql_files(
    cfg: &CompiledConfig,
    rel_dir: &str,
) -> Result<Vec<String>, SchemaIngestError> {
    Ok(collect_safe_sql_entries(cfg, rel_dir)?
        .into_iter()
        .map(|entry| entry.rel_path)
        .collect())
}

fn match_dollar_quote_tag(chars: &[char], start: usize) -> Option<usize> {
    if start >= chars.len() || chars[start] != '$' {
        return None;
    }
    if start + 1 < chars.len() && chars[start + 1] == '$' {
        return Some(2);
    }
    let first = *chars.get(start + 1)?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let mut idx = start + 2;
    while idx < chars.len() {
        let ch = chars[idx];
        if ch == '$' {
            return Some(idx - start + 1);
        }
        if !(ch.is_ascii_alphanumeric() || ch == '_') {
            return None;
        }
        idx += 1;
    }
    None
}

fn match_dollar_quote_tag_str(s: &str, start: usize) -> Option<&str> {
    let rest = s.get(start..)?;
    let bytes = rest.as_bytes();
    if bytes.first().copied() != Some(b'$') {
        return None;
    }
    if bytes.get(1).copied() == Some(b'$') {
        return Some(&rest[..2]);
    }
    let first = *bytes.get(1)?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let mut idx = 2usize;
    while idx < bytes.len() {
        let b = bytes[idx];
        if b == b'$' {
            return Some(&rest[..=idx]);
        }
        if !(b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        idx += 1;
    }
    None
}

/// Strip SQL comments cleanly while preserving quoted strings, identifiers, and dollar-quoted blocks.
fn strip_sql_comments(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let chars: Vec<char> = sql.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut dollar_tag: Option<Vec<char>> = None;

    while i < n {
        if let Some(ref tag) = dollar_tag {
            if chars[i..].starts_with(tag.as_slice()) {
                out.extend(tag.iter());
                i += tag.len();
                dollar_tag = None;
            } else {
                out.push(chars[i]);
                i += 1;
            }
            continue;
        }
        let ch = chars[i];
        if in_single {
            out.push(ch);
            if ch == '\\' && i + 1 < n {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if ch == '\'' {
                if i + 1 < n && chars[i + 1] == '\'' {
                    out.push('\'');
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            out.push(ch);
            if ch == '"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_backtick {
            out.push(ch);
            if ch == '`' {
                in_backtick = false;
            }
            i += 1;
            continue;
        }

        if ch == '\'' {
            in_single = true;
            out.push(ch);
            i += 1;
        } else if ch == '"' {
            in_double = true;
            out.push(ch);
            i += 1;
        } else if ch == '`' {
            in_backtick = true;
            out.push(ch);
            i += 1;
        } else if ch == '$' {
            if let Some(tag_len) = match_dollar_quote_tag(&chars, i) {
                let tag: Vec<char> = chars[i..i + tag_len].to_vec();
                out.extend(tag.iter());
                i += tag_len;
                dollar_tag = Some(tag);
            } else {
                out.push(ch);
                i += 1;
            }
        } else if ch == '-' && i + 1 < n && chars[i + 1] == '-' {
            i += 2;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            out.push(' ');
        } else if ch == '#' {
            i += 1;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            out.push(' ');
        } else if ch == '/' && i + 1 < n && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < n && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(n);
            out.push(' ');
        } else {
            out.push(ch);
            i += 1;
        }
    }
    out
}

fn split_sql_statements(clean_sql: &str) -> Vec<String> {
    let mut stmts = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = clean_sql.chars().collect();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut dollar_tag: Option<Vec<char>> = None;

    while i < chars.len() {
        if let Some(ref tag) = dollar_tag {
            if chars[i..].starts_with(tag.as_slice()) {
                cur.extend(tag.iter());
                i += tag.len();
                dollar_tag = None;
            } else {
                cur.push(chars[i]);
                i += 1;
            }
            continue;
        }
        let ch = chars[i];
        if in_single {
            cur.push(ch);
            if ch == '\\' && i + 1 < chars.len() {
                cur.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if ch == '\'' {
                if i + 1 < chars.len() && chars[i + 1] == '\'' {
                    cur.push('\'');
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_double {
            cur.push(ch);
            if ch == '"' {
                in_double = false;
            }
        } else if in_backtick {
            cur.push(ch);
            if ch == '`' {
                in_backtick = false;
            }
        } else if ch == '\'' {
            in_single = true;
            cur.push(ch);
        } else if ch == '"' {
            in_double = true;
            cur.push(ch);
        } else if ch == '`' {
            in_backtick = true;
            cur.push(ch);
        } else if ch == '$' {
            if let Some(tag_len) = match_dollar_quote_tag(&chars, i) {
                let tag: Vec<char> = chars[i..i + tag_len].to_vec();
                cur.extend(tag.iter());
                i += tag_len;
                dollar_tag = Some(tag);
                continue;
            }
            cur.push(ch);
        } else if ch == ';' {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                stmts.push(trimmed.to_string());
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
        i += 1;
    }
    let tail = cur.trim();
    if !tail.is_empty() {
        stmts.push(tail.to_string());
    }
    stmts
}

fn unquote_ident(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_end_matches('(')
        .trim_end_matches(',')
        .trim();
    // Strip optional schema prefix like `public."users"` or `` `mydb`.`reward_points` ``
    let last_part = split_outside_quotes(trimmed, '.').pop().unwrap_or(trimmed);
    let t = last_part.trim();
    if t.len() >= 2
        && ((t.starts_with('`') && t.ends_with('`'))
            || (t.starts_with('"') && t.ends_with('"'))
            || (t.starts_with('[') && t.ends_with(']')))
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn split_outside_quotes(s: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;

    for (idx, ch) in s.char_indices() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else if in_double {
            if ch == '"' {
                in_double = false;
            }
        } else if in_backtick {
            if ch == '`' {
                in_backtick = false;
            }
        } else if ch == '\'' {
            in_single = true;
        } else if ch == '"' {
            in_double = true;
        } else if ch == '`' {
            in_backtick = true;
        } else if ch == sep {
            parts.push(&s[start..idx]);
            start = idx + ch.len_utf8();
        }
    }
    parts.push(&s[start..]);
    parts
}

fn split_top_level_commas(s: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut dollar_tag: Option<&str> = None;
    let mut escaped = false;
    let mut idx = 0usize;

    while idx < s.len() {
        if let Some(tag) = dollar_tag {
            if s[idx..].starts_with(tag) {
                idx += tag.len();
                dollar_tag = None;
            } else {
                let ch = s[idx..].chars().next().expect("valid char");
                idx += ch.len_utf8();
            }
            continue;
        }
        let ch = s[idx..].chars().next().expect("valid char");
        let ch_len = ch.len_utf8();
        if in_single {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '\'' {
                in_single = false;
            }
        } else if in_double {
            if ch == '"' {
                in_double = false;
            }
        } else if in_backtick {
            if ch == '`' {
                in_backtick = false;
            }
        } else {
            match ch {
                '\'' => {
                    in_single = true;
                    escaped = false;
                }
                '"' => in_double = true,
                '`' => in_backtick = true,
                '$' => {
                    if let Some(tag) = match_dollar_quote_tag_str(s, idx) {
                        dollar_tag = Some(tag);
                        idx += tag.len();
                        continue;
                    }
                }
                '(' => depth += 1,
                ')' => depth = (depth - 1).max(0),
                ',' if depth == 0 => {
                    let piece = s[start..idx].trim();
                    if !piece.is_empty() {
                        items.push(piece.to_string());
                    }
                    start = idx + 1;
                }
                _ => {}
            }
        }
        idx += ch_len;
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        items.push(tail.to_string());
    }
    items
}

fn find_matching_paren(s: &str, open_idx: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut dollar_tag: Option<&str> = None;
    let mut escaped = false;
    let mut idx = open_idx;

    while idx < s.len() {
        if let Some(tag) = dollar_tag {
            if s[idx..].starts_with(tag) {
                idx += tag.len();
                dollar_tag = None;
            } else {
                let ch = s[idx..].chars().next()?;
                idx += ch.len_utf8();
            }
            continue;
        }
        let ch = s[idx..].chars().next()?;
        let ch_len = ch.len_utf8();
        if in_single {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '\'' {
                in_single = false;
            }
        } else if in_double {
            if ch == '"' {
                in_double = false;
            }
        } else if in_backtick {
            if ch == '`' {
                in_backtick = false;
            }
        } else {
            match ch {
                '\'' => {
                    in_single = true;
                    escaped = false;
                }
                '"' => in_double = true,
                '`' => in_backtick = true,
                '$' => {
                    if let Some(tag) = match_dollar_quote_tag_str(s, idx) {
                        dollar_tag = Some(tag);
                        idx += tag.len();
                        continue;
                    }
                }
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(idx);
                    }
                }
                _ => {}
            }
        }
        idx += ch_len;
    }
    None
}

fn extract_quoted_comment(raw: &str) -> String {
    COMMENT_CLAUSE_RE
        .captures(raw)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().replace("''", "'").replace("\\'", "'"))
        .unwrap_or_default()
}

/// Apply all DDL statements in a SQL snippet to `state` and return `(table_name, op_kind)` events.
pub fn parse_and_apply_sql_ddl_for_test(sql: &str) -> (Vec<TableSpec>, Vec<(String, String)>) {
    let mut st = DdlState::default();
    let ops = apply_sql_ddl(sql, &mut st);
    (st.tables.into_values().collect(), ops)
}

fn apply_sql_ddl(sql: &str, state: &mut DdlState) -> Vec<(String, String)> {
    static CREATE_TABLE_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?is)^\s*CREATE\s+(?:OR\s+REPLACE\s+)?(?:TEMPORARY\s+)?TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?([^\s(]+)"#,
        )
        .expect("regex")
    });
    static ALTER_TABLE_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?is)^\s*ALTER\s+(?:IGNORE\s+)?TABLE\s+(?:IF\s+EXISTS\s+)?(?:ONLY\s+)?([^\s]+)\s+(.+)$"#,
        )
        .expect("regex")
    });
    static DROP_TABLE_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?is)^\s*DROP\s+(?:TEMPORARY\s+)?TABLE\s+(?:IF\s+EXISTS\s+)?(.+?)(?:\s+(?:CASCADE|RESTRICT))?$"#,
        )
        .expect("regex")
    });
    static RENAME_TABLE_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?is)^\s*RENAME\s+TABLE\s+(.+)$"#).expect("regex"));
    static RENAME_PAIR_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?is)^([^\s]+)\s+TO\s+([^\s]+)$"#).expect("regex"));
    static COMMENT_ON_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)^\s*COMMENT\s+ON\s+(TABLE|COLUMN)\s+([^\s]+)\s+IS\s+'((?:''|[^'])*)'"#)
            .expect("regex")
    });

    let clean = strip_sql_comments(sql);
    let stmts = split_sql_statements(&clean);
    let mut events = Vec::new();

    for stmt in stmts {
        let trimmed = stmt.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(caps) = CREATE_TABLE_RE.captures(trimmed) {
            let table_name = unquote_ident(&caps[1]);
            if table_name.is_empty() {
                continue;
            }
            events.push((table_name.clone(), "CREATE".to_string()));
            if let Some(open_pos) = trimmed.find('(') {
                if let Some(close_pos) = find_matching_paren(trimmed, open_pos) {
                    let body = &trimmed[open_pos + 1..close_pos];
                    let tail = &trimmed[close_pos + 1..];
                    let table_comment = extract_quoted_comment(tail);
                    let columns = parse_create_table_columns(body);
                    let key = table_name.to_ascii_lowercase();
                    state.tables.insert(
                        key,
                        TableSpec {
                            table_name,
                            table_comment,
                            columns,
                        },
                    );
                }
            }
        } else if let Some(caps) = ALTER_TABLE_RE.captures(trimmed) {
            let table_name = unquote_ident(&caps[1]);
            let rest = caps[2].trim();
            if table_name.is_empty() {
                continue;
            }
            let new_rename = apply_alter_clauses(&table_name, rest, state);
            if let Some(target_name) = new_rename {
                events.push((table_name, "RENAME".to_string()));
                events.push((target_name, "RENAME".to_string()));
            } else {
                events.push((table_name, "ALTER".to_string()));
            }
        } else if let Some(caps) = DROP_TABLE_RE.captures(trimmed) {
            for raw_t in split_top_level_commas(&caps[1]) {
                let first_tok = raw_t.split_whitespace().next().unwrap_or("");
                let tname = unquote_ident(first_tok);
                if !tname.is_empty() {
                    state.drop_table(&tname);
                    events.push((tname, "DROP".to_string()));
                }
            }
        } else if let Some(caps) = RENAME_TABLE_RE.captures(trimmed) {
            for pair in split_top_level_commas(&caps[1]) {
                if let Some(pc) = RENAME_PAIR_RE.captures(pair.trim()) {
                    let old_t = unquote_ident(&pc[1]);
                    let new_t = unquote_ident(&pc[2]);
                    if !old_t.is_empty() && !new_t.is_empty() {
                        state.rename_table(&old_t, &new_t);
                        events.push((old_t, "RENAME".to_string()));
                        events.push((new_t, "RENAME".to_string()));
                    }
                }
            }
        } else if let Some(caps) = COMMENT_ON_RE.captures(trimmed) {
            let kind = caps[1].to_ascii_uppercase();
            let target = caps[2].trim();
            let text = caps[3].replace("''", "'");
            if kind == "TABLE" {
                let tbl = unquote_ident(target);
                let spec = state.get_or_insert_empty(&tbl);
                spec.table_comment = text;
            } else if kind == "COLUMN" {
                let dot_parts = split_outside_quotes(target, '.');
                if dot_parts.len() >= 2 {
                    let col = unquote_ident(dot_parts[dot_parts.len() - 1]);
                    let tbl = unquote_ident(dot_parts[dot_parts.len() - 2]);
                    if let Some(spec) = state.tables.get_mut(&tbl.to_ascii_lowercase()) {
                        for c in &mut spec.columns {
                            if c.column_name.eq_ignore_ascii_case(&col) {
                                c.column_comment = text.clone();
                            }
                        }
                    }
                }
            }
        }
    }

    events
}

fn parse_create_table_columns(body: &str) -> Vec<ColumnSpec> {
    let mut columns: Vec<ColumnSpec> = Vec::new();
    let mut pk_cols: HashSet<String> = HashSet::new();
    let mut uniq_cols: HashSet<String> = HashSet::new();
    let mut mul_cols: HashSet<String> = HashSet::new();

    for item in split_top_level_commas(body) {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let upper = trimmed.to_ascii_uppercase();

        if upper.starts_with("PRIMARY KEY")
            || upper == "UNIQUE"
            || upper.starts_with("UNIQUE ")
            || upper.starts_with("UNIQUE\t")
            || upper.starts_with("UNIQUE(")
            || upper.starts_with("KEY ")
            || upper.starts_with("KEY(")
            || upper.starts_with("INDEX ")
            || upper.starts_with("INDEX(")
            || upper.starts_with("FULLTEXT ")
            || upper.starts_with("SPATIAL ")
            || upper.starts_with("CONSTRAINT ")
            || upper.starts_with("FOREIGN KEY")
            || upper.starts_with("CHECK ")
            || upper.starts_with("CHECK(")
        {
            if let Some(open) = trimmed.find('(') {
                if let Some(close) = find_matching_paren(trimmed, open) {
                    let cols_raw = &trimmed[open + 1..close];
                    let target_set = if upper.contains("PRIMARY KEY") {
                        &mut pk_cols
                    } else if upper.contains("UNIQUE") {
                        &mut uniq_cols
                    } else {
                        &mut mul_cols
                    };
                    for col_tok in split_top_level_commas(cols_raw) {
                        let col_ident = col_tok.split('(').next().unwrap_or("").trim();
                        let col_name = unquote_ident(col_ident).to_ascii_lowercase();
                        if !col_name.is_empty() {
                            target_set.insert(col_name);
                        }
                    }
                }
            }
            continue;
        }

        if let Some(mut col) = parse_column_definition(trimmed, (columns.len() + 1) as i64) {
            if col.key_kind == "PRI" {
                pk_cols.insert(col.column_name.to_ascii_lowercase());
            } else if col.key_kind == "UNI" {
                uniq_cols.insert(col.column_name.to_ascii_lowercase());
            }
            col.ordinal_pos = (columns.len() + 1) as i64;
            columns.push(col);
        }
    }

    for col in &mut columns {
        let key_l = col.column_name.to_ascii_lowercase();
        if pk_cols.contains(&key_l) {
            col.key_kind = "PRI".to_string();
            col.is_nullable = false;
        } else if uniq_cols.contains(&key_l) {
            col.key_kind = "UNI".to_string();
        } else if mul_cols.contains(&key_l) && col.key_kind.is_empty() {
            col.key_kind = "MUL".to_string();
        }
    }

    columns
}

fn parse_column_definition(def: &str, ordinal_pos: i64) -> Option<ColumnSpec> {
    let trimmed = def.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Parse first token (column name) preserving quotes
    let (col_raw, rest) = split_first_sql_token(trimmed)?;
    let column_name = unquote_ident(col_raw);
    if column_name.is_empty() {
        return None;
    }

    let comment = extract_quoted_comment(rest);
    let default_val = DEFAULT_CLAUSE_RE
        .captures(rest)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string());

    let rest_upper = rest.to_ascii_uppercase();
    let is_primary = rest_upper.contains("PRIMARY KEY");
    let is_unique = !is_primary && rest_upper.contains("UNIQUE");
    let is_nullable = !is_primary && !rest_upper.contains("NOT NULL");
    let key_kind = if is_primary {
        "PRI".to_string()
    } else if is_unique {
        "UNI".to_string()
    } else {
        String::new()
    };

    let column_type = extract_column_type(rest);

    Some(ColumnSpec {
        ordinal_pos,
        column_name,
        column_type,
        is_nullable,
        key_kind,
        default_val,
        column_comment: comment,
    })
}

fn split_first_sql_token(s: &str) -> Option<(&str, &str)> {
    let trimmed = s.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let first = trimmed.chars().next()?;
    let end_quote = match first {
        '`' => Some('`'),
        '"' => Some('"'),
        '[' => Some(']'),
        _ => None,
    };
    if let Some(close_q) = end_quote {
        if let Some(rel_end) = trimmed[1..].find(close_q) {
            let end_idx = 1 + rel_end + close_q.len_utf8();
            return Some((&trimmed[..end_idx], trimmed[end_idx..].trim_start()));
        }
    }
    if let Some(ws_idx) = trimmed.find(char::is_whitespace) {
        Some((&trimmed[..ws_idx], trimmed[ws_idx..].trim_start()))
    } else {
        Some((trimmed, ""))
    }
}

fn next_token_is_ascii_word(chars: &[char], mut idx: usize, expected_upper: &str) -> bool {
    while idx < chars.len() && chars[idx].is_whitespace() {
        idx += 1;
    }
    let start = idx;
    while idx < chars.len() && (chars[idx].is_ascii_alphanumeric() || chars[idx] == '_') {
        idx += 1;
    }
    if idx == start {
        return false;
    }
    let tok: String = chars[start..idx].iter().collect();
    tok.eq_ignore_ascii_case(expected_upper)
}

fn extract_column_type(rest: &str) -> String {
    // Capture tokens up to column constraint/attribute keywords outside parentheses.
    const CONSTRAINT_KWS: &[&str] = &[
        "NOT",
        "NULL",
        "DEFAULT",
        "AUTO_INCREMENT",
        "AUTOINCREMENT",
        "PRIMARY",
        "UNIQUE",
        "KEY",
        "COMMENT",
        "CHECK",
        "REFERENCES",
        "COLLATE",
        "CHARSET",
        "GENERATED",
        "AS",
        "ON",
        "CONSTRAINT",
        "AFTER",
        "FIRST",
        "USING",
    ];

    let mut type_parts: Vec<String> = Vec::new();
    let chars: Vec<char> = rest.chars().collect();
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut cur = String::new();
    let mut in_single = false;

    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            cur.push(ch);
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '\'' => {
                    in_single = true;
                    cur.push(ch);
                }
                '(' => {
                    depth += 1;
                    cur.push(ch);
                }
                ')' => {
                    depth = (depth - 1).max(0);
                    cur.push(ch);
                }
                c if c.is_whitespace() && depth == 0 => {
                    if !cur.is_empty() {
                        let up = cur.to_ascii_uppercase();
                        if CONSTRAINT_KWS.contains(&up.as_str())
                            || (up == "CHARACTER" && next_token_is_ascii_word(&chars, i, "SET"))
                        {
                            cur.clear();
                            break;
                        }
                        type_parts.push(cur.clone());
                        cur.clear();
                    }
                }
                _ => cur.push(ch),
            }
        }
        i += 1;
    }
    if !cur.is_empty() {
        let up = cur.to_ascii_uppercase();
        if !CONSTRAINT_KWS.contains(&up.as_str())
            && !(up == "CHARACTER" && next_token_is_ascii_word(&chars, i, "SET"))
        {
            type_parts.push(cur);
        }
    }
    if type_parts.is_empty() {
        "TEXT".to_string()
    } else {
        type_parts.join(" ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ColumnPosition {
    Append,
    First,
    After(String),
}

fn tokenize_top_level_sql(s: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let len = s.len();

    while i < len {
        while i < len {
            let ch = s[i..].chars().next().expect("valid char");
            if ch.is_whitespace() {
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        if i >= len {
            break;
        }

        let start = i;
        let mut depth = 0i32;
        let mut in_single = false;
        let mut in_double = false;
        let mut in_backtick = false;
        let mut dollar_tag: Option<&str> = None;

        while i < len {
            if let Some(tag) = dollar_tag {
                if s[i..].starts_with(tag) {
                    i += tag.len();
                    dollar_tag = None;
                } else {
                    let ch = s[i..].chars().next().expect("valid char");
                    i += ch.len_utf8();
                }
                continue;
            }
            let ch = s[i..].chars().next().expect("valid char");
            let ch_len = ch.len_utf8();
            if in_single {
                if ch == '\\' {
                    i += ch_len;
                    if i < len {
                        let next = s[i..].chars().next().expect("valid char");
                        i += next.len_utf8();
                    }
                    continue;
                }
                if ch == '\'' {
                    if i + 1 < len && s.as_bytes()[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    in_single = false;
                }
                i += ch_len;
            } else if in_double {
                if ch == '"' {
                    in_double = false;
                }
                i += ch_len;
            } else if in_backtick {
                if ch == '`' {
                    in_backtick = false;
                }
                i += ch_len;
            } else {
                match ch {
                    '\'' => {
                        in_single = true;
                        i += ch_len;
                    }
                    '"' => {
                        in_double = true;
                        i += ch_len;
                    }
                    '`' => {
                        in_backtick = true;
                        i += ch_len;
                    }
                    '$' => {
                        if let Some(tag) = match_dollar_quote_tag_str(s, i) {
                            dollar_tag = Some(tag);
                            i += tag.len();
                        } else {
                            i += ch_len;
                        }
                    }
                    '(' => {
                        depth += 1;
                        i += ch_len;
                    }
                    ')' => {
                        depth = (depth - 1).max(0);
                        i += ch_len;
                    }
                    c if c.is_whitespace() && depth == 0 => break,
                    _ => i += ch_len,
                }
            }
        }

        if i > start {
            tokens.push(&s[start..i]);
        }
    }

    tokens
}

fn extract_column_position(rest_after_col_name: &str) -> ColumnPosition {
    let tokens = tokenize_top_level_sql(rest_after_col_name);
    if tokens.len() >= 2 && tokens[tokens.len() - 2].eq_ignore_ascii_case("AFTER") {
        let raw_target = tokens[tokens.len() - 1];
        if !raw_target.starts_with('\'') {
            let target = unquote_ident(raw_target);
            if !target.is_empty() {
                return ColumnPosition::After(target);
            }
        }
    }
    if tokens
        .last()
        .is_some_and(|tok| tok.eq_ignore_ascii_case("FIRST"))
    {
        return ColumnPosition::First;
    }
    ColumnPosition::Append
}

fn renumber_ordinals(columns: &mut [ColumnSpec]) {
    for (idx, col) in columns.iter_mut().enumerate() {
        col.ordinal_pos = (idx + 1) as i64;
    }
}

fn reposition_column(columns: &mut Vec<ColumnSpec>, col_idx: usize, pos: &ColumnPosition) {
    if col_idx >= columns.len() {
        return;
    }
    match pos {
        ColumnPosition::Append => {}
        ColumnPosition::First => {
            if col_idx != 0 {
                let col = columns.remove(col_idx);
                columns.insert(0, col);
            }
        }
        ColumnPosition::After(target) => {
            if columns[col_idx].column_name.eq_ignore_ascii_case(target) {
                return;
            }
            if columns
                .iter()
                .any(|c| c.column_name.eq_ignore_ascii_case(target))
            {
                let col = columns.remove(col_idx);
                if let Some(target_idx) = columns
                    .iter()
                    .position(|c| c.column_name.eq_ignore_ascii_case(target))
                {
                    columns.insert(target_idx + 1, col);
                } else {
                    columns.push(col);
                }
            }
        }
    }
    renumber_ordinals(columns);
}

fn apply_alter_clauses(table_name: &str, rest: &str, state: &mut DdlState) -> Option<String> {
    static ADD_COL_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)^ADD\s+(?:COLUMN\s+)?(?:IF\s+NOT\s+EXISTS\s+)?(.+)$").expect("regex")
    });
    static DROP_COL_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)^DROP\s+(?:COLUMN\s+)?(?:IF\s+EXISTS\s+)?([^\s,]+)").expect("regex")
    });
    static MODIFY_COL_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)^MODIFY\s+(?:COLUMN\s+)?(.+)$").expect("regex"));
    static CHANGE_COL_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)^CHANGE\s+(?:COLUMN\s+)?([^\s]+)\s+(.+)$").expect("regex")
    });
    static ALTER_COL_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)^ALTER\s+(?:COLUMN\s+)?(.+)$").expect("regex"));
    static PG_SET_TYPE_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)^(?:SET\s+DATA\s+)?TYPE\s+(.+)$").expect("regex"));
    static PG_SET_NOT_NULL_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)^SET\s+NOT\s+NULL\b").expect("regex"));
    static PG_DROP_NOT_NULL_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)^DROP\s+NOT\s+NULL\b").expect("regex"));
    static PG_SET_DEFAULT_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)^SET\s+DEFAULT\s+(.+)$").expect("regex"));
    static PG_DROP_DEFAULT_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)^DROP\s+DEFAULT\b").expect("regex"));
    static RENAME_COL_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)^RENAME\s+COLUMN\s+([^\s]+)\s+TO\s+([^\s]+)").expect("regex")
    });
    static RENAME_TBL_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)^RENAME\s+(?:TO|AS)\s+([^\s]+)").expect("regex"));

    let mut current_table = table_name.to_string();
    let mut renamed_to = None;

    for clause in split_top_level_commas(rest) {
        let ctrim = clause.trim();
        if ctrim.is_empty() {
            continue;
        }
        let cup = ctrim.to_ascii_uppercase();

        if let Some(rc) = RENAME_TBL_RE.captures(ctrim) {
            let new_t = unquote_ident(&rc[1]);
            if !new_t.is_empty() {
                state.rename_table(&current_table, &new_t);
                current_table = new_t.clone();
                renamed_to = Some(new_t);
            }
            continue;
        }

        if let Some(rc) = RENAME_COL_RE.captures(ctrim) {
            let old_c = unquote_ident(&rc[1]);
            let new_c = unquote_ident(&rc[2]);
            let tbl = state.get_or_insert_empty(&current_table);
            for col in &mut tbl.columns {
                if col.column_name.eq_ignore_ascii_case(&old_c) {
                    col.column_name = new_c.clone();
                }
            }
            continue;
        }

        if cup.starts_with("ADD PRIMARY KEY") {
            if let Some(open) = ctrim.find('(') {
                if let Some(close) = find_matching_paren(ctrim, open) {
                    let tbl = state.get_or_insert_empty(&current_table);
                    for cn in split_top_level_commas(&ctrim[open + 1..close]) {
                        let ident = unquote_ident(cn.split('(').next().unwrap_or(""));
                        for col in &mut tbl.columns {
                            if col.column_name.eq_ignore_ascii_case(&ident) {
                                col.key_kind = "PRI".to_string();
                                col.is_nullable = false;
                            }
                        }
                    }
                }
            }
            continue;
        }

        if cup.starts_with("ADD UNIQUE")
            || cup.starts_with("ADD INDEX")
            || cup.starts_with("ADD KEY")
            || cup.starts_with("ADD CONSTRAINT")
        {
            continue;
        }

        if let Some(ac) = ADD_COL_RE.captures(ctrim) {
            let def_body = ac[1].trim();
            let pos = split_first_sql_token(def_body)
                .map(|(_, after_name)| extract_column_position(after_name))
                .unwrap_or(ColumnPosition::Append);
            let tbl = state.get_or_insert_empty(&current_table);
            if let Some(new_col) = parse_column_definition(def_body, (tbl.columns.len() + 1) as i64)
            {
                if !tbl
                    .columns
                    .iter()
                    .any(|c| c.column_name.eq_ignore_ascii_case(&new_col.column_name))
                {
                    tbl.columns.push(new_col);
                    let new_idx = tbl.columns.len() - 1;
                    reposition_column(&mut tbl.columns, new_idx, &pos);
                    renumber_ordinals(&mut tbl.columns);
                }
            }
            continue;
        }

        if cup.starts_with("DROP PRIMARY")
            || cup.starts_with("DROP INDEX")
            || cup.starts_with("DROP KEY")
            || cup.starts_with("DROP FOREIGN")
            || cup.starts_with("DROP CONSTRAINT")
        {
            continue;
        }

        if let Some(dc) = DROP_COL_RE.captures(ctrim) {
            let col_name = unquote_ident(&dc[1]);
            let tbl = state.get_or_insert_empty(&current_table);
            tbl.columns
                .retain(|c| !c.column_name.eq_ignore_ascii_case(&col_name));
            renumber_ordinals(&mut tbl.columns);
            continue;
        }

        if let Some(mc) = MODIFY_COL_RE.captures(ctrim) {
            let def_body = mc[1].trim();
            let pos = split_first_sql_token(def_body)
                .map(|(_, after_name)| extract_column_position(after_name))
                .unwrap_or(ColumnPosition::Append);
            let tbl = state.get_or_insert_empty(&current_table);
            if let Some(upd) = parse_column_definition(def_body, 1) {
                if let Some(pos_idx) = tbl
                    .columns
                    .iter()
                    .position(|c| c.column_name.eq_ignore_ascii_case(&upd.column_name))
                {
                    let c = &mut tbl.columns[pos_idx];
                    c.column_type = upd.column_type.clone();
                    c.is_nullable = upd.is_nullable;
                    if upd.default_val.is_some() {
                        c.default_val = upd.default_val.clone();
                    }
                    if !upd.column_comment.is_empty() {
                        c.column_comment = upd.column_comment.clone();
                    }
                    reposition_column(&mut tbl.columns, pos_idx, &pos);
                }
            }
            continue;
        }

        if let Some(cc) = CHANGE_COL_RE.captures(ctrim) {
            let old_c = unquote_ident(&cc[1]);
            let new_def = cc[2].trim();
            let pos = split_first_sql_token(new_def)
                .map(|(_, after_name)| extract_column_position(after_name))
                .unwrap_or(ColumnPosition::Append);
            let tbl = state.get_or_insert_empty(&current_table);
            if let Some(upd) = parse_column_definition(new_def, 1) {
                if let Some(pos_idx) = tbl
                    .columns
                    .iter()
                    .position(|c| c.column_name.eq_ignore_ascii_case(&old_c))
                {
                    let c = &mut tbl.columns[pos_idx];
                    c.column_name = upd.column_name.clone();
                    c.column_type = upd.column_type.clone();
                    c.is_nullable = upd.is_nullable;
                    c.default_val = upd.default_val.clone();
                    if !upd.column_comment.is_empty() {
                        c.column_comment = upd.column_comment.clone();
                    }
                    reposition_column(&mut tbl.columns, pos_idx, &pos);
                }
            }
            continue;
        }

        static ALTER_CONSTRAINT_RE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?is)^ALTER\s+CONSTRAINT\b").expect("regex"));
        if ALTER_CONSTRAINT_RE.is_match(ctrim) {
            continue;
        }

        if let Some(ac) = ALTER_COL_RE.captures(ctrim) {
            if let Some((col_raw, action_rest)) = split_first_sql_token(ac[1].trim()) {
                let col_name = unquote_ident(col_raw);
                let action = action_rest.trim();
                let tbl = state.get_or_insert_empty(&current_table);
                for c in &mut tbl.columns {
                    if !c.column_name.eq_ignore_ascii_case(&col_name) {
                        continue;
                    }
                    if let Some(tc) = PG_SET_TYPE_RE.captures(action) {
                        c.column_type = extract_column_type(&tc[1]);
                    } else if PG_SET_NOT_NULL_RE.is_match(action) {
                        c.is_nullable = false;
                    } else if PG_DROP_NOT_NULL_RE.is_match(action) {
                        c.is_nullable = true;
                    } else if let Some(dc) = PG_SET_DEFAULT_RE.captures(action) {
                        let expr = dc[1].trim();
                        if !expr.is_empty() {
                            c.default_val = Some(expr.to_string());
                        }
                    } else if PG_DROP_DEFAULT_RE.is_match(action) {
                        c.default_val = None;
                    }
                }
            }
            continue;
        }

        if cup.starts_with("COMMENT") {
            let comment = extract_quoted_comment(ctrim);
            if !comment.is_empty() {
                let tbl = state.get_or_insert_empty(&current_table);
                tbl.table_comment = comment;
            }
        }
    }

    renamed_to
}

fn fetch_live_schema(
    cfg: &CompiledConfig,
    schema_cfg: &SchemaConfig,
) -> Result<Vec<TableSpec>, String> {
    let driver = schema_cfg.driver.trim().to_ascii_lowercase();
    let dsn_var = schema_cfg
        .dsn_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("schema driver `{driver}` missing dsn_env; using DDL fallback"))?;

    let dsn = env::var(dsn_var)
        .map_err(|_| format!("env `{dsn_var}` not set for `{driver}`; using DDL fallback"))?;
    let dsn = dsn.trim().to_string();
    if dsn.is_empty() {
        return Err(format!(
            "env `{dsn_var}` is empty for `{driver}`; using DDL fallback"
        ));
    }

    match driver.as_str() {
        "mysql" => fetch_live_mysql(&dsn),
        "postgres" => fetch_live_postgres(&dsn),
        "sqlite" => fetch_live_sqlite(cfg, &dsn),
        other => Err(format!(
            "unsupported schema driver `{other}`; using DDL fallback"
        )),
    }
}

fn mysql_val_to_string(v: mysql::Value) -> Option<String> {
    match v {
        mysql::Value::NULL => None,
        mysql::Value::Bytes(b) => Some(String::from_utf8_lossy(&b).into_owned()),
        mysql::Value::Int(i) => Some(i.to_string()),
        mysql::Value::UInt(u) => Some(u.to_string()),
        mysql::Value::Float(f) => Some(f.to_string()),
        mysql::Value::Double(d) => Some(d.to_string()),
        _ => None,
    }
}

fn fetch_live_mysql(dsn: &str) -> Result<Vec<TableSpec>, String> {
    let opts = mysql::Opts::from_url(dsn).map_err(|e| format!("invalid MySQL DSN: {e}"))?;
    let builder = mysql::OptsBuilder::from_opts(opts)
        .tcp_connect_timeout(Some(Duration::from_secs(2)))
        .read_timeout(Some(Duration::from_secs(2)))
        .write_timeout(Some(Duration::from_secs(2)));
    let mut conn = mysql::Conn::new(builder)
        .map_err(|e| format!("MySQL offline ({e}); using DDL fallback"))?;

    let table_rows: Vec<mysql::Row> = conn
        .query(
            "SELECT TABLE_NAME, COALESCE(TABLE_COMMENT, '')
             FROM information_schema.TABLES
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE'
             ORDER BY TABLE_NAME",
        )
        .map_err(|e| format!("MySQL TABLES query failed: {e}"))?;

    let mut tables_map: BTreeMap<String, TableSpec> = BTreeMap::new();
    for row in table_rows {
        let name = row
            .get::<mysql::Value, _>(0)
            .and_then(mysql_val_to_string)
            .unwrap_or_default();
        let comment = row
            .get::<mysql::Value, _>(1)
            .and_then(mysql_val_to_string)
            .unwrap_or_default();
        if !name.is_empty() {
            tables_map.insert(
                name.to_ascii_lowercase(),
                TableSpec {
                    table_name: name,
                    table_comment: comment,
                    columns: Vec::new(),
                },
            );
        }
    }

    let col_rows: Vec<mysql::Row> = conn
        .query(
            "SELECT TABLE_NAME, CAST(ORDINAL_POSITION AS SIGNED), COLUMN_NAME,
                    CAST(COLUMN_TYPE AS CHAR), IS_NULLABLE, COALESCE(COLUMN_KEY, ''),
                    CAST(COLUMN_DEFAULT AS CHAR), COALESCE(COLUMN_COMMENT, '')
             FROM information_schema.COLUMNS
             WHERE TABLE_SCHEMA = DATABASE()
             ORDER BY TABLE_NAME, ORDINAL_POSITION",
        )
        .map_err(|e| format!("MySQL COLUMNS query failed: {e}"))?;

    for row in col_rows {
        let tbl_name = row
            .get::<mysql::Value, _>(0)
            .and_then(mysql_val_to_string)
            .unwrap_or_default();
        let ord = row.get::<i64, _>(1).unwrap_or(0);
        let col_name = row
            .get::<mysql::Value, _>(2)
            .and_then(mysql_val_to_string)
            .unwrap_or_default();
        let col_type = row
            .get::<mysql::Value, _>(3)
            .and_then(mysql_val_to_string)
            .unwrap_or_else(|| "TEXT".to_string());
        let is_nullable_str = row
            .get::<mysql::Value, _>(4)
            .and_then(mysql_val_to_string)
            .unwrap_or_else(|| "YES".to_string());
        let key_kind = row
            .get::<mysql::Value, _>(5)
            .and_then(mysql_val_to_string)
            .unwrap_or_default();
        let default_val = row.get::<mysql::Value, _>(6).and_then(mysql_val_to_string);
        let comment = row
            .get::<mysql::Value, _>(7)
            .and_then(mysql_val_to_string)
            .unwrap_or_default();

        if let Some(tbl) = tables_map.get_mut(&tbl_name.to_ascii_lowercase()) {
            tbl.columns.push(ColumnSpec {
                ordinal_pos: ord,
                column_name: col_name,
                column_type: col_type,
                is_nullable: !is_nullable_str.eq_ignore_ascii_case("NO"),
                key_kind,
                default_val,
                column_comment: comment,
            });
        }
    }

    Ok(tables_map.into_values().collect())
}

pub const PG_COLUMNS_METADATA_SQL: &str = "\
SELECT c.table_name::text,
       c.ordinal_position::bigint,
       c.column_name::text,
       COALESCE(pg_catalog.format_type(a.atttypid, a.atttypmod), c.data_type)::text,
       c.is_nullable::text,
       c.column_default::text,
       COALESCE(pg_catalog.col_description(cls.oid, COALESCE(a.attnum::int, c.ordinal_position::int)), '')::text
FROM information_schema.columns c
LEFT JOIN pg_catalog.pg_namespace n ON n.nspname = c.table_schema
LEFT JOIN pg_catalog.pg_class cls ON cls.relnamespace = n.oid AND cls.relname = c.table_name
LEFT JOIN pg_catalog.pg_attribute a
  ON a.attrelid = cls.oid
 AND a.attname = c.column_name
 AND a.attnum > 0
 AND NOT a.attisdropped
WHERE c.table_schema = COALESCE(current_schema(), 'public')
ORDER BY c.table_name, c.ordinal_position";

fn map_unsupported_libpq_sslmode(val: &str) -> Option<&'static str> {
    match val.trim().to_ascii_lowercase().as_str() {
        "verify-full" | "verify-ca" => Some("require"),
        "allow" => Some("prefer"),
        _ => None,
    }
}

fn normalize_postgres_dsn_sslmode(dsn: &str) -> Option<String> {
    let trimmed = dsn.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("postgres://") || lower.starts_with("postgresql://") {
        let (before_frag, frag_opt) = match trimmed.split_once('#') {
            Some((b, f)) => (b, Some(f)),
            None => (trimmed, None),
        };
        let (base, query) = before_frag.split_once('?')?;
        let mut changed = false;
        let mut pairs = Vec::new();
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k.eq_ignore_ascii_case("sslmode") {
                    let v_lower = v.trim().to_ascii_lowercase();
                    let target =
                        map_unsupported_libpq_sslmode(&v_lower).unwrap_or(match v_lower.as_str() {
                            "disable" => "disable",
                            "prefer" => "prefer",
                            "require" => "require",
                            _ => "",
                        });
                    if !target.is_empty() && (k != "sslmode" || target != v) {
                        pairs.push(format!("sslmode={target}"));
                        changed = true;
                        continue;
                    }
                }
            }
            pairs.push(pair.to_string());
        }
        if !changed {
            return None;
        }
        let mut rebuilt = format!("{base}?{}", pairs.join("&"));
        if let Some(frag) = frag_opt {
            rebuilt.push('#');
            rebuilt.push_str(frag);
        }
        return Some(rebuilt);
    }

    // Key-value libpq format: `key = value` (optional whitespace around `=`, single-quoted values).
    let bytes = trimmed.as_bytes();
    let len = trimmed.len();
    let mut pos = 0usize;
    let mut out = String::with_capacity(len);
    let mut last_copied = 0usize;
    let mut changed = false;

    while pos < len {
        while pos < len {
            let ch = trimmed[pos..].chars().next().expect("valid char");
            if ch.is_whitespace() {
                pos += ch.len_utf8();
            } else {
                break;
            }
        }
        if pos >= len {
            break;
        }
        let pair_start = pos;

        let key_start = pos;
        while pos < len {
            let ch = trimmed[pos..].chars().next().expect("valid char");
            if ch == '=' || ch.is_whitespace() {
                break;
            }
            pos += ch.len_utf8();
        }
        let key = &trimmed[key_start..pos];

        while pos < len {
            let ch = trimmed[pos..].chars().next().expect("valid char");
            if ch.is_whitespace() {
                pos += ch.len_utf8();
            } else {
                break;
            }
        }
        if pos >= len || bytes[pos] != b'=' {
            break;
        }
        pos += 1;

        while pos < len {
            let ch = trimmed[pos..].chars().next().expect("valid char");
            if ch.is_whitespace() {
                pos += ch.len_utf8();
            } else {
                break;
            }
        }

        let raw_val_start = pos;
        if pos < len && bytes[pos] == b'\'' {
            pos += 1;
            let mut esc = false;
            while pos < len {
                let ch = trimmed[pos..].chars().next().expect("valid char");
                pos += ch.len_utf8();
                if esc {
                    esc = false;
                } else if ch == '\\' {
                    esc = true;
                } else if ch == '\'' {
                    break;
                }
            }
        } else {
            while pos < len {
                let ch = trimmed[pos..].chars().next().expect("valid char");
                if ch.is_whitespace() {
                    break;
                }
                pos += ch.len_utf8();
            }
        }
        let raw_val = &trimmed[raw_val_start..pos];

        if key.eq_ignore_ascii_case("sslmode") {
            let unquoted = raw_val
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
                .unwrap_or(raw_val);
            let v_lower = unquoted.trim().to_ascii_lowercase();
            let mapped =
                map_unsupported_libpq_sslmode(&v_lower).unwrap_or(match v_lower.as_str() {
                    "disable" => "disable",
                    "prefer" => "prefer",
                    "require" => "require",
                    _ => "",
                });
            if !mapped.is_empty()
                && (key != "sslmode" || raw_val != mapped || raw_val_start != key_start + 8)
            {
                out.push_str(&trimmed[last_copied..pair_start]);
                out.push_str("sslmode=");
                out.push_str(mapped);
                last_copied = pos;
                changed = true;
            }
        }
    }

    if changed {
        out.push_str(&trimmed[last_copied..]);
        Some(out)
    } else {
        None
    }
}

fn prepare_postgres_config(dsn: &str) -> Result<postgres::Config, String> {
    let mut pg_cfg = match postgres::Config::from_str(dsn) {
        Ok(cfg) => cfg,
        Err(orig_err) => {
            if let Some(normalized) = normalize_postgres_dsn_sslmode(dsn) {
                postgres::Config::from_str(&normalized)
                    .map_err(|_| format!("invalid PostgreSQL DSN: {orig_err}"))?
            } else {
                return Err(format!("invalid PostgreSQL DSN: {orig_err}"));
            }
        }
    };
    pg_cfg.connect_timeout(Duration::from_secs(2));
    Ok(pg_cfg)
}

fn build_postgres_rustls_connector(
    direct_alpn: bool,
) -> Result<tokio_postgres_rustls::MakeRustlsConnect, String> {
    let mut roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let native = rustls_native_certs::load_native_certs();
    let _ = roots.add_parsable_certificates(native.certs);

    // Explicit ring provider avoids global install_default state and heavy C/CMake TLS build deps;
    // rustls 0.23.48+ marks ring::default_provider deprecated solely for lacking post-quantum ML-KEM.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS protocol config error: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    if direct_alpn {
        tls_cfg.alpn_protocols = vec![b"postgresql".to_vec()];
    }
    Ok(tokio_postgres_rustls::MakeRustlsConnect::new(tls_cfg))
}

/// Exposed for unit testing PostgreSQL DSN SSL mode normalization without a live database.
pub fn prepare_postgres_config_for_test(dsn: &str) -> Result<String, String> {
    let cfg = prepare_postgres_config(dsn)?;
    let mode = match cfg.get_ssl_mode() {
        SslMode::Disable => "disable",
        SslMode::Prefer => "prefer",
        SslMode::Require => "require",
        _ => "other",
    };
    Ok(mode.to_string())
}

/// Exposed for validating pure-Rust `rustls` connector initialization without a live database.
pub fn validate_postgres_tls_connector_for_test(direct_alpn: bool) -> Result<(), String> {
    let _ = build_postgres_rustls_connector(direct_alpn)?;
    Ok(())
}

fn fetch_live_postgres(dsn: &str) -> Result<Vec<TableSpec>, String> {
    let pg_cfg = prepare_postgres_config(dsn)?;

    let mut client = match pg_cfg.get_ssl_mode() {
        SslMode::Disable => pg_cfg.connect(postgres::NoTls),
        _ => {
            let direct_alpn = matches!(pg_cfg.get_ssl_negotiation(), SslNegotiation::Direct);
            let tls = build_postgres_rustls_connector(direct_alpn)
                .map_err(|e| format!("PostgreSQL TLS init failed ({e}); using DDL fallback"))?;
            pg_cfg.connect(tls)
        }
    }
    .map_err(|e| format!("PostgreSQL offline ({e}); using DDL fallback"))?;
    let _ = client.batch_execute("SET statement_timeout = 2000");

    let table_rows = client
        .query(
            "SELECT t.table_name::text,
                    COALESCE(pg_catalog.obj_description(c.oid, 'pg_class'), '')::text
             FROM information_schema.tables t
             LEFT JOIN pg_catalog.pg_namespace n ON n.nspname = t.table_schema
             LEFT JOIN pg_catalog.pg_class c ON c.relnamespace = n.oid AND c.relname = t.table_name
             WHERE t.table_schema = COALESCE(current_schema(), 'public')
               AND t.table_type = 'BASE TABLE'
             ORDER BY t.table_name",
            &[],
        )
        .map_err(|e| format!("PostgreSQL tables query failed: {e}"))?;

    let mut tables_map: BTreeMap<String, TableSpec> = BTreeMap::new();
    for row in table_rows {
        let Ok(name) = row.try_get::<_, String>(0) else {
            continue;
        };
        let comment: String = row.try_get(1).unwrap_or_default();
        tables_map.insert(
            name.to_ascii_lowercase(),
            TableSpec {
                table_name: name,
                table_comment: comment,
                columns: Vec::new(),
            },
        );
    }

    // Collect key constraints (`PRIMARY KEY` -> PRI, `UNIQUE` -> UNI) and non-unique indexes (`MUL`).
    let mut key_map: HashMap<(String, String), String> = HashMap::new();
    if let Ok(mul_rows) = client.query(
        "SELECT t.relname::text, a.attname::text
         FROM pg_catalog.pg_index ix
         JOIN pg_catalog.pg_class t ON t.oid = ix.indrelid
         JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace
         JOIN pg_catalog.pg_attribute a ON a.attrelid = t.oid AND a.attnum = ANY(ix.indkey)
         WHERE n.nspname = COALESCE(current_schema(), 'public')
           AND NOT ix.indisprimary
           AND NOT ix.indisunique
           AND a.attnum > 0",
        &[],
    ) {
        for row in mul_rows {
            if let (Ok(tbl), Ok(col)) = (row.try_get::<_, String>(0), row.try_get::<_, String>(1)) {
                key_map
                    .entry((tbl.to_ascii_lowercase(), col.to_ascii_lowercase()))
                    .or_insert_with(|| "MUL".to_string());
            }
        }
    }

    let key_rows = client
        .query(
            "SELECT tc.table_name::text, kcu.column_name::text, tc.constraint_type::text
             FROM information_schema.table_constraints tc
             JOIN information_schema.key_column_usage kcu
               ON tc.constraint_catalog = kcu.constraint_catalog
              AND tc.constraint_schema = kcu.constraint_schema
              AND tc.constraint_name = kcu.constraint_name
             WHERE tc.table_schema = COALESCE(current_schema(), 'public')
               AND tc.constraint_type IN ('PRIMARY KEY', 'UNIQUE')",
            &[],
        )
        .unwrap_or_default();

    for row in key_rows {
        let (Ok(tbl), Ok(col), Ok(ktype)) = (
            row.try_get::<_, String>(0),
            row.try_get::<_, String>(1),
            row.try_get::<_, String>(2),
        ) else {
            continue;
        };
        let mapped = if ktype == "PRIMARY KEY" { "PRI" } else { "UNI" };
        let k = (tbl.to_ascii_lowercase(), col.to_ascii_lowercase());
        key_map
            .entry(k)
            .and_modify(|e| {
                if mapped == "PRI" || (*e == "MUL" && mapped == "UNI") {
                    *e = mapped.to_string();
                }
            })
            .or_insert_with(|| mapped.to_string());
    }

    let col_rows = client
        .query(PG_COLUMNS_METADATA_SQL, &[])
        .map_err(|e| format!("PostgreSQL columns query failed: {e}"))?;

    for row in col_rows {
        let (Ok(tbl_name), Ok(ord), Ok(col_name), Ok(col_type), Ok(is_nullable_str)) = (
            row.try_get::<_, String>(0),
            row.try_get::<_, i64>(1),
            row.try_get::<_, String>(2),
            row.try_get::<_, String>(3),
            row.try_get::<_, String>(4),
        ) else {
            continue;
        };
        let default_val: Option<String> = row.try_get(5).unwrap_or(None);
        let comment: String = row.try_get(6).unwrap_or_default();

        let key_kind = key_map
            .get(&(tbl_name.to_ascii_lowercase(), col_name.to_ascii_lowercase()))
            .cloned()
            .unwrap_or_default();

        if let Some(tbl) = tables_map.get_mut(&tbl_name.to_ascii_lowercase()) {
            tbl.columns.push(ColumnSpec {
                ordinal_pos: ord,
                column_name: col_name,
                column_type: col_type,
                is_nullable: !is_nullable_str.eq_ignore_ascii_case("NO"),
                key_kind,
                default_val,
                column_comment: comment,
            });
        }
    }

    Ok(tables_map.into_values().collect())
}

fn resolve_sqlite_dsn_path(cfg: &CompiledConfig, dsn: &str) -> PathBuf {
    let trimmed = dsn.trim();
    let without_scheme = trimmed
        .strip_prefix("sqlite://")
        .or_else(|| trimmed.strip_prefix("file:"))
        .unwrap_or(trimmed);
    let path_only = without_scheme.split('?').next().unwrap_or(without_scheme);
    let p = PathBuf::from(path_only);
    if p.is_absolute() {
        p
    } else {
        cfg.repo_root.join(p)
    }
}

fn fetch_live_sqlite(cfg: &CompiledConfig, dsn: &str) -> Result<Vec<TableSpec>, String> {
    let db_path = resolve_sqlite_dsn_path(cfg, dsn);
    if !db_path.is_file() {
        return Err(format!(
            "SQLite DB `{}` not found; using DDL fallback",
            db_path.display()
        ));
    }

    let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("SQLite open failed ({e}); using DDL fallback"))?;
    let _ = conn.busy_timeout(Duration::from_millis(2000));

    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .map_err(|e| format!("SQLite sqlite_master query failed: {e}"))?;
    let table_names = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| format!("SQLite table scan failed: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("SQLite table row read failed: {e}"))?;

    let mut tables = Vec::with_capacity(table_names.len());
    for tbl_name in table_names {
        let quoted_tbl = format!("\"{}\"", tbl_name.replace('"', "\"\""));

        // Collect unique and non-unique single/composite index memberships
        let mut idx_keys: HashMap<String, String> = HashMap::new();
        if let Ok(mut idx_stmt) = conn.prepare(&format!("PRAGMA index_list({quoted_tbl})")) {
            let idx_rows = idx_stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(1)?, r.get::<_, i64>(2)? != 0))
                })
                .ok()
                .map(|iter| iter.flatten().collect::<Vec<_>>())
                .unwrap_or_default();

            for (idx_name, is_unique) in idx_rows {
                let quoted_idx = format!("\"{}\"", idx_name.replace('"', "\"\""));
                if let Ok(mut info_stmt) = conn.prepare(&format!("PRAGMA index_info({quoted_idx})"))
                {
                    let col_names = info_stmt
                        .query_map([], |r| r.get::<_, Option<String>>(2))
                        .ok()
                        .map(|iter| iter.flatten().flatten().collect::<Vec<_>>())
                        .unwrap_or_default();
                    for cn in col_names {
                        let mapped = if is_unique { "UNI" } else { "MUL" };
                        idx_keys
                            .entry(cn.to_ascii_lowercase())
                            .and_modify(|cur| {
                                if mapped == "UNI" {
                                    *cur = "UNI".to_string();
                                }
                            })
                            .or_insert_with(|| mapped.to_string());
                    }
                }
            }
        }

        let mut col_stmt = conn
            .prepare(&format!("PRAGMA table_info({quoted_tbl})"))
            .map_err(|e| format!("PRAGMA table_info failed for {tbl_name}: {e}"))?;
        let columns = col_stmt
            .query_map([], |r| {
                let cid: i64 = r.get(0)?;
                let col_name: String = r.get(1)?;
                let col_type: String = r.get(2)?;
                let notnull: i64 = r.get(3)?;
                let dflt: Option<String> = r.get(4)?;
                let pk: i64 = r.get(5)?;
                let key_kind = if pk > 0 {
                    "PRI".to_string()
                } else {
                    idx_keys
                        .get(&col_name.to_ascii_lowercase())
                        .cloned()
                        .unwrap_or_default()
                };
                Ok(ColumnSpec {
                    ordinal_pos: cid + 1,
                    column_name: col_name,
                    column_type: if col_type.trim().is_empty() {
                        "TEXT".to_string()
                    } else {
                        col_type
                    },
                    is_nullable: pk == 0 && notnull == 0,
                    key_kind,
                    default_val: dflt,
                    column_comment: String::new(),
                })
            })
            .map_err(|e| format!("SQLite column query failed: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("SQLite column row failed: {e}"))?;

        tables.push(TableSpec {
            table_name: tbl_name,
            table_comment: String::new(),
            columns,
        });
    }

    Ok(tables)
}

fn count_table_references_from_store(
    cfg: &CompiledConfig,
    store: &Store,
    table_names: &[String],
) -> Result<HashMap<String, usize>, SchemaIngestError> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    if table_names.is_empty() {
        return Ok(counts);
    }

    let mut unique_names: BTreeSet<String> = BTreeSet::new();
    for name in table_names {
        let lower = name.trim().to_ascii_lowercase();
        if !lower.is_empty() {
            unique_names.insert(lower);
        }
    }
    if unique_names.is_empty() {
        return Ok(counts);
    }

    let names: Vec<String> = unique_names.into_iter().collect();
    for chunk in names.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT DISTINCT r.target_lower, w.file_path
             FROM blob_refs r
             JOIN worktree_stat_cache w ON w.blob_sha = r.blob_sha
             WHERE r.target_lower IN ({placeholders})"
        );
        let mut stmt = store.conn().prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (target_lower, file_path) = row?;
            if file_path.to_ascii_lowercase().ends_with(".sql")
                || cfg.is_excluded(&file_path)
                || !is_source_code_for_diff(cfg, &file_path)
            {
                continue;
            }
            *counts.entry(target_lower).or_insert(0) += 1;
        }
    }

    Ok(counts)
}

pub fn compute_norm_col_hash(col: &ColumnSpec) -> String {
    let canonical = format!(
        "{}|{}|{}|{}|{}",
        col.column_name.to_ascii_lowercase(),
        col.column_type
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase(),
        if col.is_nullable { "1" } else { "0" },
        col.key_kind,
        col.default_val.as_deref().unwrap_or("")
    );
    sha256_16hex(canonical.as_bytes())
}

pub fn compute_norm_schema_hash(tbl: &TableSpec) -> String {
    let cols_sig: Vec<String> = tbl
        .columns
        .iter()
        .map(|c| {
            format!(
                "{}:{}:{}:{}:{}",
                c.column_name.to_ascii_lowercase(),
                c.column_type
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_ascii_lowercase(),
                if c.is_nullable { "1" } else { "0" },
                c.key_kind,
                c.default_val.as_deref().unwrap_or("")
            )
        })
        .collect();
    let payload = format!(
        "{}|{}",
        tbl.table_name.to_ascii_lowercase(),
        cols_sig.join(";")
    );
    sha256_16hex(payload.as_bytes())
}

/// Exposed for pre-query change detection signature computation.
pub fn compute_migrations_signature(cfg: &CompiledConfig) -> String {
    let mut entries: Vec<String> = Vec::new();
    for (role, patterns) in &cfg.raw.roles.data {
        entries.push(format!("role:{role}:{}", patterns.join(",")));
    }
    for s in &cfg.raw.schemas {
        let env_val = s
            .dsn_env
            .as_deref()
            .and_then(|k| env::var(k).ok())
            .unwrap_or_default();
        let env_sig = if env_val.is_empty() {
            "none".to_string()
        } else {
            sha256_16hex(env_val.as_bytes())
        };
        entries.push(format!(
            "cfg:{}:{}:{}",
            s.driver,
            s.migrations_dir.as_deref().unwrap_or(""),
            env_sig
        ));
        if s.driver.trim().eq_ignore_ascii_case("sqlite") && !env_val.trim().is_empty() {
            let db_path = resolve_sqlite_dsn_path(cfg, &env_val);
            if let Ok(meta) = fs::symlink_metadata(&db_path) {
                let mtime_ns = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                entries.push(format!(
                    "sqlite:{}:{}:{}",
                    db_path.display(),
                    mtime_ns,
                    meta.len()
                ));
            }
        }
        if let Some(ref raw_dir) = s.migrations_dir {
            if let Some(norm) = sanitize_repo_rel_path(raw_dir) {
                if let Ok(sql_entries) = collect_safe_sql_entries(cfg, &norm) {
                    for entry in sql_entries {
                        entries.push(format!(
                            "file:{}:{}:{}",
                            entry.rel_path, entry.mtime_ns, entry.byte_size
                        ));
                    }
                }
            }
        }
    }
    entries.sort();
    sha256_16hex(entries.join("\n").as_bytes())
}
