use std::fs::{self, File, OpenOptions};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use fs2::FileExt;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use thiserror::Error;

pub const DEFAULT_LOCK_WAIT_MS: u64 = 3000;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("store I/O error at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

pub struct SyncLockGuard {
    file: File,
}

impl Drop for SyncLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub enum LockOutcome {
    Acquired(SyncLockGuard),
    SyncInProgress,
}

/// Non-mutating shared probe to detect whether an exclusive writer currently holds `lock_path`.
pub fn probe_sync_in_progress(lock_path: &Path) -> bool {
    let Ok(file) = File::open(lock_path) else {
        return false;
    };
    match FileExt::try_lock_shared(&file) {
        Ok(()) => {
            let _ = FileExt::unlock(&file);
            false
        }
        Err(err) if is_would_block(&err) => true,
        Err(_) => false,
    }
}

pub fn acquire_sync_lock(lock_path: &Path, timeout: Duration) -> Result<LockOutcome, StoreError> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|source| StoreError::Io {
            path: parent.display().to_string(),
            source,
        })?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|source| StoreError::Io {
            path: lock_path.display().to_string(),
            source,
        })?;

    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(LockOutcome::Acquired(SyncLockGuard { file })),
            Err(err) if is_would_block(&err) => {
                if Instant::now() >= deadline {
                    return Ok(LockOutcome::SyncInProgress);
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(source) => {
                return Err(StoreError::Io {
                    path: lock_path.display().to_string(),
                    source,
                });
            }
        }
    }
}

fn is_would_block(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(unix)]
    {
        if matches!(err.raw_os_error(), Some(11) | Some(35)) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Default)]
pub struct StoreStats {
    pub commits: usize,
    pub reachable_commits: usize,
    pub tickets: usize,
    pub cached_blobs: usize,
    pub db_tables: usize,
    pub ddl_events: usize,
    pub doc_sections: usize,
    pub okf_concepts: usize,
    pub pmi_pairs: usize,
    pub db_status: String,
    pub last_sync_at: Option<String>,
    pub last_sync_ms: Option<u64>,
}

pub struct Store {
    conn: Connection,
}

impl Store {
    /// Open or initialize the SQLite WAL index and ensure full v1 DDL exists atomically.
    pub fn open_rw(index_path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = index_path.parent() {
            fs::create_dir_all(parent).map_err(|source| StoreError::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }
        let mut conn = Connection::open(index_path)?;
        apply_rw_pragmas(&conn)?;
        run_migrations(&mut conn)?;
        Ok(Self { conn })
    }

    /// Open an existing index strictly read-only for snapshot queries during concurrent writes.
    pub fn open_ro(index_path: &Path) -> Result<Self, StoreError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(index_path, flags)?;
        apply_ro_pragmas(&conn)?;
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let mut conn = Connection::open_in_memory()?;
        apply_ro_pragmas(&conn)?;
        run_migrations(&mut conn)?;
        Ok(Self { conn })
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Return true once the atomic schema migration has committed `schema_version` in `index_meta`.
    pub fn is_initialized(&self) -> Result<bool, StoreError> {
        let has_meta: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'index_meta'",
            [],
            |r| r.get(0),
        )?;
        if has_meta == 0 {
            return Ok(false);
        }
        Ok(self.get_meta("schema_version")?.is_some())
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>, StoreError> {
        let val = self
            .conn
            .query_row("SELECT value FROM index_meta WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(val)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO index_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [key, value],
        )?;
        Ok(())
    }

    pub fn touch_sync_timestamp(&self, duration_ms: u64) -> Result<(), StoreError> {
        let ts = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        self.set_meta("last_sync_at", &ts)?;
        self.set_meta("last_sync_ms", &duration_ms.to_string())?;
        Ok(())
    }

    /// Read consistent store counts within a single read snapshot transaction.
    pub fn stats(&self) -> Result<StoreStats, StoreError> {
        self.conn.execute_batch("BEGIN DEFERRED;")?;
        let res = self.stats_inner();
        match &res {
            Ok(_) => {
                let _ = self.conn.execute_batch("COMMIT;");
            }
            Err(_) => {
                let _ = self.conn.execute_batch("ROLLBACK;");
            }
        }
        res
    }

    fn stats_inner(&self) -> Result<StoreStats, StoreError> {
        let commits: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM commits", [], |r| r.get(0))?;
        let reachable_commits: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM commits WHERE is_reachable = 1",
            [],
            |r| r.get(0),
        )?;
        let tickets: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM tickets", [], |r| r.get(0))?;
        let cached_blobs: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM blob_meta", [], |r| r.get(0))?;
        let doc_sections: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM doc_sections", [], |r| r.get(0))?;
        let okf_concepts: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM okf_concepts", [], |r| r.get(0))?;
        let pmi_pairs: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM term_identifier_pmi", [], |r| r.get(0))?;

        let db_tables: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM db_tables", [], |r| r.get(0))?;
        let ddl_events: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM ddl_events", [], |r| r.get(0))?;

        let db_status = self
            .get_meta("db_status")?
            .unwrap_or_else(|| "not_configured".to_string());
        let last_sync_at = self.get_meta("last_sync_at")?;
        let last_sync_ms = self
            .get_meta("last_sync_ms")?
            .and_then(|s| s.parse::<u64>().ok());

        Ok(StoreStats {
            commits: commits.max(0) as usize,
            reachable_commits: reachable_commits.max(0) as usize,
            tickets: tickets.max(0) as usize,
            cached_blobs: cached_blobs.max(0) as usize,
            db_tables: db_tables.max(0) as usize,
            ddl_events: ddl_events.max(0) as usize,
            doc_sections: doc_sections.max(0) as usize,
            okf_concepts: okf_concepts.max(0) as usize,
            pmi_pairs: pmi_pairs.max(0) as usize,
            db_status,
            last_sync_at,
            last_sync_ms,
        })
    }

    pub fn insert_fts_row(&self, entry: &FtsEntry<'_>) -> Result<(), StoreError> {
        insert_fts_row_on_conn(&self.conn, entry)
    }
}

/// Tokenize and insert a row into `fts_all` using any active `Connection` or `Transaction`.
pub fn insert_fts_row_on_conn(conn: &Connection, entry: &FtsEntry<'_>) -> Result<(), StoreError> {
    let title_tok = tokenizer::tokenize_field_for_index(entry.title);
    let alias_tok = tokenizer::tokenize_field_for_index(entry.alias);
    let summary_tok = tokenizer::tokenize_field_for_index(entry.summary);
    let symbol_tok = tokenizer::tokenize_field_for_index(entry.symbol);
    let body_tok = tokenizer::tokenize_field_for_index(entry.body);
    conn.execute(
        "INSERT INTO fts_all (entity_kind, entity_id, title_tok, alias_tok, summary_tok, symbol_tok, body_tok)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        [
            entry.entity_kind,
            entry.entity_id,
            &title_tok,
            &alias_tok,
            &summary_tok,
            &symbol_tok,
            &body_tok,
        ],
    )?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub struct FtsEntry<'a> {
    pub entity_kind: &'a str,
    pub entity_id: &'a str,
    pub title: &'a str,
    pub alias: &'a str,
    pub summary: &'a str,
    pub symbol: &'a str,
    pub body: &'a str,
}

fn apply_rw_pragmas(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA mmap_size = 268435456;
         PRAGMA foreign_keys = ON;",
    )?;
    Ok(())
}

fn apply_ro_pragmas(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA temp_store = MEMORY;
         PRAGMA mmap_size = 268435456;
         PRAGMA foreign_keys = ON;",
    )?;
    Ok(())
}

fn run_migrations(conn: &mut Connection) -> Result<(), StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(SCHEMA_DDL)?;
    {
        let mut stmt = tx.prepare("PRAGMA table_info(blob_refs)")?;
        let cols: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        if !cols.iter().any(|c| c == "ref_kind") {
            tx.execute_batch(
                "ALTER TABLE blob_refs ADD COLUMN ref_kind TEXT NOT NULL DEFAULT 'ident';",
            )?;
        }
        if !cols.iter().any(|c| c == "qualifier") {
            tx.execute_batch(
                "ALTER TABLE blob_refs ADD COLUMN qualifier TEXT NOT NULL DEFAULT '';",
            )?;
        }
    }
    tx.execute(
        "INSERT INTO index_meta (key, value) VALUES ('schema_version', '1')
         ON CONFLICT(key) DO NOTHING",
        [],
    )?;
    tx.commit()?;
    Ok(())
}

pub const SCHEMA_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS index_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS indexed_refs (
    ref_name TEXT PRIMARY KEY,
    tip_sha  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS commits (
    commit_sha     TEXT PRIMARY KEY,
    patch_id       TEXT NOT NULL,
    ticket_id      TEXT NOT NULL,
    author_date    TEXT NOT NULL,
    subject        TEXT NOT NULL,
    body           TEXT NOT NULL,
    pr_number      TEXT,
    commit_kind    TEXT NOT NULL,
    is_reachable   INTEGER NOT NULL DEFAULT 1,
    changed_files  INTEGER NOT NULL DEFAULT 0,
    overflow_funcs INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_commits_ticket ON commits(ticket_id, author_date);
CREATE INDEX IF NOT EXISTS idx_commits_patch  ON commits(patch_id);

CREATE TABLE IF NOT EXISTS commit_files (
    commit_sha  TEXT NOT NULL REFERENCES commits(commit_sha) ON DELETE CASCADE,
    file_path   TEXT NOT NULL,
    change_type TEXT NOT NULL,
    is_sql_doc  INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (commit_sha, file_path)
);
CREATE INDEX IF NOT EXISTS idx_commit_files_path ON commit_files(file_path);

CREATE TABLE IF NOT EXISTS commit_symbols (
    commit_sha    TEXT NOT NULL REFERENCES commits(commit_sha) ON DELETE CASCADE,
    file_path     TEXT NOT NULL,
    symbol_qname  TEXT NOT NULL,
    symbol_name   TEXT NOT NULL,
    change_kind   TEXT NOT NULL,
    added_lines   INTEGER NOT NULL,
    deleted_lines INTEGER NOT NULL,
    PRIMARY KEY (commit_sha, file_path, symbol_qname)
);
CREATE INDEX IF NOT EXISTS idx_commit_symbols_name  ON commit_symbols(symbol_name);
CREATE INDEX IF NOT EXISTS idx_commit_symbols_qname ON commit_symbols(file_path, symbol_qname);

CREATE TABLE IF NOT EXISTS tickets (
    ticket_id           TEXT PRIMARY KEY,
    is_synthetic        INTEGER NOT NULL DEFAULT 0,
    title               TEXT NOT NULL,
    summary             TEXT NOT NULL DEFAULT '',
    search_body         TEXT NOT NULL DEFAULT '',
    parent_ticket_id    TEXT,
    release_targets     TEXT NOT NULL DEFAULT '',
    pr_numbers          TEXT NOT NULL DEFAULT '',
    first_date          TEXT NOT NULL,
    last_date           TEXT NOT NULL,
    code_commit_count   INTEGER NOT NULL DEFAULT 0,
    other_commit_count  INTEGER NOT NULL DEFAULT 0,
    total_effective_loc INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_tickets_parent    ON tickets(parent_ticket_id);
CREATE INDEX IF NOT EXISTS idx_tickets_last_date ON tickets(last_date DESC);

CREATE TABLE IF NOT EXISTS blob_meta (
    blob_sha   TEXT PRIMARY KEY,
    lang       TEXT NOT NULL,
    parser_ver INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS worktree_stat_cache (
    file_path TEXT PRIMARY KEY,
    mtime_ns  INTEGER NOT NULL,
    byte_size INTEGER NOT NULL,
    blob_sha  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_worktree_blob_sha ON worktree_stat_cache(blob_sha);

CREATE TABLE IF NOT EXISTS blob_symbols (
    blob_sha       TEXT NOT NULL REFERENCES blob_meta(blob_sha) ON DELETE CASCADE,
    symbol_qname   TEXT NOT NULL,
    symbol_name    TEXT NOT NULL,
    kind           TEXT NOT NULL,
    start_line     INTEGER NOT NULL,
    doc_start_line INTEGER NOT NULL,
    end_line       INTEGER NOT NULL,
    signature      TEXT NOT NULL,
    norm_ast_hash  TEXT NOT NULL,
    PRIMARY KEY (blob_sha, symbol_qname, start_line)
);
CREATE INDEX IF NOT EXISTS idx_blob_symbols_name ON blob_symbols(symbol_name);

CREATE TABLE IF NOT EXISTS blob_refs (
    blob_sha        TEXT NOT NULL REFERENCES blob_meta(blob_sha) ON DELETE CASCADE,
    target_name     TEXT NOT NULL,
    target_lower    TEXT NOT NULL,
    enclosing_qname TEXT NOT NULL DEFAULT '',
    line_no         INTEGER NOT NULL,
    is_definition   INTEGER NOT NULL DEFAULT 0,
    ref_kind        TEXT NOT NULL DEFAULT 'ident',
    qualifier       TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_blob_refs_target ON blob_refs(blob_sha, target_name);
CREATE INDEX IF NOT EXISTS idx_blob_refs_lower  ON blob_refs(blob_sha, target_lower);
CREATE INDEX IF NOT EXISTS idx_blob_refs_lower_lookup ON blob_refs(target_lower, blob_sha);
CREATE INDEX IF NOT EXISTS idx_blob_refs_target_lookup ON blob_refs(target_name, blob_sha);

CREATE TABLE IF NOT EXISTS db_tables (
    table_name       TEXT PRIMARY KEY,
    role_label       TEXT NOT NULL DEFAULT '',
    source_state     TEXT NOT NULL,
    table_comment    TEXT NOT NULL DEFAULT '',
    ref_file_count   INTEGER NOT NULL DEFAULT 0,
    norm_schema_hash TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS db_columns (
    table_name     TEXT NOT NULL REFERENCES db_tables(table_name) ON DELETE CASCADE,
    ordinal_pos    INTEGER NOT NULL,
    column_name    TEXT NOT NULL,
    column_type    TEXT NOT NULL,
    is_nullable    INTEGER NOT NULL,
    key_kind       TEXT NOT NULL DEFAULT '',
    default_val    TEXT,
    column_comment TEXT NOT NULL DEFAULT '',
    norm_col_hash  TEXT NOT NULL,
    PRIMARY KEY (table_name, column_name)
);

CREATE TABLE IF NOT EXISTS ddl_events (
    table_name  TEXT NOT NULL,
    op_kind     TEXT NOT NULL,
    source_path TEXT NOT NULL,
    ticket_id   TEXT,
    commit_sha  TEXT,
    event_date  TEXT
);
CREATE INDEX IF NOT EXISTS idx_ddl_events_table ON ddl_events(table_name);
CREATE INDEX IF NOT EXISTS idx_ddl_events_ticket ON ddl_events(ticket_id);

CREATE TABLE IF NOT EXISTS doc_sections (
    section_id    TEXT PRIMARY KEY,
    doc_name      TEXT NOT NULL,
    file_path     TEXT NOT NULL,
    heading_path  TEXT NOT NULL,
    start_line    INTEGER NOT NULL,
    end_line      INTEGER NOT NULL,
    body_text     TEXT NOT NULL,
    norm_sec_hash TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS okf_concepts (
    concept_id    TEXT PRIMARY KEY,
    file_path     TEXT NOT NULL,
    mtime_ns      INTEGER NOT NULL,
    concept_type  TEXT NOT NULL,
    title         TEXT NOT NULL,
    description   TEXT NOT NULL DEFAULT '',
    status        TEXT NOT NULL DEFAULT 'stable',
    superseded_by TEXT,
    trust_tier    TEXT NOT NULL,
    generated_by  TEXT,
    generated_at  TEXT,
    verified_at   TEXT,
    stale_after   TEXT,
    tags_text     TEXT NOT NULL DEFAULT '',
    aliases_text  TEXT NOT NULL DEFAULT '',
    body_text     TEXT NOT NULL,
    char_count    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS okf_sources (
    concept_id      TEXT NOT NULL REFERENCES okf_concepts(concept_id) ON DELETE CASCADE,
    source_id       TEXT NOT NULL,
    resource_uri    TEXT NOT NULL,
    title           TEXT NOT NULL DEFAULT '',
    recorded_hash   TEXT,
    recorded_commit TEXT,
    cited_lines     TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (concept_id, source_id)
);

CREATE TABLE IF NOT EXISTS okf_links (
    from_concept_id TEXT NOT NULL,
    to_concept_id   TEXT NOT NULL,
    PRIMARY KEY (from_concept_id, to_concept_id)
);

CREATE TABLE IF NOT EXISTS alias_groups (
    term_lower     TEXT NOT NULL,
    group_id       TEXT NOT NULL,
    source_concept TEXT,
    PRIMARY KEY (term_lower, group_id)
);

CREATE TABLE IF NOT EXISTS term_identifier_pmi (
    nl_term         TEXT NOT NULL,
    ident_token     TEXT NOT NULL,
    co_ticket_count INTEGER NOT NULL,
    pmi_score       REAL NOT NULL,
    PRIMARY KEY (nl_term, ident_token)
);
CREATE INDEX IF NOT EXISTS idx_pmi_lookup ON term_identifier_pmi(nl_term, pmi_score DESC);

CREATE VIRTUAL TABLE IF NOT EXISTS fts_all USING fts5(
    entity_kind UNINDEXED,
    entity_id   UNINDEXED,
    title_tok,
    alias_tok,
    summary_tok,
    symbol_tok,
    body_tok,
    tokenize = 'unicode61 tokenchars ''_'''
);
"#;

pub mod tokenizer {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum CjkScript {
        Kanji,
        Katakana,
        Hiragana,
    }

    fn classify_cjk(ch: char) -> Option<CjkScript> {
        let code = ch as u32;
        if (0x4E00..=0x9FFF).contains(&code)
            || (0x3400..=0x4DBF).contains(&code)
            || (0xF900..=0xFAFF).contains(&code)
            || ch == '々'
            || ch == '〆'
        {
            Some(CjkScript::Kanji)
        } else if (0x30A1..=0x30FA).contains(&code)
            || (0x30FC..=0x30FE).contains(&code)
            || (0xFF66..=0xFF9F).contains(&code)
        {
            Some(CjkScript::Katakana)
        } else if (0x3040..=0x309F).contains(&code) {
            Some(CjkScript::Hiragana)
        } else {
            None
        }
    }

    fn is_ascii_ident_char(ch: char) -> bool {
        ch.is_ascii_alphanumeric() || ch == '_'
    }

    /// Split a single ASCII identifier into lowercase sub-tokens across `_`, camelCase, PascalCase, and digit boundaries.
    pub fn split_ascii_identifier(ident: &str) -> Vec<String> {
        let mut parts = Vec::new();
        for segment in ident.split('_') {
            if segment.is_empty() {
                continue;
            }
            let chars: Vec<char> = segment.chars().collect();
            let mut start = 0;
            for i in 1..chars.len() {
                let prev = chars[i - 1];
                let curr = chars[i];
                let next = chars.get(i + 1).copied();

                let boundary = (prev.is_ascii_lowercase() && curr.is_ascii_uppercase())
                    || (prev.is_ascii_alphabetic() && curr.is_ascii_digit())
                    || (prev.is_ascii_digit() && curr.is_ascii_alphabetic())
                    || (prev.is_ascii_uppercase()
                        && curr.is_ascii_uppercase()
                        && next.is_some_and(|n| n.is_ascii_lowercase()));

                if boundary {
                    let sub: String = chars[start..i].iter().collect();
                    parts.push(sub.to_ascii_lowercase());
                    start = i;
                }
            }
            let tail: String = chars[start..].iter().collect();
            if !tail.is_empty() {
                parts.push(tail.to_ascii_lowercase());
            }
        }
        parts
    }

    /// Tokenize text for FTS5 indexing (`docs/SPEC.md` §4.3).
    pub fn tokenize_for_index(input: &str) -> String {
        let mut tokens = Vec::new();
        let chars: Vec<char> = input.chars().collect();
        let n = chars.len();
        let mut i = 0;

        while i < n {
            let ch = chars[i];
            if is_ascii_ident_char(ch) {
                let start = i;
                while i < n && is_ascii_ident_char(chars[i]) {
                    i += 1;
                }
                let raw: String = chars[start..i].iter().collect();
                let lower = raw.to_ascii_lowercase();
                let parts = split_ascii_identifier(&raw);
                for p in &parts {
                    tokens.push(p.clone());
                }
                if parts.len() > 1
                    || (parts.len() == 1 && parts[0] != lower)
                    || (parts.is_empty() && !lower.is_empty())
                {
                    tokens.push(lower.clone());
                }
                if parts.len() > 1 {
                    let joined = parts.concat();
                    if !joined.is_empty() && joined != lower {
                        tokens.push(joined);
                    }
                }
            } else if classify_cjk(ch).is_some() {
                let start = i;
                while i < n && classify_cjk(chars[i]).is_some() {
                    i += 1;
                }
                let run = &chars[start..i];
                if run.len() == 1 {
                    if matches!(
                        classify_cjk(run[0]),
                        Some(CjkScript::Kanji | CjkScript::Katakana)
                    ) {
                        tokens.push(run[0].to_string());
                    }
                } else {
                    for w in run.windows(2) {
                        let mut bg = String::with_capacity(8);
                        bg.push(w[0]);
                        bg.push(w[1]);
                        tokens.push(bg);
                    }
                }
            } else {
                i += 1;
            }
        }

        tokens.join(" ")
    }

    /// Collect deduplicated single-character Kanji/Katakana unigrams from >=2-char CJK runs
    /// so 1-char queries (e.g. `石`) still hit multi-char compounds (e.g. `有償石`, `石を`).
    pub fn extract_kanji_compound_unigrams(inputs: &[&str]) -> String {
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for input in inputs {
            let chars: Vec<char> = input.chars().collect();
            let mut i = 0;
            while i < chars.len() {
                if classify_cjk(chars[i]).is_some() {
                    let start = i;
                    while i < chars.len() && classify_cjk(chars[i]).is_some() {
                        i += 1;
                    }
                    if i - start >= 2 {
                        for &c in &chars[start..i] {
                            if matches!(
                                classify_cjk(c),
                                Some(CjkScript::Kanji | CjkScript::Katakana)
                            ) && seen.insert(c)
                            {
                                out.push(c.to_string());
                            }
                        }
                    }
                } else {
                    i += 1;
                }
            }
        }
        out.join(" ")
    }

    /// Encode a single search term into an FTS5 MATCH expression.
    pub fn encode_fts_term(term: &str) -> Option<String> {
        let trimmed = term.trim();
        let raw = trimmed.strip_prefix('=').unwrap_or(trimmed);
        if raw.is_empty() {
            return None;
        }

        let chars: Vec<char> = raw.chars().collect();
        let n = chars.len();
        let mut i = 0;
        let mut clauses = Vec::new();

        while i < n {
            let ch = chars[i];
            if is_ascii_ident_char(ch) {
                let start = i;
                while i < n && is_ascii_ident_char(chars[i]) {
                    i += 1;
                }
                let ident: String = chars[start..i].iter().collect();
                let lower = ident.to_ascii_lowercase();
                let parts = split_ascii_identifier(&ident);
                if parts.len() > 1 {
                    let phrase = parts.join(" ");
                    let joined = parts.concat();
                    if !joined.is_empty() && joined != lower {
                        clauses.push(format!(
                            "({} OR {} OR {})",
                            fts_quote(&phrase),
                            fts_quote(&lower),
                            fts_quote(&joined)
                        ));
                    } else {
                        clauses.push(format!("({} OR {})", fts_quote(&phrase), fts_quote(&lower)));
                    }
                } else if let Some(single) = parts.first() {
                    clauses.push(fts_quote(single));
                } else {
                    clauses.push(fts_quote(&lower));
                }
            } else if classify_cjk(ch).is_some() {
                let start = i;
                while i < n && classify_cjk(chars[i]).is_some() {
                    i += 1;
                }
                let run = &chars[start..i];
                if run.len() == 1 {
                    if matches!(
                        classify_cjk(run[0]),
                        Some(CjkScript::Kanji | CjkScript::Katakana)
                    ) {
                        clauses.push(fts_quote(&run[0].to_string()));
                    }
                } else {
                    let bigrams: Vec<String> = run
                        .windows(2)
                        .map(|w| {
                            let mut bg = String::new();
                            bg.push(w[0]);
                            bg.push(w[1]);
                            bg
                        })
                        .collect();
                    clauses.push(fts_quote(&bigrams.join(" ")));
                }
            } else {
                i += 1;
            }
        }

        if clauses.is_empty() {
            None
        } else if clauses.len() == 1 {
            Some(clauses.into_iter().next().unwrap_or_default())
        } else {
            Some(format!("({})", clauses.join(" AND ")))
        }
    }

    /// Tokenize a single field consistently with `fts_all` column indexing,
    /// including compound Kanji/Katakana unigrams.
    pub fn tokenize_field_for_index(raw: &str) -> String {
        let mut tok = tokenize_for_index(raw);
        let fallback_unigrams = extract_kanji_compound_unigrams(&[raw]);
        if !fallback_unigrams.is_empty() {
            if !tok.is_empty() {
                tok.push(' ');
            }
            tok.push_str(&fallback_unigrams);
        }
        tok
    }

    /// Match a single search term against a pre-tokenized field (`tokenize_field_for_index`)
    /// using the exact same identifier/CJK run and phrase rules as `encode_fts_term`.
    /// Returns `None` if `term` yields no indexable sub-clause (e.g. `"の"`, `"->"`).
    pub fn tokens_match_fts_term(doc_tokens: &[&str], term: &str) -> Option<bool> {
        let trimmed = term.trim();
        let raw = trimmed.strip_prefix('=').unwrap_or(trimmed);
        if raw.is_empty() {
            return None;
        }

        let chars: Vec<char> = raw.chars().collect();
        let n = chars.len();
        let mut i = 0;
        let mut has_clause = false;
        let mut all_matched = true;

        while i < n {
            let ch = chars[i];
            if is_ascii_ident_char(ch) {
                let start = i;
                while i < n && is_ascii_ident_char(chars[i]) {
                    i += 1;
                }
                has_clause = true;
                let ident: String = chars[start..i].iter().collect();
                let lower = ident.to_ascii_lowercase();
                let parts = split_ascii_identifier(&ident);
                let matched = if parts.len() > 1 {
                    let joined = parts.concat();
                    doc_tokens
                        .windows(parts.len())
                        .any(|w| w.iter().zip(&parts).all(|(a, b)| *a == b.as_str()))
                        || doc_tokens.contains(&lower.as_str())
                        || (!joined.is_empty()
                            && joined != lower
                            && doc_tokens.contains(&joined.as_str()))
                } else if let Some(single) = parts.first() {
                    doc_tokens.contains(&single.as_str())
                } else {
                    doc_tokens.contains(&lower.as_str())
                };
                if !matched {
                    all_matched = false;
                }
            } else if classify_cjk(ch).is_some() {
                let start = i;
                while i < n && classify_cjk(chars[i]).is_some() {
                    i += 1;
                }
                let run = &chars[start..i];
                if run.len() == 1 {
                    if matches!(
                        classify_cjk(run[0]),
                        Some(CjkScript::Kanji | CjkScript::Katakana)
                    ) {
                        has_clause = true;
                        let s = run[0].to_string();
                        if !doc_tokens.contains(&s.as_str()) {
                            all_matched = false;
                        }
                    }
                } else {
                    has_clause = true;
                    let bigrams: Vec<String> = run
                        .windows(2)
                        .map(|w| {
                            let mut bg = String::new();
                            bg.push(w[0]);
                            bg.push(w[1]);
                            bg
                        })
                        .collect();
                    let matched = doc_tokens
                        .windows(bigrams.len())
                        .any(|w| w.iter().zip(&bigrams).all(|(a, b)| *a == b.as_str()));
                    if !matched {
                        all_matched = false;
                    }
                }
            } else {
                i += 1;
            }
        }

        if has_clause {
            Some(all_matched)
        } else {
            None
        }
    }

    /// Check ASCII word-boundary match (`=word`) against raw text.
    pub fn contains_word_boundary(haystack: &str, needle: &str, case_sensitive: bool) -> bool {
        if needle.is_empty() {
            return false;
        }
        let (hay, pat) = if case_sensitive {
            (haystack.to_string(), needle.to_string())
        } else {
            (haystack.to_ascii_lowercase(), needle.to_ascii_lowercase())
        };
        let bytes = hay.as_bytes();
        let mut search_from = 0;
        while let Some(rel_idx) = hay[search_from..].find(&pat) {
            let start = search_from + rel_idx;
            let end = start + pat.len();
            let left_ok = start == 0 || !is_word_byte(bytes[start - 1]);
            let right_ok = end == bytes.len() || !is_word_byte(bytes[end]);
            if left_ok && right_ok {
                return true;
            }
            search_from = start + 1;
            while search_from < hay.len() && !hay.is_char_boundary(search_from) {
                search_from += 1;
            }
        }
        false
    }

    fn is_word_byte(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_'
    }

    fn fts_quote(s: &str) -> String {
        let escaped = s.replace('"', "\"\"");
        format!("\"{escaped}\"")
    }
}
