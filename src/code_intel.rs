use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

use ignore::WalkBuilder;
use regex::Regex;
use sha1::{Digest as Sha1Digest, Sha1};
use sha2::Sha256;
use thiserror::Error;
use tree_sitter::{Language, Node, Parser};

use crate::config::{normalize_rel_path, sanitize_repo_rel_path, CompiledConfig};
use crate::store::{Store, StoreError};

pub const PARSER_VER: i64 = 4;

static SNAKE_REF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b([a-z][a-z0-9]*(?:_[a-z0-9]+)+)\b").expect("valid regex"));
static SQL_STMT_HINT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:SELECT|INSERT|UPDATE|DELETE|TRUNCATE|CREATE\s+(?:OR\s+REPLACE\s+)?(?:TEMPORARY\s+|TEMP\s+)?TABLE|ALTER\s+(?:IGNORE\s+)?TABLE|DROP\s+(?:TEMPORARY\s+|TEMP\s+)?TABLE)\b",
    )
    .expect("valid regex")
});
static SQL_STRING_TABLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b(?:TRUNCATE(?:\s+TABLE)?|FROM|JOIN|INTO|UPDATE|TABLE)\s+(?:ONLY\s+)?(?:IF\s+(?:NOT\s+)?EXISTS\s+)?(?:[`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?\s*\.\s*)?[`"\[]?([A-Za-z_][A-Za-z0-9_]*)[`"\]]?"#,
    )
    .expect("valid regex")
});

#[derive(Debug, Error)]
pub enum CodeIntelError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),

    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("I/O error at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("git object error: {0}")]
    Git(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolKind {
    Container,
    Callable,
    Value,
}

impl SymbolKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SymbolKind::Container => "container",
            SymbolKind::Callable => "callable",
            SymbolKind::Value => "value",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "container" => SymbolKind::Container,
            "callable" => SymbolKind::Callable,
            _ => SymbolKind::Value,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobSymbol {
    pub symbol_qname: String,
    pub symbol_name: String,
    pub kind: SymbolKind,
    pub start_line: i64,
    pub doc_start_line: i64,
    pub end_line: i64,
    pub signature: String,
    pub norm_ast_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobRef {
    pub target_name: String,
    pub target_lower: String,
    pub enclosing_qname: String,
    pub line_no: i64,
    pub is_definition: bool,
    pub ref_kind: String,
    pub qualifier: String,
}

#[derive(Debug, Clone)]
pub struct ParsedBlob {
    pub blob_sha: String,
    pub lang: String,
    pub symbols: Vec<BlobSymbol>,
    pub refs: Vec<BlobRef>,
}

pub fn is_ready(_cfg: &CompiledConfig, _store: &Store) -> bool {
    true
}

pub fn git_blob_sha(bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    let header = format!("blob {}\0", bytes.len());
    hasher.update(header.as_bytes());
    hasher.update(bytes);
    hex_encode(&hasher.finalize())
}

pub fn sha256_16hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    hex_encode(&digest[..8])
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn is_probably_binary(bytes: &[u8]) -> bool {
    let probe_len = bytes.len().min(8192);
    bytes[..probe_len].contains(&0)
}

pub fn detect_language(rel_path: &str) -> &'static str {
    let lower = rel_path.to_ascii_lowercase();
    let ext = Path::new(&lower)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    match ext {
        "rs" => "rust",
        "go" => "go",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "py" | "pyi" => "python",
        "cs" => "csharp",
        "php" | "phtml" => "php",
        "java" => "java",
        "rb" | "rake" => "ruby",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        _ => "lexical",
    }
}

/// Return true if a path represents source code eligible for AST symbol diffing in Git history.
/// Excludes `[paths].exclude`, `[history].doc_only_globs`, and known documentation/data/binary formats.
pub fn is_source_code_for_diff(cfg: &CompiledConfig, rel_path: &str) -> bool {
    let norm = normalize_rel_path(rel_path);
    if norm.is_empty() || cfg.is_excluded(&norm) || cfg.is_doc_only(&norm) {
        return false;
    }
    let lower = norm.to_ascii_lowercase();
    let ext = Path::new(&lower)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    !matches!(
        ext,
        "md" | "markdown"
            | "txt"
            | "rst"
            | "adoc"
            | "json"
            | "jsonc"
            | "toml"
            | "yaml"
            | "yml"
            | "html"
            | "htm"
            | "xml"
            | "svg"
            | "csv"
            | "tsv"
            | "lock"
            | "sum"
            | "ini"
            | "cfg"
            | "conf"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "ico"
            | "pdf"
            | "woff"
            | "woff2"
            | "ttf"
            | "eot"
            | "bin"
            | "exe"
            | "so"
            | "dylib"
            | "dll"
            | "gz"
            | "tar"
            | "zip"
    )
}

fn ts_language_for(lang: &str) -> Option<Language> {
    match lang {
        "rust" => Some(tree_sitter_rust::LANGUAGE.into()),
        "go" => Some(tree_sitter_go::LANGUAGE.into()),
        "typescript" => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        "tsx" => Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
        "javascript" => Some(tree_sitter_javascript::LANGUAGE.into()),
        "python" => Some(tree_sitter_python::LANGUAGE.into()),
        "csharp" => Some(tree_sitter_c_sharp::LANGUAGE.into()),
        "php" => Some(tree_sitter_php::LANGUAGE_PHP.into()),
        "java" => Some(tree_sitter_java::LANGUAGE.into()),
        "ruby" => Some(tree_sitter_ruby::LANGUAGE.into()),
        "c" => Some(tree_sitter_c::LANGUAGE.into()),
        "cpp" => Some(tree_sitter_cpp::LANGUAGE.into()),
        _ => None,
    }
}

/// Parse source bytes into symbols and references without hitting disk or SQLite.
pub fn parse_source_in_memory(rel_path: &str, bytes: &[u8]) -> ParsedBlob {
    let blob_sha = git_blob_sha(bytes);
    if is_probably_binary(bytes) {
        return ParsedBlob {
            blob_sha,
            lang: "binary".to_string(),
            symbols: Vec::new(),
            refs: Vec::new(),
        };
    }

    let lang = detect_language(rel_path);
    let text = String::from_utf8_lossy(bytes);
    let source_bytes = text.as_bytes();
    let lines: Vec<&str> = text.lines().collect();

    if let Some(ts_lang) = ts_language_for(lang) {
        let mut parser = Parser::new();
        if parser.set_language(&ts_lang).is_ok() {
            if let Some(tree) = parser.parse(source_bytes, None) {
                let mut symbols = Vec::new();
                let mut container_stack = Vec::new();
                extract_ts_symbols(
                    tree.root_node(),
                    source_bytes,
                    &lines,
                    lang,
                    &mut container_stack,
                    false,
                    &mut symbols,
                );
                let refs = extract_ts_refs(tree.root_node(), source_bytes, lang, &symbols);
                return ParsedBlob {
                    blob_sha,
                    lang: lang.to_string(),
                    symbols,
                    refs,
                };
            }
        }
    }

    let (symbols, refs) = parse_lexical_fallback(&text, &lines);
    ParsedBlob {
        blob_sha,
        lang: "lexical".to_string(),
        symbols,
        refs,
    }
}

/// Count effective code lines, ignoring blank lines, comments, and bracket/punctuation-only lines.
pub fn count_effective_lines(text: &str) -> usize {
    effective_normalized_lines(text).len()
}

pub fn effective_normalized_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_block_comment = false;
    for raw_line in text.lines() {
        let mut trimmed = raw_line.trim();
        if in_block_comment {
            if let Some(end_idx) = trimmed.find("*/") {
                in_block_comment = false;
                trimmed = trimmed[end_idx + 2..].trim();
            } else {
                continue;
            }
        }
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("/*") {
            if let Some(end_idx) = trimmed[2..].find("*/") {
                let after = trimmed[2 + end_idx + 2..].trim();
                if after.is_empty() {
                    continue;
                }
                trimmed = after;
            } else {
                in_block_comment = true;
                continue;
            }
        }
        if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("--") {
            continue;
        }
        if is_bracket_only_line(trimmed) {
            continue;
        }
        let norm: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
        if !norm.is_empty() {
            out.push(norm);
        }
    }
    out
}

fn is_bracket_only_line(s: &str) -> bool {
    !s.is_empty()
        && s.chars().all(|c| {
            matches!(
                c,
                '{' | '}' | '(' | ')' | '[' | ']' | ';' | ',' | ' ' | '\t'
            )
        })
}

fn trim_common_edges<'a, 'b>(a: &'a [&'b str], b: &'a [&'b str]) -> (&'a [&'b str], &'a [&'b str]) {
    let min_len = a.len().min(b.len());
    let mut pref = 0usize;
    while pref < min_len && a[pref] == b[pref] {
        pref += 1;
    }
    let a_rem = a.len() - pref;
    let b_rem = b.len() - pref;
    let max_suff = a_rem.min(b_rem);
    let mut suff = 0usize;
    while suff < max_suff && a[a.len() - 1 - suff] == b[b.len() - 1 - suff] {
        suff += 1;
    }
    (&a[pref..a.len() - suff], &b[pref..b.len() - suff])
}

fn myers_edit_distance(a: &[&str], b: &[&str], max_d_limit: usize) -> Option<usize> {
    let n = a.len();
    let m = b.len();
    let max_d = (n + m).min(max_d_limit);
    let offset = max_d as isize;
    let v_len = 2 * max_d + 1;
    let mut v = vec![-1isize; v_len];

    let mut x0 = 0usize;
    let mut y0 = 0usize;
    while x0 < n && y0 < m && a[x0] == b[y0] {
        x0 += 1;
        y0 += 1;
    }
    v[offset as usize] = x0 as isize;
    if x0 == n && y0 == m {
        return Some(0);
    }

    let n_i = n as isize;
    let m_i = m as isize;
    for d in 1..=max_d {
        let d_i = d as isize;
        let prev_v = v.clone();
        v.fill(-1);
        let mut k = -d_i;
        while k <= d_i {
            let can_down = k < d_i && {
                let px = prev_v[(offset + k + 1) as usize];
                px >= 0 && (px - (k + 1)) < m_i
            };
            let can_right = k > -d_i && {
                let px = prev_v[(offset + k - 1) as usize];
                px >= 0 && px < n_i
            };
            if !can_down && !can_right {
                k += 2;
                continue;
            }
            let choose_down = can_down
                && (!can_right
                    || prev_v[(offset + k - 1) as usize] < prev_v[(offset + k + 1) as usize]);

            let mut x = if choose_down {
                prev_v[(offset + k + 1) as usize]
            } else {
                prev_v[(offset + k - 1) as usize] + 1
            };
            let mut y = x - k;
            if x < 0 || y < 0 || x > n_i || y > m_i {
                k += 2;
                continue;
            }
            while x < n_i && y < m_i && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[(offset + k) as usize] = x;
            if x == n_i && y == m_i {
                return Some(d);
            }
            k += 2;
        }
    }
    None
}

/// Compute order-aware diff hunks `(deleted_lines, added_lines)` using bounded Myers diff.
/// Falls back to a single hunk over the trimmed interior slice if edit distance exceeds bound.
pub fn myers_diff_hunks<'a>(
    old_lines: &[&'a str],
    new_lines: &[&'a str],
) -> Vec<(Vec<&'a str>, Vec<&'a str>)> {
    const MAX_D: usize = 2048;

    let (a, b) = trim_common_edges(old_lines, new_lines);
    let n = a.len();
    let m = b.len();
    if n == 0 && m == 0 {
        return Vec::new();
    }
    if n == 0 {
        return vec![(Vec::new(), b.to_vec())];
    }
    if m == 0 {
        return vec![(a.to_vec(), Vec::new())];
    }

    let max_d = (n + m).min(MAX_D);
    let offset = max_d as isize;
    let v_len = 2 * max_d + 1;
    let mut v = vec![-1isize; v_len];
    let mut trace: Vec<Vec<isize>> = Vec::new();

    let mut x0 = 0usize;
    let mut y0 = 0usize;
    while x0 < n && y0 < m && a[x0] == b[y0] {
        x0 += 1;
        y0 += 1;
    }
    v[offset as usize] = x0 as isize;
    if x0 == n && y0 == m {
        return Vec::new();
    }
    trace.push(v);

    let n_i = n as isize;
    let m_i = m as isize;
    let mut found_d: Option<usize> = None;

    for d in 1..=max_d {
        let d_i = d as isize;
        let prev_v = trace.last().unwrap();
        let mut next_v = vec![-1isize; v_len];
        let mut k = -d_i;
        while k <= d_i {
            let can_down = k < d_i && {
                let px = prev_v[(offset + k + 1) as usize];
                px >= 0 && (px - (k + 1)) < m_i
            };
            let can_right = k > -d_i && {
                let px = prev_v[(offset + k - 1) as usize];
                px >= 0 && px < n_i
            };
            if !can_down && !can_right {
                k += 2;
                continue;
            }
            let choose_down = can_down
                && (!can_right
                    || prev_v[(offset + k - 1) as usize] < prev_v[(offset + k + 1) as usize]);

            let mut x = if choose_down {
                prev_v[(offset + k + 1) as usize]
            } else {
                prev_v[(offset + k - 1) as usize] + 1
            };
            let mut y = x - k;
            if x < 0 || y < 0 || x > n_i || y > m_i {
                k += 2;
                continue;
            }
            while x < n_i && y < m_i && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            next_v[(offset + k) as usize] = x;
            if x == n_i && y == m_i {
                found_d = Some(d);
                break;
            }
            k += 2;
        }
        trace.push(next_v);
        if found_d.is_some() {
            break;
        }
    }

    let Some(d_end) = found_d else {
        return vec![(a.to_vec(), b.to_vec())];
    };

    #[derive(Clone, Copy)]
    enum Step<'s> {
        Equal,
        Delete(&'s str),
        Insert(&'s str),
    }

    let mut rev_steps: Vec<Step<'a>> = Vec::with_capacity(d_end * 2);
    let mut cx = n_i;
    let mut cy = m_i;

    for d in (1..=d_end).rev() {
        let d_i = d as isize;
        let prev_v = &trace[d - 1];
        let k = cx - cy;

        let can_down = k < d_i && {
            let px = prev_v[(offset + k + 1) as usize];
            px >= 0 && (px - (k + 1)) < m_i
        };
        let can_right = k > -d_i && {
            let px = prev_v[(offset + k - 1) as usize];
            px >= 0 && px < n_i
        };
        let choose_down = can_down
            && (!can_right
                || prev_v[(offset + k - 1) as usize] < prev_v[(offset + k + 1) as usize]);

        let prev_k = if choose_down { k + 1 } else { k - 1 };
        let prev_x = prev_v[(offset + prev_k) as usize];
        let prev_y = prev_x - prev_k;

        let mid_x = if choose_down { prev_x } else { prev_x + 1 };
        let mid_y = if choose_down { prev_y + 1 } else { prev_y };

        if cx > mid_x && cy > mid_y {
            rev_steps.push(Step::Equal);
        }
        if choose_down {
            rev_steps.push(Step::Insert(b[prev_y as usize]));
        } else {
            rev_steps.push(Step::Delete(a[prev_x as usize]));
        }
        cx = prev_x;
        cy = prev_y;
    }

    let mut hunks: Vec<(Vec<&'a str>, Vec<&'a str>)> = Vec::new();
    let mut cur_del: Vec<&'a str> = Vec::new();
    let mut cur_add: Vec<&'a str> = Vec::new();
    for step in rev_steps.into_iter().rev() {
        match step {
            Step::Equal => {
                if !cur_del.is_empty() || !cur_add.is_empty() {
                    hunks.push((std::mem::take(&mut cur_del), std::mem::take(&mut cur_add)));
                }
            }
            Step::Delete(s) => cur_del.push(s),
            Step::Insert(s) => cur_add.push(s),
        }
    }
    if !cur_del.is_empty() || !cur_add.is_empty() {
        hunks.push((cur_del, cur_add));
    }
    hunks
}

/// Compute effective added/deleted line counts between two normalized symbol source slices
/// using order-aware Myers shortest edit distance.
pub fn compute_effective_diff_counts(old_slice: &str, new_slice: &str) -> (i64, i64) {
    let old_lines = effective_normalized_lines(old_slice);
    let new_lines = effective_normalized_lines(new_slice);
    let old_refs: Vec<&str> = old_lines.iter().map(String::as_str).collect();
    let new_refs: Vec<&str> = new_lines.iter().map(String::as_str).collect();
    let (a, b) = trim_common_edges(&old_refs, &new_refs);
    let n = a.len();
    let m = b.len();
    if n == 0 && m == 0 {
        return (0, 0);
    }
    if n == 0 {
        return (m as i64, 0);
    }
    if m == 0 {
        return (0, n as i64);
    }

    if let Some(d) = myers_edit_distance(a, b, 4096) {
        let added = ((d + m) - n) / 2;
        let deleted = ((d + n) - m) / 2;
        return (added as i64, deleted as i64);
    }

    let mut old_counts: HashMap<&str, usize> = HashMap::new();
    for line in a {
        *old_counts.entry(*line).or_insert(0) += 1;
    }
    let mut common = 0usize;
    for line in b {
        if let Some(cnt) = old_counts.get_mut(*line) {
            if *cnt > 0 {
                *cnt -= 1;
                common += 1;
            }
        }
    }
    let added = m.saturating_sub(common) as i64;
    let deleted = n.saturating_sub(common) as i64;
    if added == 0 && deleted == 0 {
        (1, 1)
    } else {
        (added, deleted)
    }
}

/// Load a blob from SQLite `blob_meta` cache by SHA if already parsed for `PARSER_VER`.
pub fn load_cached_blob_if_present(
    store: &Store,
    blob_sha: &str,
) -> Result<Option<ParsedBlob>, CodeIntelError> {
    let cached_lang: Option<String> = store
        .conn()
        .query_row(
            "SELECT lang FROM blob_meta WHERE blob_sha = ?1 AND parser_ver = ?2",
            rusqlite::params![blob_sha, PARSER_VER],
            |r| r.get(0),
        )
        .ok();
    match cached_lang {
        Some(lang) => Ok(Some(load_cached_blob_contents(store, blob_sha, lang)?)),
        None => Ok(None),
    }
}

/// Load a blob from SQLite `blob_meta` cache by SHA or parse once and cache it.
pub fn load_or_parse_blob<F>(
    store: &Store,
    blob_sha: &str,
    rel_path: &str,
    bytes_loader: F,
) -> Result<ParsedBlob, CodeIntelError>
where
    F: FnOnce() -> Result<Vec<u8>, CodeIntelError>,
{
    let cached_lang: Option<String> = store
        .conn()
        .query_row(
            "SELECT lang FROM blob_meta WHERE blob_sha = ?1 AND parser_ver = ?2",
            rusqlite::params![blob_sha, PARSER_VER],
            |r| r.get(0),
        )
        .ok();

    if let Some(lang) = cached_lang {
        return load_cached_blob_contents(store, blob_sha, lang);
    }

    let bytes = bytes_loader()?;
    let mut parsed = parse_source_in_memory(rel_path, &bytes);
    parsed.blob_sha = blob_sha.to_string();
    persist_parsed_blob(store, &parsed)?;
    Ok(parsed)
}

/// Read-only blob lookup/parser: returns `blob_meta` cache on hit or parses in memory on miss without SQLite writes.
pub fn load_or_parse_blob_ro<F>(
    store: &Store,
    blob_sha: &str,
    rel_path: &str,
    bytes_loader: F,
) -> Result<ParsedBlob, CodeIntelError>
where
    F: FnOnce() -> Result<Vec<u8>, CodeIntelError>,
{
    let cached_lang: Option<String> = store
        .conn()
        .query_row(
            "SELECT lang FROM blob_meta WHERE blob_sha = ?1 AND parser_ver = ?2",
            rusqlite::params![blob_sha, PARSER_VER],
            |r| r.get(0),
        )
        .ok();

    if let Some(lang) = cached_lang {
        return load_cached_blob_contents(store, blob_sha, lang);
    }

    let bytes = bytes_loader()?;
    let mut parsed = parse_source_in_memory(rel_path, &bytes);
    parsed.blob_sha = blob_sha.to_string();
    Ok(parsed)
}

fn load_cached_blob_contents(
    store: &Store,
    blob_sha: &str,
    lang: String,
) -> Result<ParsedBlob, CodeIntelError> {
    let mut sym_stmt = store.conn().prepare(
        "SELECT symbol_qname, symbol_name, kind, start_line, doc_start_line, end_line, signature, norm_ast_hash
         FROM blob_symbols
         WHERE blob_sha = ?1
         ORDER BY start_line ASC, symbol_qname ASC",
    )?;
    let symbols = sym_stmt
        .query_map([blob_sha], |r| {
            let kind_str: String = r.get(2)?;
            Ok(BlobSymbol {
                symbol_qname: r.get(0)?,
                symbol_name: r.get(1)?,
                kind: SymbolKind::from_db(&kind_str),
                start_line: r.get(3)?,
                doc_start_line: r.get(4)?,
                end_line: r.get(5)?,
                signature: r.get(6)?,
                norm_ast_hash: r.get(7)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut ref_stmt = store.conn().prepare(
        "SELECT target_name, target_lower, enclosing_qname, line_no, is_definition, ref_kind, qualifier
         FROM blob_refs
         WHERE blob_sha = ?1
         ORDER BY line_no ASC",
    )?;
    let refs = ref_stmt
        .query_map([blob_sha], |r| {
            let is_def: i64 = r.get(4)?;
            Ok(BlobRef {
                target_name: r.get(0)?,
                target_lower: r.get(1)?,
                enclosing_qname: r.get(2)?,
                line_no: r.get(3)?,
                is_definition: is_def != 0,
                ref_kind: r.get(5)?,
                qualifier: r.get(6)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(ParsedBlob {
        blob_sha: blob_sha.to_string(),
        lang,
        symbols,
        refs,
    })
}

fn persist_parsed_blob(store: &Store, parsed: &ParsedBlob) -> Result<(), CodeIntelError> {
    let conn = store.conn();
    let tx = conn.unchecked_transaction()?;
    persist_parsed_blob_on_conn(&tx, parsed)?;
    tx.commit()?;
    Ok(())
}

pub fn persist_parsed_blob_on_conn(
    conn: &rusqlite::Connection,
    parsed: &ParsedBlob,
) -> Result<(), CodeIntelError> {
    conn.execute(
        "DELETE FROM blob_meta WHERE blob_sha = ?1",
        [&parsed.blob_sha],
    )?;
    conn.execute(
        "INSERT INTO blob_meta (blob_sha, lang, parser_ver) VALUES (?1, ?2, ?3)",
        rusqlite::params![parsed.blob_sha, parsed.lang, PARSER_VER],
    )?;
    {
        let mut sym_stmt = conn.prepare(
            "INSERT OR IGNORE INTO blob_symbols
             (blob_sha, symbol_qname, symbol_name, kind, start_line, doc_start_line, end_line, signature, norm_ast_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        for sym in &parsed.symbols {
            sym_stmt.execute(rusqlite::params![
                parsed.blob_sha,
                sym.symbol_qname,
                sym.symbol_name,
                sym.kind.as_str(),
                sym.start_line,
                sym.doc_start_line,
                sym.end_line,
                sym.signature,
                sym.norm_ast_hash,
            ])?;
        }
    }
    {
        let mut ref_stmt = conn.prepare(
            "INSERT INTO blob_refs
             (blob_sha, target_name, target_lower, enclosing_qname, line_no, is_definition, ref_kind, qualifier)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for r in &parsed.refs {
            ref_stmt.execute(rusqlite::params![
                parsed.blob_sha,
                r.target_name,
                r.target_lower,
                r.enclosing_qname,
                r.line_no,
                if r.is_definition { 1i64 } else { 0i64 },
                r.ref_kind,
                r.qualifier,
            ])?;
        }
    }
    Ok(())
}

/// Verify and resolve a worktree-relative path without traversing `..` escapes, symlinks, or `[paths].exclude`.
pub fn safe_resolve_worktree_path(
    cfg: &CompiledConfig,
    rel_path: &str,
) -> Option<(String, PathBuf)> {
    if Path::new(rel_path).is_absolute() || rel_path.starts_with('/') || rel_path.starts_with('\\')
    {
        return None;
    }
    let norm = sanitize_repo_rel_path(rel_path)?;
    if norm.is_empty() || cfg.is_excluded(&norm) {
        return None;
    }

    let mut cur_full = cfg.repo_root.clone();
    let mut cur_rel = String::new();
    let components: Vec<&str> = norm.split('/').collect();

    for (idx, comp) in components.iter().enumerate() {
        if *comp == ".git" {
            return None;
        }
        cur_full.push(comp);
        if !cur_rel.is_empty() {
            cur_rel.push('/');
        }
        cur_rel.push_str(comp);
        if cfg.is_excluded(&cur_rel) {
            return None;
        }
        let meta = fs::symlink_metadata(&cur_full).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        if idx + 1 == components.len() {
            if !meta.is_file() {
                return None;
            }
        } else if !meta.is_dir() {
            return None;
        }
    }

    Some((norm, cur_full))
}

/// Resolve a worktree file via `worktree_stat_cache` (zero re-parse when mtime & size match)
/// or parse in-memory when dirty/unmodified-miss, strictly honoring `[paths].exclude` and confinement.
pub fn resolve_worktree_file(
    cfg: &CompiledConfig,
    store: &Store,
    rel_path: &str,
) -> Result<Option<ParsedBlob>, CodeIntelError> {
    let Some((norm, full_path)) = safe_resolve_worktree_path(cfg, rel_path) else {
        return Ok(None);
    };
    let meta = match fs::symlink_metadata(&full_path) {
        Ok(m) if m.is_file() && !m.file_type().is_symlink() => m,
        _ => return Ok(None),
    };

    let byte_size = meta.len() as i64;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0);

    let cached_sha: Option<String> = store
        .conn()
        .query_row(
            "SELECT blob_sha FROM worktree_stat_cache
             WHERE file_path = ?1 AND mtime_ns = ?2 AND byte_size = ?3",
            rusqlite::params![norm, mtime_ns, byte_size],
            |r| r.get(0),
        )
        .ok();

    if let Some(sha) = cached_sha {
        let lang_opt: Option<String> = store
            .conn()
            .query_row(
                "SELECT lang FROM blob_meta WHERE blob_sha = ?1 AND parser_ver = ?2",
                rusqlite::params![sha, PARSER_VER],
                |r| r.get(0),
            )
            .ok();
        if let Some(lang) = lang_opt {
            return Ok(Some(load_cached_blob_contents(store, &sha, lang)?));
        }
    }

    let bytes = fs::read(&full_path).map_err(|source| CodeIntelError::Io {
        path: full_path.display().to_string(),
        source,
    })?;
    let blob_sha = git_blob_sha(&bytes);
    let parsed = load_or_parse_blob(store, &blob_sha, &norm, || Ok(bytes))?;

    store.conn().execute(
        "INSERT INTO worktree_stat_cache (file_path, mtime_ns, byte_size, blob_sha)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(file_path) DO UPDATE SET
             mtime_ns = excluded.mtime_ns,
             byte_size = excluded.byte_size,
             blob_sha = excluded.blob_sha",
        rusqlite::params![norm, mtime_ns, byte_size, blob_sha],
    )?;

    Ok(Some(parsed))
}

/// Read-only worktree file parser: reads `worktree_stat_cache`/`blob_meta` on hit, parses in memory on miss without SQLite writes.
pub fn resolve_worktree_file_ro(
    cfg: &CompiledConfig,
    store: &Store,
    rel_path: &str,
) -> Result<Option<ParsedBlob>, CodeIntelError> {
    let Some((norm, full_path)) = safe_resolve_worktree_path(cfg, rel_path) else {
        return Ok(None);
    };
    let meta = match fs::symlink_metadata(&full_path) {
        Ok(m) if m.is_file() && !m.file_type().is_symlink() => m,
        _ => return Ok(None),
    };

    let byte_size = meta.len() as i64;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0);

    let cached_sha: Option<String> = store
        .conn()
        .query_row(
            "SELECT blob_sha FROM worktree_stat_cache
             WHERE file_path = ?1 AND mtime_ns = ?2 AND byte_size = ?3",
            rusqlite::params![norm, mtime_ns, byte_size],
            |r| r.get(0),
        )
        .ok();

    if let Some(sha) = cached_sha {
        let lang_opt: Option<String> = store
            .conn()
            .query_row(
                "SELECT lang FROM blob_meta WHERE blob_sha = ?1 AND parser_ver = ?2",
                rusqlite::params![sha, PARSER_VER],
                |r| r.get(0),
            )
            .ok();
        if let Some(lang) = lang_opt {
            return Ok(Some(load_cached_blob_contents(store, &sha, lang)?));
        }
    }

    let bytes = fs::read(&full_path).map_err(|source| CodeIntelError::Io {
        path: full_path.display().to_string(),
        source,
    })?;
    let blob_sha = git_blob_sha(&bytes);
    let parsed = load_or_parse_blob_ro(store, &blob_sha, &norm, || Ok(bytes))?;
    Ok(Some(parsed))
}

fn resolve_worktree_parsed_and_text(
    cfg: &CompiledConfig,
    store: &Store,
    rel_path: &str,
    write_cache: bool,
) -> Result<Option<(ParsedBlob, String)>, CodeIntelError> {
    let Some((norm, full_path)) = safe_resolve_worktree_path(cfg, rel_path) else {
        return Ok(None);
    };
    let meta = match fs::symlink_metadata(&full_path) {
        Ok(m) if m.is_file() && !m.file_type().is_symlink() => m,
        _ => return Ok(None),
    };

    let byte_size = meta.len() as i64;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0);

    let cached_sha: Option<String> = store
        .conn()
        .query_row(
            "SELECT blob_sha FROM worktree_stat_cache
             WHERE file_path = ?1 AND mtime_ns = ?2 AND byte_size = ?3",
            rusqlite::params![norm, mtime_ns, byte_size],
            |r| r.get(0),
        )
        .ok();

    if let Some(sha) = cached_sha {
        let lang_opt: Option<String> = store
            .conn()
            .query_row(
                "SELECT lang FROM blob_meta WHERE blob_sha = ?1 AND parser_ver = ?2",
                rusqlite::params![sha, PARSER_VER],
                |r| r.get(0),
            )
            .ok();
        if let Some(lang) = lang_opt {
            let bytes = fs::read(&full_path).map_err(|source| CodeIntelError::Io {
                path: full_path.display().to_string(),
                source,
            })?;
            let text = String::from_utf8_lossy(&bytes).into_owned();
            return Ok(Some((load_cached_blob_contents(store, &sha, lang)?, text)));
        }
    }

    let bytes = fs::read(&full_path).map_err(|source| CodeIntelError::Io {
        path: full_path.display().to_string(),
        source,
    })?;
    let blob_sha = git_blob_sha(&bytes);
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let parsed = if write_cache {
        load_or_parse_blob(store, &blob_sha, &norm, || Ok(bytes))?
    } else {
        load_or_parse_blob_ro(store, &blob_sha, &norm, || Ok(bytes))?
    };

    if write_cache {
        store.conn().execute(
            "INSERT INTO worktree_stat_cache (file_path, mtime_ns, byte_size, blob_sha)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(file_path) DO UPDATE SET
                 mtime_ns = excluded.mtime_ns,
                 byte_size = excluded.byte_size,
                 blob_sha = excluded.blob_sha",
            rusqlite::params![norm, mtime_ns, byte_size, blob_sha],
        )?;
    }

    Ok(Some((parsed, text)))
}

fn load_git_blob_bytes_fast(
    cfg: &CompiledConfig,
    store: &Store,
    norm: &str,
    blob_sha: &str,
) -> Result<Vec<u8>, CodeIntelError> {
    let stat_hit: bool = store
        .conn()
        .query_row(
            "SELECT 1 FROM worktree_stat_cache WHERE file_path = ?1 AND blob_sha = ?2",
            rusqlite::params![norm, blob_sha],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if stat_hit {
        if let Some((_, full_path)) = safe_resolve_worktree_path(cfg, norm) {
            if let Ok(bytes) = fs::read(&full_path) {
                if git_blob_sha(&bytes) == blob_sha {
                    return Ok(bytes);
                }
            }
        }
    }
    git_cat_file_blob(&cfg.repo_root, blob_sha)
}

/// Resolve a file's parsed symbols/refs and optional source text at worktree or a specific `--ref`.
pub fn resolve_file_at_ref(
    cfg: &CompiledConfig,
    store: &Store,
    rel_path: &str,
    git_ref: Option<&str>,
) -> Result<Option<(ParsedBlob, String)>, CodeIntelError> {
    match git_ref {
        None => resolve_worktree_parsed_and_text(cfg, store, rel_path, true),
        Some(rev) => {
            let Some(norm) = sanitize_repo_rel_path(rel_path) else {
                return Ok(None);
            };
            if norm.is_empty() || cfg.is_excluded(&norm) {
                return Ok(None);
            }
            let Some(blob_sha) = git_resolve_tree_blob_sha(&cfg.repo_root, rev, &norm)? else {
                return Ok(None);
            };
            let bytes = load_git_blob_bytes_fast(cfg, store, &norm, &blob_sha)?;
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let parsed = load_or_parse_blob(store, &blob_sha, &norm, || Ok(bytes))?;
            Ok(Some((parsed, text)))
        }
    }
}

/// Non-mutating variant of `resolve_file_at_ref` safe for read-only (`Store::open_ro`) connections.
pub fn resolve_file_at_ref_ro(
    cfg: &CompiledConfig,
    store: &Store,
    rel_path: &str,
    git_ref: Option<&str>,
) -> Result<Option<(ParsedBlob, String)>, CodeIntelError> {
    match git_ref {
        None => resolve_worktree_parsed_and_text(cfg, store, rel_path, false),
        Some(rev) => {
            let clean_rev = validate_git_rev(rev)?;
            let Some(norm) = sanitize_repo_rel_path(rel_path) else {
                return Ok(None);
            };
            if norm.is_empty() || cfg.is_excluded(&norm) {
                return Ok(None);
            }
            let Some(blob_sha) = git_resolve_tree_blob_sha(&cfg.repo_root, &clean_rev, &norm)?
            else {
                return Ok(None);
            };
            let bytes = load_git_blob_bytes_fast(cfg, store, &norm, &blob_sha)?;
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let parsed = load_or_parse_blob_ro(store, &blob_sha, &norm, || Ok(bytes))?;
            Ok(Some((parsed, text)))
        }
    }
}

/// Read-only resolution of `ParsedBlob` only (skips reading text or spawning `git cat-file` when `blob_meta` hits).
pub fn resolve_parsed_at_ref_ro(
    cfg: &CompiledConfig,
    store: &Store,
    rel_path: &str,
    git_ref: Option<&str>,
) -> Result<Option<ParsedBlob>, CodeIntelError> {
    match git_ref {
        None => resolve_worktree_file_ro(cfg, store, rel_path),
        Some(rev) => {
            let clean_rev = validate_git_rev(rev)?;
            let Some(norm) = sanitize_repo_rel_path(rel_path) else {
                return Ok(None);
            };
            if norm.is_empty() || cfg.is_excluded(&norm) {
                return Ok(None);
            }
            let Some(blob_sha) = git_resolve_tree_blob_sha(&cfg.repo_root, &clean_rev, &norm)?
            else {
                return Ok(None);
            };
            let parsed = load_or_parse_blob_ro(store, &blob_sha, &norm, || {
                load_git_blob_bytes_fast(cfg, store, &norm, &blob_sha)
            })?;
            Ok(Some(parsed))
        }
    }
}

/// Resolve a `ParsedBlob` when `(rel_path, blob_sha)` is already known (e.g. from `list_git_tree_blobs`).
/// Avoids both `git ls-tree` and `git cat-file` whenever `blob_meta` hits.
pub fn resolve_git_blob_by_sha_ro(
    cfg: &CompiledConfig,
    store: &Store,
    rel_path: &str,
    blob_sha: &str,
) -> Result<ParsedBlob, CodeIntelError> {
    load_or_parse_blob_ro(store, blob_sha, rel_path, || {
        load_git_blob_bytes_fast(cfg, store, rel_path, blob_sha)
    })
}

/// Read raw blob bytes by `(rel_path, blob_sha)`, reading from the worktree only when
/// `worktree_stat_cache` and `git_blob_sha(&bytes)` match `blob_sha` (otherwise `git cat-file blob`).
pub fn read_git_blob_bytes_by_sha(
    cfg: &CompiledConfig,
    store: &Store,
    rel_path: &str,
    blob_sha: &str,
) -> Result<Vec<u8>, CodeIntelError> {
    load_git_blob_bytes_fast(cfg, store, rel_path, blob_sha)
}

/// Read file text at worktree or `--ref` without Tree-sitter parsing.
pub fn read_file_text_at_ref(
    cfg: &CompiledConfig,
    store: &Store,
    rel_path: &str,
    git_ref: Option<&str>,
) -> Result<Option<String>, CodeIntelError> {
    match git_ref {
        None => {
            let Some((_, full_path)) = safe_resolve_worktree_path(cfg, rel_path) else {
                return Ok(None);
            };
            let bytes = fs::read(&full_path).map_err(|source| CodeIntelError::Io {
                path: full_path.display().to_string(),
                source,
            })?;
            Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
        }
        Some(rev) => {
            let clean_rev = validate_git_rev(rev)?;
            let Some(norm) = sanitize_repo_rel_path(rel_path) else {
                return Ok(None);
            };
            if norm.is_empty() || cfg.is_excluded(&norm) {
                return Ok(None);
            }
            let Some(blob_sha) = git_resolve_tree_blob_sha(&cfg.repo_root, &clean_rev, &norm)?
            else {
                return Ok(None);
            };
            let bytes = load_git_blob_bytes_fast(cfg, store, &norm, &blob_sha)?;
            Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
        }
    }
}

/// Resolve symbols/refs for a file at an arbitrary Git ref without loading text when cached.
pub fn resolve_git_blob_cached(
    cfg: &CompiledConfig,
    store: &Store,
    rel_path: &str,
    git_rev: &str,
) -> Result<Option<ParsedBlob>, CodeIntelError> {
    let Some(norm) = sanitize_repo_rel_path(rel_path) else {
        return Ok(None);
    };
    if norm.is_empty() || cfg.is_excluded(&norm) {
        return Ok(None);
    }
    let Some(blob_sha) = git_resolve_tree_blob_sha(&cfg.repo_root, git_rev, &norm)? else {
        return Ok(None);
    };
    let parsed = load_or_parse_blob(store, &blob_sha, &norm, || {
        load_git_blob_bytes_fast(cfg, store, &norm, &blob_sha)
    })?;
    Ok(Some(parsed))
}

#[derive(Debug, Clone)]
pub struct WorktreeEntry {
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub mtime_ns: i64,
    pub byte_size: i64,
}

/// Walk non-ignored, non-excluded, non-symlink worktree files honoring `.gitignore` and `.git/info/exclude`.
pub fn walk_worktree_entries(cfg: &CompiledConfig) -> Result<Vec<WorktreeEntry>, CodeIntelError> {
    walk_worktree_entries_inner(cfg, None)
}

/// Walk non-ignored, non-excluded, non-symlink worktree files strictly within `subdir_rel`.
pub fn walk_worktree_entries_in_subdir(
    cfg: &CompiledConfig,
    subdir_rel: &str,
) -> Result<Vec<WorktreeEntry>, CodeIntelError> {
    let Some(norm_sub) = sanitize_repo_rel_path(subdir_rel) else {
        return Ok(Vec::new());
    };
    if norm_sub.is_empty()
        || norm_sub == ".git"
        || norm_sub.starts_with(".git/")
        || cfg.is_excluded_dir(&norm_sub)
    {
        return Ok(Vec::new());
    }
    walk_worktree_entries_inner(cfg, Some(norm_sub))
}

fn walk_worktree_entries_inner(
    cfg: &CompiledConfig,
    subdir_filter: Option<String>,
) -> Result<Vec<WorktreeEntry>, CodeIntelError> {
    let repo_root = cfg.repo_root.clone();
    let exclude_matcher = cfg.exclude_matcher();
    let sub_for_filter = subdir_filter.clone();

    let mut builder = WalkBuilder::new(&repo_root);
    builder
        .standard_filters(false)
        .hidden(false)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(false)
        .parents(false)
        .ignore(false)
        .require_git(false)
        .follow_links(false)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            let Some(ft) = entry.file_type() else {
                return false;
            };
            if ft.is_symlink() || entry.file_name() == ".git" {
                return false;
            }
            let Ok(rel_p) = entry.path().strip_prefix(&repo_root) else {
                return false;
            };
            let Some(rel) = sanitize_repo_rel_path(&rel_p.to_string_lossy()) else {
                return false;
            };
            if rel.is_empty() {
                return false;
            }
            let is_dir = ft.is_dir();
            if is_dir {
                if exclude_matcher.is_excluded_dir(&rel) {
                    return false;
                }
                if let Some(ref sub) = sub_for_filter {
                    let sub_slash = format!("{sub}/");
                    let rel_slash = format!("{rel}/");
                    return rel == *sub
                        || rel.starts_with(&sub_slash)
                        || sub.starts_with(&rel_slash);
                }
            } else {
                if exclude_matcher.is_excluded(&rel) {
                    return false;
                }
                if let Some(ref sub) = sub_for_filter {
                    let sub_slash = format!("{sub}/");
                    return rel.starts_with(&sub_slash);
                }
            }
            true
        });

    let mut entries = Vec::new();
    let sub_prefix = subdir_filter.as_ref().map(|s| format!("{s}/"));
    for entry in builder.build().flatten() {
        let Some(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        let Ok(rel_p) = entry.path().strip_prefix(&cfg.repo_root) else {
            continue;
        };
        let Some(norm) = sanitize_repo_rel_path(&rel_p.to_string_lossy()) else {
            continue;
        };
        if norm.is_empty() || cfg.is_excluded(&norm) {
            continue;
        }
        if let Some(ref sub_slash) = sub_prefix {
            if !norm.starts_with(sub_slash) {
                continue;
            }
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let byte_size = meta.len() as i64;
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
            .unwrap_or(0);
        entries.push(WorktreeEntry {
            rel_path: norm,
            abs_path: entry.into_path(),
            mtime_ns,
            byte_size,
        });
    }
    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(entries)
}

/// List sorted `(rel_path, blob_sha)` regular files at `rev` using a single `git ls-tree -r -z` call.
pub fn list_git_tree_blobs(
    cfg: &CompiledConfig,
    rev: &str,
) -> Result<Vec<(String, String)>, CodeIntelError> {
    let clean_rev = validate_git_rev(rev)?;
    let out = Command::new("git")
        .args(["-C", &cfg.repo_root.to_string_lossy()])
        .args(["ls-tree", "-r", "-z", &clean_rev])
        .output()
        .map_err(|e| CodeIntelError::Git(format!("failed to invoke git ls-tree: {e}")))?;
    if !out.status.success() {
        return Err(CodeIntelError::Git(format!(
            "git ls-tree {clean_rev} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    let mut files = Vec::new();
    for chunk in out.stdout.split(|&b| b == 0) {
        if chunk.is_empty() {
            continue;
        }
        let entry = String::from_utf8_lossy(chunk);
        let Some((meta, raw_path)) = entry.split_once('\t') else {
            continue;
        };
        let mut meta_parts = meta.split_whitespace();
        let mode = meta_parts.next().unwrap_or("");
        let obj_type = meta_parts.next().unwrap_or("");
        let sha = meta_parts.next().unwrap_or("");
        // Keep only regular tracked files (skip 160000 gitlinks/submodules and 120000 symlinks)
        if obj_type != "blob" || (mode != "100644" && mode != "100755") || sha.is_empty() {
            continue;
        }
        if let Some(norm) = sanitize_repo_rel_path(raw_path) {
            if !norm.is_empty() && !cfg.is_excluded(&norm) {
                files.push((norm, sha.to_string()));
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

pub fn list_files_at_ref(
    cfg: &CompiledConfig,
    git_ref: Option<&str>,
) -> Result<Vec<String>, CodeIntelError> {
    match git_ref {
        None => Ok(walk_worktree_entries(cfg)?
            .into_iter()
            .map(|e| e.rel_path)
            .collect()),
        Some(rev) => Ok(list_git_tree_blobs(cfg, rev)?
            .into_iter()
            .map(|(rel, _)| rel)
            .collect()),
    }
}

pub fn sync_worktree_code(cfg: &CompiledConfig, store: &Store) -> Result<usize, CodeIntelError> {
    let entries = walk_worktree_entries(cfg)?;
    sync_worktree_code_entries(cfg, store, &entries)
}

/// Sync worktree code files from pre-walked `entries` in a single batched SQLite transaction.
pub fn sync_worktree_code_entries(
    _cfg: &CompiledConfig,
    store: &Store,
    entries: &[WorktreeEntry],
) -> Result<usize, CodeIntelError> {
    let stat_cache: HashMap<String, (i64, i64, String)> = {
        let mut stmt = store
            .conn()
            .prepare("SELECT file_path, mtime_ns, byte_size, blob_sha FROM worktree_stat_cache")?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                    ),
                ))
            })?
            .collect::<Result<HashMap<_, _>, _>>()?;
        rows
    };

    let valid_blobs: HashSet<String> = {
        let mut stmt = store
            .conn()
            .prepare("SELECT blob_sha FROM blob_meta WHERE parser_ver = ?1")?;
        let rows = stmt
            .query_map([PARSER_VER], |r| r.get::<_, String>(0))?
            .collect::<Result<HashSet<_>, _>>()?;
        rows
    };

    let mut present: HashSet<&str> = HashSet::with_capacity(entries.len());
    let mut queued_shas: HashSet<String> = HashSet::new();
    let mut parsed_to_persist: Vec<ParsedBlob> = Vec::new();
    let mut stat_upserts: Vec<(&str, i64, i64, String)> = Vec::new();
    let mut indexed = 0usize;

    for entry in entries {
        present.insert(entry.rel_path.as_str());
        if let Some((cached_mtime, cached_size, cached_sha)) = stat_cache.get(&entry.rel_path) {
            if *cached_mtime == entry.mtime_ns
                && *cached_size == entry.byte_size
                && valid_blobs.contains(cached_sha)
            {
                indexed += 1;
                continue;
            }
        }

        let bytes = match fs::read(&entry.abs_path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(CodeIntelError::Io {
                    path: entry.abs_path.display().to_string(),
                    source,
                })
            }
        };
        let blob_sha = git_blob_sha(&bytes);
        if !valid_blobs.contains(&blob_sha) && queued_shas.insert(blob_sha.clone()) {
            let mut parsed = parse_source_in_memory(&entry.rel_path, &bytes);
            parsed.blob_sha = blob_sha.clone();
            parsed_to_persist.push(parsed);
        }
        stat_upserts.push((&entry.rel_path, entry.mtime_ns, entry.byte_size, blob_sha));
        indexed += 1;
    }

    let stale_paths: Vec<String> = stat_cache
        .keys()
        .filter(|old| !present.contains(old.as_str()))
        .cloned()
        .collect();

    if !parsed_to_persist.is_empty() || !stat_upserts.is_empty() || !stale_paths.is_empty() {
        let tx = store.conn().unchecked_transaction()?;
        for parsed in &parsed_to_persist {
            persist_parsed_blob_on_conn(&tx, parsed)?;
        }
        if !stat_upserts.is_empty() {
            let mut upsert_stmt = tx.prepare(
                "INSERT INTO worktree_stat_cache (file_path, mtime_ns, byte_size, blob_sha)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(file_path) DO UPDATE SET
                     mtime_ns = excluded.mtime_ns,
                     byte_size = excluded.byte_size,
                     blob_sha = excluded.blob_sha",
            )?;
            for (rel_path, mtime_ns, byte_size, blob_sha) in &stat_upserts {
                upsert_stmt.execute(rusqlite::params![rel_path, mtime_ns, byte_size, blob_sha])?;
            }
        }
        if !stale_paths.is_empty() {
            let mut del_stmt =
                tx.prepare("DELETE FROM worktree_stat_cache WHERE file_path = ?1")?;
            for old_path in &stale_paths {
                del_stmt.execute([old_path])?;
            }
        }
        tx.commit()?;
    }

    Ok(indexed)
}

pub fn validate_git_rev(rev: &str) -> Result<String, CodeIntelError> {
    let trimmed = rev.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.contains('\0')
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        return Err(CodeIntelError::Git(format!("invalid git revision `{rev}`")));
    }
    Ok(trimmed.to_string())
}

pub fn git_rev_exists(repo_root: &Path, rev: &str) -> bool {
    let Ok(clean_rev) = validate_git_rev(rev) else {
        return false;
    };
    let target = format!("{clean_rev}^{{commit}}");
    Command::new("git")
        .args(["-C", &repo_root.to_string_lossy()])
        .args(["rev-parse", "--verify", "--quiet", &target])
        .output()
        .is_ok_and(|out| out.status.success())
}

pub fn git_resolve_tree_blob_sha(
    repo_root: &Path,
    rev: &str,
    rel_path: &str,
) -> Result<Option<String>, CodeIntelError> {
    let clean_rev = validate_git_rev(rev)?;
    let Some(norm) = sanitize_repo_rel_path(rel_path) else {
        return Ok(None);
    };
    if norm.is_empty() {
        return Ok(None);
    }
    let out = Command::new("git")
        .args(["-C", &repo_root.to_string_lossy(), "--literal-pathspecs"])
        .args(["ls-tree", "-z", &clean_rev, "--", &norm])
        .output()
        .map_err(|e| CodeIntelError::Git(format!("git ls-tree failed: {e}")))?;
    if !out.status.success() {
        return Ok(None);
    }
    for chunk in out.stdout.split(|&b| b == 0) {
        if chunk.is_empty() {
            continue;
        }
        let entry = String::from_utf8_lossy(chunk);
        let Some((meta, raw_path)) = entry.split_once('\t') else {
            continue;
        };
        if normalize_rel_path(raw_path) != norm {
            continue;
        }
        let mut meta_parts = meta.split_whitespace();
        let mode = meta_parts.next().unwrap_or("");
        let obj_type = meta_parts.next().unwrap_or("");
        let sha = meta_parts.next().unwrap_or("");
        if obj_type == "blob" && (mode == "100644" || mode == "100755") && !sha.is_empty() {
            return Ok(Some(sha.to_string()));
        }
    }
    Ok(None)
}

pub fn git_cat_file_blob(repo_root: &Path, blob_sha: &str) -> Result<Vec<u8>, CodeIntelError> {
    let out = Command::new("git")
        .args(["-C", &repo_root.to_string_lossy()])
        .args(["cat-file", "blob", blob_sha])
        .output()
        .map_err(|e| CodeIntelError::Git(format!("git cat-file failed: {e}")))?;
    if !out.status.success() {
        return Err(CodeIntelError::Git(format!(
            "git cat-file blob {blob_sha} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    Ok(out.stdout)
}

/// Persistent `git cat-file --batch` reader reusing a single child process across many object reads.
pub struct GitBlobBatchReader {
    stdin: Option<BufWriter<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
    child: Child,
}

impl GitBlobBatchReader {
    pub fn new(repo_root: &Path) -> Result<Self, CodeIntelError> {
        let mut child = Command::new("git")
            .args(["-C", &repo_root.to_string_lossy(), "cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                CodeIntelError::Git(format!("failed to spawn git cat-file --batch: {e}"))
            })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| CodeIntelError::Git("missing stdin on git cat-file --batch".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CodeIntelError::Git("missing stdout on git cat-file --batch".into()))?;
        Ok(Self {
            stdin: Some(BufWriter::new(stdin)),
            stdout: BufReader::new(stdout),
            child,
        })
    }

    pub fn read_object(&mut self, spec: &str) -> Result<Option<Vec<u8>>, CodeIntelError> {
        let clean = spec.trim();
        if clean.is_empty() || clean.contains('\n') || clean.contains('\r') || clean.contains('\0')
        {
            return Err(CodeIntelError::Git(format!(
                "invalid git object spec for batch reader: `{spec}`"
            )));
        }
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| CodeIntelError::Git("batch reader stdin closed".into()))?;
        writeln!(stdin, "{clean}")
            .map_err(|e| CodeIntelError::Git(format!("git cat-file --batch write failed: {e}")))?;
        stdin
            .flush()
            .map_err(|e| CodeIntelError::Git(format!("git cat-file --batch flush failed: {e}")))?;

        let mut header = String::new();
        let n = self.stdout.read_line(&mut header).map_err(|e| {
            CodeIntelError::Git(format!("git cat-file --batch header read failed: {e}"))
        })?;
        if n == 0 {
            return Err(CodeIntelError::Git(
                "unexpected EOF from git cat-file --batch".to_string(),
            ));
        }
        let hdr = header.trim_end_matches(['\r', '\n']);
        if hdr.ends_with(" missing") || hdr.ends_with(" ambiguous") {
            return Ok(None);
        }

        let mut parts = hdr.split_whitespace();
        let _oid = parts.next();
        let obj_type = parts.next().unwrap_or("");
        let size_str = parts.next().unwrap_or("");
        let size: usize = size_str.parse().map_err(|e| {
            CodeIntelError::Git(format!("invalid git cat-file --batch header `{hdr}`: {e}"))
        })?;

        let mut buf = vec![0u8; size];
        self.stdout.read_exact(&mut buf).map_err(|e| {
            CodeIntelError::Git(format!("git cat-file --batch body read failed: {e}"))
        })?;
        let mut lf = [0u8; 1];
        self.stdout.read_exact(&mut lf).map_err(|e| {
            CodeIntelError::Git(format!("git cat-file --batch trailer read failed: {e}"))
        })?;
        if obj_type != "blob" {
            return Ok(None);
        }
        Ok(Some(buf))
    }
}

impl Drop for GitBlobBatchReader {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

pub fn slice_lines(text: &str, start_line: i64, end_line: i64) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() || start_line <= 0 || end_line < start_line {
        return String::new();
    }
    let s = (start_line as usize).saturating_sub(1).min(lines.len());
    let e = (end_line as usize).min(lines.len());
    if s >= e {
        String::new()
    } else {
        lines[s..e].join("\n")
    }
}

fn extract_rust_type_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    match node.kind() {
        "type_identifier" | "identifier" | "primitive_type" => node
            .utf8_text(source)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        "scoped_type_identifier" => node
            .child_by_field_name("name")
            .and_then(|n| extract_rust_type_name(n, source))
            .or_else(|| {
                let mut last = None;
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    if let Some(s) = extract_rust_type_name(child, source) {
                        last = Some(s);
                    }
                }
                last
            }),
        "generic_type" | "reference_type" | "pointer_type" | "parenthesized_type" => node
            .child_by_field_name("type")
            .and_then(|n| extract_rust_type_name(n, source))
            .or_else(|| extract_identifier_text(node, source)),
        _ => extract_identifier_text(node, source),
    }
}

fn extract_ts_symbols(
    node: Node<'_>,
    source: &[u8],
    lines: &[&str],
    lang: &str,
    container_stack: &mut Vec<String>,
    in_callable: bool,
    out: &mut Vec<BlobSymbol>,
) {
    let kind = node.kind();

    // Handle Rust impl blocks (inherent and trait impls, including scoped/generic target types).
    if lang == "rust" && kind == "impl_item" {
        let ty_name = node
            .child_by_field_name("type")
            .and_then(|n| extract_rust_type_name(n, source));
        if let Some(ty) = ty_name {
            let trait_name = node
                .child_by_field_name("trait")
                .and_then(|n| extract_rust_type_name(n, source));
            container_stack.push(ty);
            let pushed_trait = if let Some(tr) = trait_name {
                container_stack.push(tr);
                true
            } else {
                false
            };
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                extract_ts_symbols(
                    child,
                    source,
                    lines,
                    lang,
                    container_stack,
                    in_callable,
                    out,
                );
            }
            if pushed_trait {
                container_stack.pop();
            }
            container_stack.pop();
            return;
        }
    }

    // Handle Go method_declaration with explicit receiver type (e.g. `func (s *PointExpiryService) Expire(...)`)
    if lang == "go" && kind == "method_declaration" {
        if let Some(name) = node
            .child_by_field_name("name")
            .and_then(|n| extract_identifier_text(n, source))
        {
            let recv_name = node
                .child_by_field_name("receiver")
                .and_then(|r| extract_go_receiver_type(r, source));
            let qname = match recv_name {
                Some(r) => format!("{r}.{name}"),
                None => name.clone(),
            };
            out.push(build_symbol_record(
                node,
                source,
                lines,
                qname,
                name,
                SymbolKind::Callable,
            ));
        }
        return;
    }

    // Handle Go type_spec: struct/interface -> Container, other type alias/enum -> Value
    if lang == "go" && kind == "type_spec" {
        if let Some(name) = node
            .child_by_field_name("name")
            .and_then(|n| extract_identifier_text(n, source))
        {
            let type_kind = node.child_by_field_name("type").map(|t| t.kind());
            let sym_kind = if matches!(type_kind, Some("struct_type" | "interface_type")) {
                SymbolKind::Container
            } else {
                SymbolKind::Value
            };
            let qname = qualify_name(container_stack, &name);
            out.push(build_symbol_record(
                node, source, lines, qname, name, sym_kind,
            ));
        }
        return;
    }

    // Handle Go const_spec / var_spec (only at top level when container_stack is empty and not inside callable)
    if lang == "go"
        && !in_callable
        && matches!(kind, "const_spec" | "var_spec")
        && container_stack.is_empty()
    {
        if let Some(name) = node
            .child_by_field_name("name")
            .and_then(|n| extract_identifier_text(n, source))
        {
            out.push(build_symbol_record(
                node,
                source,
                lines,
                name.clone(),
                name,
                SymbolKind::Value,
            ));
        }
        return;
    }

    // Handle JS/TS `const foo = (...) => {}` / `const FOO = ...` (top level only, not inside callable)
    if matches!(lang, "typescript" | "tsx" | "javascript")
        && !in_callable
        && matches!(kind, "lexical_declaration" | "variable_declaration")
        && container_stack.is_empty()
    {
        let is_const = node
            .utf8_text(source)
            .ok()
            .is_some_and(|t| t.trim_start().starts_with("const "));
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "variable_declarator" {
                if let Some(name) = child
                    .child_by_field_name("name")
                    .and_then(|n| extract_identifier_text(n, source))
                {
                    let val_kind = child.child_by_field_name("value").map(|v| v.kind());
                    if matches!(
                        val_kind,
                        Some("arrow_function" | "function_expression" | "function")
                    ) {
                        out.push(build_symbol_record(
                            node,
                            source,
                            lines,
                            name.clone(),
                            name,
                            SymbolKind::Callable,
                        ));
                    } else if is_const {
                        out.push(build_symbol_record(
                            node,
                            source,
                            lines,
                            name.clone(),
                            name,
                            SymbolKind::Value,
                        ));
                    }
                }
            }
        }
        return;
    }

    // Python decorated_definition wraps class_definition / function_definition
    if lang == "python" && kind == "decorated_definition" {
        if let Some(inner) = node.child_by_field_name("definition") {
            let inner_kind = inner.kind();
            if inner_kind == "class_definition" {
                if let Some(name) = inner
                    .child_by_field_name("name")
                    .and_then(|n| extract_identifier_text(n, source))
                {
                    let qname = qualify_name(container_stack, &name);
                    out.push(build_symbol_record(
                        node,
                        source,
                        lines,
                        qname,
                        name.clone(),
                        SymbolKind::Container,
                    ));
                    container_stack.push(name);
                    let mut cursor = inner.walk();
                    for child in inner.children(&mut cursor) {
                        extract_ts_symbols(child, source, lines, lang, container_stack, false, out);
                    }
                    container_stack.pop();
                }
                return;
            } else if inner_kind == "function_definition" {
                if let Some(name) = inner
                    .child_by_field_name("name")
                    .and_then(|n| extract_identifier_text(n, source))
                {
                    let qname = qualify_name(container_stack, &name);
                    out.push(build_symbol_record(
                        node,
                        source,
                        lines,
                        qname,
                        name,
                        SymbolKind::Callable,
                    ));
                }
                return;
            }
        }
    }

    // Generic containers across languages
    if is_container_node(lang, node) {
        if let Some(name) = extract_container_name(node, source) {
            let qname = qualify_name(container_stack, &name);
            out.push(build_symbol_record(
                node,
                source,
                lines,
                qname,
                name.clone(),
                SymbolKind::Container,
            ));
            container_stack.push(name);
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                extract_ts_symbols(child, source, lines, lang, container_stack, false, out);
            }
            container_stack.pop();
            return;
        }
    }

    // Generic callables across languages
    if is_callable_node(lang, kind) {
        if let Some((qname_override, short_name)) = extract_callable_name(lang, node, source) {
            let qname = if qname_override.contains('.') || qname_override.contains("::") {
                qname_override.replace("::", ".")
            } else {
                qualify_name(container_stack, &short_name)
            };
            out.push(build_symbol_record(
                node,
                source,
                lines,
                qname,
                short_name,
                SymbolKind::Callable,
            ));
        }
        // Also recurse in case of nested functions/classes
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            extract_ts_symbols(child, source, lines, lang, container_stack, true, out);
        }
        return;
    }

    // Generic value declarations
    if !in_callable && is_value_node(lang, kind, container_stack.is_empty()) {
        if let Some(name) = extract_value_name(lang, node, source) {
            let qname = qualify_name(container_stack, &name);
            out.push(build_symbol_record(
                node,
                source,
                lines,
                qname,
                name,
                SymbolKind::Value,
            ));
            return;
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        extract_ts_symbols(
            child,
            source,
            lines,
            lang,
            container_stack,
            in_callable,
            out,
        );
    }
}

fn qualify_name(stack: &[String], name: &str) -> String {
    if stack.is_empty() {
        name.to_string()
    } else {
        format!("{}.{name}", stack.join("."))
    }
}

fn is_container_node(lang: &str, node: Node<'_>) -> bool {
    let kind = node.kind();
    match lang {
        "rust" => matches!(
            kind,
            "struct_item" | "enum_item" | "trait_item" | "mod_item"
        ),
        "go" => false,
        "typescript" | "tsx" | "javascript" => matches!(
            kind,
            "class_declaration"
                | "abstract_class_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "internal_module"
        ),
        "python" => kind == "class_definition",
        "csharp" => matches!(
            kind,
            "class_declaration"
                | "struct_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "record_declaration"
        ),
        "php" => matches!(
            kind,
            "class_declaration"
                | "interface_declaration"
                | "trait_declaration"
                | "enum_declaration"
        ),
        "java" => matches!(
            kind,
            "class_declaration"
                | "interface_declaration"
                | "enum_declaration"
                | "record_declaration"
        ),
        "ruby" => matches!(kind, "class" | "module"),
        "c" | "cpp" => {
            matches!(
                kind,
                "struct_specifier" | "class_specifier" | "enum_specifier"
            ) && node.child_by_field_name("body").is_some()
        }
        _ => false,
    }
}

fn is_callable_node(lang: &str, kind: &str) -> bool {
    match lang {
        "rust" => kind == "function_item",
        "go" => kind == "function_declaration",
        "typescript" | "tsx" | "javascript" => matches!(
            kind,
            "function_declaration" | "generator_function_declaration" | "method_definition"
        ),
        "python" => kind == "function_definition",
        "csharp" => matches!(kind, "method_declaration" | "constructor_declaration"),
        "php" => matches!(kind, "function_definition" | "method_declaration"),
        "java" => matches!(kind, "method_declaration" | "constructor_declaration"),
        "ruby" => matches!(kind, "method" | "singleton_method"),
        "c" | "cpp" => kind == "function_definition",
        _ => false,
    }
}

fn is_value_node(lang: &str, kind: &str, at_top_level: bool) -> bool {
    match lang {
        "rust" => matches!(kind, "const_item" | "static_item" | "type_item"),
        "typescript" | "tsx" => kind == "type_alias_declaration" && at_top_level,
        "python" => kind == "assignment" && at_top_level,
        "csharp" => matches!(kind, "enum_member_declaration"),
        "php" => matches!(kind, "const_declaration" | "enum_case"),
        "java" => matches!(kind, "enum_constant" | "constant_declaration"),
        "ruby" => kind == "assignment" && at_top_level,
        "c" | "cpp" => kind == "type_definition" && at_top_level,
        _ => false,
    }
}

fn extract_container_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    if let Some(n) = node.child_by_field_name("name") {
        return extract_identifier_text(n, source);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if matches!(
            child.kind(),
            "identifier" | "type_identifier" | "constant" | "name"
        ) {
            return extract_identifier_text(child, source);
        }
    }
    None
}

fn extract_callable_name(lang: &str, node: Node<'_>, source: &[u8]) -> Option<(String, String)> {
    if matches!(lang, "c" | "cpp") {
        if let Some(decl) = node.child_by_field_name("declarator") {
            let raw = extract_c_declarator_name(decl, source)?;
            let short = raw.rsplit("::").next().unwrap_or(raw.as_str()).to_string();
            return Some((raw, short));
        }
        return None;
    }
    let name_node = node.child_by_field_name("name")?;
    let name = extract_identifier_text(name_node, source)?;
    Some((name.clone(), name))
}

fn extract_c_declarator_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    match node.kind() {
        "identifier" | "field_identifier" | "type_identifier" => {
            node.utf8_text(source).ok().map(|s| s.trim().to_string())
        }
        "qualified_identifier" => node.utf8_text(source).ok().map(|s| {
            s.split_whitespace()
                .collect::<Vec<_>>()
                .join("")
                .trim()
                .to_string()
        }),
        _ => {
            if let Some(inner) = node.child_by_field_name("declarator") {
                return extract_c_declarator_name(inner, source);
            }
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if let Some(found) = extract_c_declarator_name(child, source) {
                    return Some(found);
                }
            }
            None
        }
    }
}

fn extract_value_name(lang: &str, node: Node<'_>, source: &[u8]) -> Option<String> {
    if matches!(lang, "python" | "ruby") && node.kind() == "assignment" {
        let left = node.child_by_field_name("left")?;
        let name = left.utf8_text(source).ok()?.trim().to_string();
        if !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        {
            return Some(name);
        }
        return None;
    }
    if let Some(n) = node.child_by_field_name("name") {
        return extract_identifier_text(n, source);
    }
    if let Some(n) = node.child_by_field_name("declarator") {
        return extract_c_declarator_name(n, source);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if matches!(
            child.kind(),
            "identifier" | "type_identifier" | "const_element" | "name" | "variable_declarator"
        ) {
            if let Some(found) = extract_identifier_text(child, source) {
                return Some(found);
            }
        }
    }
    None
}

fn extract_identifier_text(node: Node<'_>, source: &[u8]) -> Option<String> {
    let kind = node.kind();
    if matches!(
        kind,
        "identifier"
            | "type_identifier"
            | "property_identifier"
            | "field_identifier"
            | "constant"
            | "name"
    ) {
        let s = node.utf8_text(source).ok()?.trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    if let Some(inner) = node.child_by_field_name("name") {
        return extract_identifier_text(inner, source);
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if matches!(
            child.kind(),
            "identifier" | "type_identifier" | "constant" | "name"
        ) {
            if let Some(s) = extract_identifier_text(child, source) {
                return Some(s);
            }
        }
    }
    None
}

fn extract_go_receiver_type(node: Node<'_>, source: &[u8]) -> Option<String> {
    if node.kind() == "type_identifier" {
        return node.utf8_text(source).ok().map(|s| s.trim().to_string());
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(found) = extract_go_receiver_type(child, source) {
            return Some(found);
        }
    }
    None
}

fn build_symbol_record(
    node: Node<'_>,
    source: &[u8],
    lines: &[&str],
    symbol_qname: String,
    symbol_name: String,
    kind: SymbolKind,
) -> BlobSymbol {
    let start_line = node.start_position().row as i64 + 1;
    let end_line = (node.end_position().row as i64 + 1).max(start_line);
    let doc_start_line = find_doc_start_line(lines, start_line);
    let signature = extract_signature(node, source);
    let norm_ast_hash = compute_ts_norm_ast_hash(node, source);
    BlobSymbol {
        symbol_qname,
        symbol_name,
        kind,
        start_line,
        doc_start_line,
        end_line,
        signature,
        norm_ast_hash,
    }
}

fn find_doc_start_line(lines: &[&str], start_line: i64) -> i64 {
    if start_line <= 1 || lines.is_empty() {
        return start_line;
    }
    let mut cur = (start_line as usize).saturating_sub(1); // 0-based index of start_line
    let mut doc_start = start_line;
    let mut in_block_comment = false;

    while cur > 0 {
        let idx = cur - 1;
        let trimmed = lines[idx].trim();
        if trimmed.is_empty() {
            break;
        }
        if in_block_comment {
            if let Some(open_pos) = trimmed.find("/*") {
                if open_pos == 0 {
                    doc_start = (idx + 1) as i64;
                    in_block_comment = false;
                    cur -= 1;
                    continue;
                }
                // Opening comment appeared mid-line after code; do not treat as leading doc.
                break;
            }
            cur -= 1;
            continue;
        }
        if trimmed.ends_with("*/") {
            if let Some(open_pos) = trimmed.find("/*") {
                if open_pos == 0 {
                    doc_start = (idx + 1) as i64;
                    cur -= 1;
                    continue;
                }
                // Inline trailing comment after code (e.g. `int x = 1; /* note */`)
                break;
            }
            in_block_comment = true;
            cur -= 1;
            continue;
        }
        if trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || trimmed.starts_with("--")
            || trimmed.starts_with('@')
        {
            doc_start = (idx + 1) as i64;
            cur -= 1;
            continue;
        }
        break;
    }
    doc_start
}

fn extract_signature(node: Node<'_>, source: &[u8]) -> String {
    let Ok(text) = node.utf8_text(source) else {
        return String::new();
    };
    let mut header = String::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if !header.is_empty() {
            header.push(' ');
        }
        if let Some(brace_pos) = t.find('{') {
            header.push_str(t[..brace_pos].trim());
            break;
        }
        header.push_str(t);
        if header.len() >= 180 || t.ends_with(':') || t.ends_with(';') {
            break;
        }
    }
    let collapsed = header.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(200).collect()
}

fn compute_ts_norm_ast_hash(node: Node<'_>, source: &[u8]) -> String {
    let mut tokens = Vec::new();
    collect_non_comment_leaves(node, source, &mut tokens);
    let normalized = tokens.join(" ");
    sha256_16hex(normalized.as_bytes())
}

fn collect_non_comment_leaves(node: Node<'_>, source: &[u8], out: &mut Vec<String>) {
    let kind = node.kind();
    if node.is_extra() || kind.contains("comment") {
        return;
    }
    if node.child_count() == 0 {
        if let Ok(text) = node.utf8_text(source) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_non_comment_leaves(child, source, out);
    }
}

fn extract_ts_refs(
    root: Node<'_>,
    source: &[u8],
    lang: &str,
    symbols: &[BlobSymbol],
) -> Vec<BlobRef> {
    let mut refs = Vec::new();
    let mut seen: BTreeSet<(String, String, i64, bool, String, String)> = BTreeSet::new();

    // Sort symbols by span length ascending, preferring Callable over Container on equal spans.
    let mut scopes: Vec<&BlobSymbol> = symbols
        .iter()
        .filter(|s| matches!(s.kind, SymbolKind::Callable | SymbolKind::Container))
        .collect();
    scopes.sort_by_key(|s| {
        (
            s.end_line - s.start_line,
            if s.kind == SymbolKind::Callable {
                0u8
            } else {
                1u8
            },
        )
    });

    let mut def_lines: HashMap<(i64, &str), bool> = HashMap::new();
    for sym in symbols {
        def_lines.insert((sym.start_line, sym.symbol_name.as_str()), true);
    }

    let mut call_targets: HashMap<usize, String> = HashMap::new();
    let mut local_decls: HashSet<usize> = HashSet::new();
    collect_call_and_local_context(
        root,
        source,
        lang,
        false,
        &mut call_targets,
        &mut local_decls,
    );

    collect_ts_refs_walk(
        root,
        source,
        &scopes,
        &def_lines,
        &call_targets,
        &local_decls,
        &mut seen,
        &mut refs,
    );
    refs
}

fn collect_call_and_local_context(
    node: Node<'_>,
    source: &[u8],
    lang: &str,
    inside_callable: bool,
    call_targets: &mut HashMap<usize, String>,
    local_decls: &mut HashSet<usize>,
) {
    let kind = node.kind();
    if node.is_extra() || kind.contains("comment") {
        return;
    }

    // Detect call target leaf AST nodes and their qualifiers across languages.
    match kind {
        "call_expression" | "call" | "invocation_expression" | "function_call_expression" => {
            if kind == "call" && lang == "ruby" {
                if let Some(m) = node.child_by_field_name("method") {
                    if let Some((leaf_id, mut qual)) = resolve_leaf_ident(m) {
                        if qual.is_empty() {
                            if let Some(recv) = node.child_by_field_name("receiver") {
                                qual = member_receiver_qualifier(lang, recv, source);
                            }
                        }
                        call_targets.entry(leaf_id).or_insert(qual);
                    }
                }
            } else if let Some(fn_node) = node.child_by_field_name("function") {
                if let Some((leaf_id, qual)) = resolve_call_target(lang, fn_node, source) {
                    call_targets.entry(leaf_id).or_insert(qual);
                }
            }
        }
        "new_expression" => {
            if let Some(ctor) = node.child_by_field_name("constructor") {
                if let Some((leaf_id, qual)) = resolve_call_target(lang, ctor, source) {
                    call_targets.entry(leaf_id).or_insert(qual);
                }
            }
        }
        "method_invocation" => {
            if let Some(m) = node.child_by_field_name("name") {
                if let Some((leaf_id, _)) = resolve_leaf_ident(m) {
                    let qual = node
                        .child_by_field_name("object")
                        .map(|obj| member_receiver_qualifier(lang, obj, source))
                        .unwrap_or_default();
                    call_targets.entry(leaf_id).or_insert(qual);
                }
            }
        }
        "member_call_expression" | "nullsafe_member_call_expression" => {
            if let Some(m) = node.child_by_field_name("name") {
                if let Some((leaf_id, _)) = resolve_leaf_ident(m) {
                    let qual = node
                        .child_by_field_name("object")
                        .map(|obj| member_receiver_qualifier(lang, obj, source))
                        .unwrap_or_else(|| ".".to_string());
                    call_targets.entry(leaf_id).or_insert(qual);
                }
            }
        }
        "scoped_call_expression" => {
            if let Some(m) = node.child_by_field_name("name") {
                if let Some((leaf_id, _)) = resolve_leaf_ident(m) {
                    let qual = node
                        .child_by_field_name("scope")
                        .and_then(|s| extract_scoped_path_raw(s, source))
                        .map(normalize_scoped_qualifier)
                        .unwrap_or_default();
                    call_targets.entry(leaf_id).or_insert(qual);
                }
            }
        }
        "object_creation_expression" => {
            if let Some(ty) = node.child_by_field_name("type") {
                if let Some((leaf_id, qual)) = resolve_call_target(lang, ty, source) {
                    call_targets.entry(leaf_id).or_insert(qual);
                }
            } else {
                let mut cur = node.walk();
                for child in node.children(&mut cur) {
                    if matches!(child.kind(), "name" | "qualified_name") {
                        if let Some((leaf_id, qual)) = resolve_call_target(lang, child, source) {
                            call_targets.entry(leaf_id).or_insert(qual);
                        }
                        break;
                    }
                }
            }
        }
        _ => {}
    }

    // Detect local variable / parameter / binding declaration AST nodes.
    match lang {
        "rust" => match kind {
            "let_declaration" | "parameter" | "for_expression" | "let_condition" => {
                if let Some(pat) = node.child_by_field_name("pattern") {
                    mark_binding_pattern_idents(pat, source, local_decls);
                }
            }
            "field_declaration" => {
                if let Some(n) = node.child_by_field_name("name") {
                    mark_binding_pattern_idents(n, source, local_decls);
                }
            }
            "field_initializer" => {
                if let Some(f) = node.child_by_field_name("field") {
                    mark_binding_pattern_idents(f, source, local_decls);
                }
            }
            "closure_parameters" => {
                let mut cur = node.walk();
                for child in node.children(&mut cur) {
                    mark_binding_pattern_idents(child, source, local_decls);
                }
            }
            "match_arm" => {
                if let Some(pat) = node.child_by_field_name("pattern") {
                    mark_binding_pattern_idents(pat, source, local_decls);
                }
            }
            _ => {}
        },
        "go" => match kind {
            "short_var_declaration" | "range_clause" => {
                if let Some(left) = node.child_by_field_name("left") {
                    mark_binding_pattern_idents(left, source, local_decls);
                }
            }
            "var_spec" if inside_callable => {
                let type_id = node.child_by_field_name("type").map(|n| n.id());
                let val_id = node.child_by_field_name("value").map(|n| n.id());
                let mut cur = node.walk();
                for child in node.children(&mut cur) {
                    if Some(child.id()) != type_id && Some(child.id()) != val_id {
                        mark_binding_pattern_idents(child, source, local_decls);
                    }
                }
            }
            "parameter_declaration" | "variadic_parameter_declaration" => {
                let type_id = node.child_by_field_name("type").map(|n| n.id());
                let mut cur = node.walk();
                for child in node.children(&mut cur) {
                    if Some(child.id()) != type_id {
                        mark_binding_pattern_idents(child, source, local_decls);
                    }
                }
            }
            _ => {}
        },
        "typescript" | "tsx" | "javascript" => match kind {
            "variable_declarator" if inside_callable => {
                if let Some(n) = node.child_by_field_name("name") {
                    mark_binding_pattern_idents(n, source, local_decls);
                }
            }
            "required_parameter" | "optional_parameter" => {
                if let Some(pat) = node
                    .child_by_field_name("pattern")
                    .or_else(|| node.child_by_field_name("name"))
                {
                    mark_binding_pattern_idents(pat, source, local_decls);
                }
            }
            "formal_parameters" => {
                let mut cur = node.walk();
                for child in node.children(&mut cur) {
                    if matches!(
                        child.kind(),
                        "identifier"
                            | "rest_pattern"
                            | "object_pattern"
                            | "array_pattern"
                            | "assignment_pattern"
                    ) {
                        if child.kind() == "assignment_pattern" {
                            if let Some(left) = child.child_by_field_name("left") {
                                mark_binding_pattern_idents(left, source, local_decls);
                            }
                        } else {
                            mark_binding_pattern_idents(child, source, local_decls);
                        }
                    }
                }
            }
            "catch_clause" => {
                if let Some(param) = node.child_by_field_name("parameter") {
                    mark_binding_pattern_idents(param, source, local_decls);
                }
            }
            "for_in_statement" => {
                if let Some(left) = node.child_by_field_name("left") {
                    mark_binding_pattern_idents(left, source, local_decls);
                }
            }
            _ => {}
        },
        "python" => match kind {
            "parameters" | "lambda_parameters" => {
                let mut cur = node.walk();
                for child in node.children(&mut cur) {
                    match child.kind() {
                        "identifier" | "list_splat_pattern" | "dictionary_splat_pattern" => {
                            mark_binding_pattern_idents(child, source, local_decls);
                        }
                        "default_parameter" | "typed_default_parameter" => {
                            if let Some(n) = child.child_by_field_name("name") {
                                mark_binding_pattern_idents(n, source, local_decls);
                            }
                        }
                        "typed_parameter" => {
                            let type_id = child.child_by_field_name("type").map(|n| n.id());
                            let mut sub_cur = child.walk();
                            for sub in child.children(&mut sub_cur) {
                                if Some(sub.id()) != type_id {
                                    mark_binding_pattern_idents(sub, source, local_decls);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "assignment" if inside_callable => {
                if let Some(left) = node.child_by_field_name("left") {
                    mark_simple_lhs_idents(left, source, local_decls);
                }
            }
            "for_statement" => {
                if let Some(left) = node.child_by_field_name("left") {
                    mark_simple_lhs_idents(left, source, local_decls);
                }
            }
            "as_pattern_target" => {
                mark_simple_lhs_idents(node, source, local_decls);
            }
            "keyword_argument" => {
                if let Some(n) = node.child_by_field_name("name") {
                    mark_binding_pattern_idents(n, source, local_decls);
                }
            }
            _ => {}
        },
        "java" | "csharp" | "c" | "cpp" => match kind {
            "variable_declarator" if inside_callable => {
                if let Some(n) = node.child_by_field_name("name") {
                    mark_binding_pattern_idents(n, source, local_decls);
                }
            }
            "init_declarator" if inside_callable => {
                if let Some(decl) = node.child_by_field_name("declarator") {
                    mark_c_decl_leaf(decl, local_decls);
                }
            }
            "formal_parameter" | "parameter" | "catch_formal_parameter" => {
                if let Some(n) = node.child_by_field_name("name") {
                    mark_binding_pattern_idents(n, source, local_decls);
                } else if let Some(decl) = node.child_by_field_name("declarator") {
                    mark_c_decl_leaf(decl, local_decls);
                }
            }
            "parameter_declaration" => {
                if let Some(decl) = node.child_by_field_name("declarator") {
                    mark_c_decl_leaf(decl, local_decls);
                }
            }
            _ => {}
        },
        "php" => match kind {
            "simple_parameter" | "variadic_parameter" => {
                if let Some(n) = node.child_by_field_name("name") {
                    mark_binding_pattern_idents(n, source, local_decls);
                }
            }
            "assignment_expression" if inside_callable => {
                if let Some(left) = node.child_by_field_name("left") {
                    if left.kind() == "variable_name" {
                        mark_binding_pattern_idents(left, source, local_decls);
                    }
                }
            }
            _ => {}
        },
        "ruby" => match kind {
            "assignment" if inside_callable => {
                if let Some(left) = node.child_by_field_name("left") {
                    if left.kind() == "identifier" {
                        local_decls.insert(left.id());
                    }
                }
            }
            "method_parameters" | "block_parameters" => {
                let mut cur = node.walk();
                for child in node.children(&mut cur) {
                    if matches!(
                        child.kind(),
                        "identifier"
                            | "optional_parameter"
                            | "splat_parameter"
                            | "hash_splat_parameter"
                            | "block_parameter"
                            | "keyword_parameter"
                    ) {
                        if let Some(n) = child.child_by_field_name("name") {
                            mark_binding_pattern_idents(n, source, local_decls);
                        } else if child.kind() == "identifier" {
                            local_decls.insert(child.id());
                        }
                    }
                }
            }
            _ => {}
        },
        _ => {}
    }

    let child_inside_callable = inside_callable
        || is_callable_node(lang, kind)
        || (lang == "go" && kind == "method_declaration")
        || matches!(
            kind,
            "closure_expression" | "arrow_function" | "function_expression" | "lambda"
        );

    let mut cur = node.walk();
    for child in node.children(&mut cur) {
        collect_call_and_local_context(
            child,
            source,
            lang,
            child_inside_callable,
            call_targets,
            local_decls,
        );
    }
}

fn is_leaf_ident_kind(kind: &str) -> bool {
    matches!(
        kind,
        "identifier"
            | "type_identifier"
            | "field_identifier"
            | "shorthand_field_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern"
            | "namespace_identifier"
            | "package_identifier"
            | "property_identifier"
            | "constant"
            | "name"
    )
}

fn resolve_leaf_ident(node: Node<'_>) -> Option<(usize, String)> {
    if is_leaf_ident_kind(node.kind()) {
        return Some((node.id(), String::new()));
    }
    if let Some(inner) = node.child_by_field_name("name") {
        return resolve_leaf_ident(inner);
    }
    None
}

fn unwrap_call_target_node(mut node: Node<'_>) -> Node<'_> {
    loop {
        match node.kind() {
            "parenthesized_expression" => {
                let mut next = None;
                let mut cur = node.walk();
                for child in node.children(&mut cur) {
                    if child.is_named() {
                        next = Some(child);
                        break;
                    }
                }
                if let Some(n) = next {
                    node = n;
                } else {
                    break;
                }
            }
            "generic_function" => {
                if let Some(inner) = node.child_by_field_name("function") {
                    node = inner;
                } else {
                    break;
                }
            }
            "generic_name" => {
                if let Some(inner) = node.child_by_field_name("name") {
                    node = inner;
                } else {
                    let mut next = None;
                    let mut cur = node.walk();
                    for child in node.children(&mut cur) {
                        if child.is_named() {
                            next = Some(child);
                            break;
                        }
                    }
                    if let Some(n) = next {
                        node = n;
                    } else {
                        break;
                    }
                }
            }
            _ => break,
        }
    }
    node
}

fn resolve_call_target(lang: &str, target: Node<'_>, source: &[u8]) -> Option<(usize, String)> {
    let node = unwrap_call_target_node(target);
    let kind = node.kind();
    if is_leaf_ident_kind(kind) {
        return Some((node.id(), String::new()));
    }
    match kind {
        "scoped_identifier" | "qualified_identifier" | "qualified_name" => {
            let leaf = node
                .child_by_field_name("name")
                .and_then(|n| resolve_leaf_ident(n).map(|(id, _)| id))
                .or_else(|| {
                    let mut last_id = None;
                    let mut cur = node.walk();
                    for child in node.children(&mut cur) {
                        if is_leaf_ident_kind(child.kind()) {
                            last_id = Some(child.id());
                        }
                    }
                    last_id
                })?;
            let qual = node
                .child_by_field_name("path")
                .or_else(|| node.child_by_field_name("scope"))
                .and_then(|p| extract_scoped_path_raw(p, source))
                .map(normalize_scoped_qualifier)
                .unwrap_or_else(|| {
                    if kind == "qualified_name" {
                        extract_qualified_name_prefix(node, source)
                    } else {
                        String::new()
                    }
                });
            Some((leaf, qual))
        }
        "field_expression" => {
            let field = node.child_by_field_name("field")?;
            let (leaf_id, _) = resolve_leaf_ident(field)?;
            let qual = node
                .child_by_field_name("value")
                .map(|obj| member_receiver_qualifier(lang, obj, source))
                .unwrap_or_else(|| ".".to_string());
            Some((leaf_id, qual))
        }
        "selector_expression" => {
            let field = node.child_by_field_name("field")?;
            let (leaf_id, _) = resolve_leaf_ident(field)?;
            let qual = node
                .child_by_field_name("operand")
                .map(|obj| member_receiver_qualifier(lang, obj, source))
                .unwrap_or_default();
            Some((leaf_id, qual))
        }
        "member_expression" => {
            let prop = node.child_by_field_name("property")?;
            let (leaf_id, _) = resolve_leaf_ident(prop)?;
            let qual = node
                .child_by_field_name("object")
                .map(|obj| member_receiver_qualifier(lang, obj, source))
                .unwrap_or_default();
            Some((leaf_id, qual))
        }
        "attribute" => {
            let attr = node.child_by_field_name("attribute")?;
            let (leaf_id, _) = resolve_leaf_ident(attr)?;
            let qual = node
                .child_by_field_name("object")
                .map(|obj| member_receiver_qualifier(lang, obj, source))
                .unwrap_or_default();
            Some((leaf_id, qual))
        }
        "member_access_expression" => {
            let name = node.child_by_field_name("name")?;
            let (leaf_id, _) = resolve_leaf_ident(name)?;
            let qual = node
                .child_by_field_name("expression")
                .map(|obj| member_receiver_qualifier(lang, obj, source))
                .unwrap_or_default();
            Some((leaf_id, qual))
        }
        _ => resolve_leaf_ident(node),
    }
}

fn extract_qualified_name_prefix(node: Node<'_>, source: &[u8]) -> String {
    if let Ok(text) = node.utf8_text(source) {
        let trimmed = text.trim().trim_start_matches('\\');
        if let Some((prefix, _)) = trimmed.rsplit_once('\\') {
            return prefix.replace('\\', "::");
        }
    }
    String::new()
}

fn extract_scoped_path_raw(node: Node<'_>, source: &[u8]) -> Option<String> {
    match node.kind() {
        "identifier"
        | "type_identifier"
        | "self"
        | "super"
        | "crate"
        | "metavariable"
        | "namespace_identifier"
        | "name"
        | "constant" => node
            .utf8_text(source)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        "generic_type" | "reference_type" | "pointer_type" | "parenthesized_type" => {
            extract_rust_type_name(node, source)
        }
        "scoped_identifier" | "qualified_identifier" | "scoped_type_identifier" => {
            let path = node
                .child_by_field_name("path")
                .or_else(|| node.child_by_field_name("scope"))
                .and_then(|p| extract_scoped_path_raw(p, source));
            let name = node
                .child_by_field_name("name")
                .and_then(|n| extract_scoped_path_raw(n, source));
            match (path, name) {
                (Some(p), Some(n)) => Some(format!("{p}::{n}")),
                (Some(p), None) => Some(p),
                (None, Some(n)) => Some(n),
                (None, None) => None,
            }
        }
        _ => node
            .utf8_text(source)
            .ok()
            .map(|s| s.split('<').next().unwrap_or(s).trim().to_string())
            .filter(|s| !s.is_empty()),
    }
}

fn normalize_scoped_qualifier(raw: String) -> String {
    let trimmed = raw.trim().trim_start_matches("::");
    if trimmed == "crate" || trimmed.is_empty() {
        String::new()
    } else if let Some(rest) = trimmed.strip_prefix("crate::") {
        rest.to_string()
    } else if trimmed == "self" {
        "self_mod".to_string()
    } else if let Some(rest) = trimmed.strip_prefix("self::") {
        format!("self_mod::{rest}")
    } else {
        trimmed.to_string()
    }
}

fn member_receiver_qualifier(lang: &str, recv: Node<'_>, source: &[u8]) -> String {
    let raw = recv.utf8_text(source).ok().map(str::trim).unwrap_or("");
    if matches!(raw, "self" | "Self" | "this" | "$this") {
        return "self".to_string();
    }
    if matches!(
        recv.kind(),
        "identifier" | "type_identifier" | "constant" | "name"
    ) && !raw.is_empty()
        && raw.chars().next().is_some_and(|c| c.is_ascii_uppercase())
    {
        return raw.to_string();
    }
    if matches!(lang, "rust" | "c" | "cpp" | "php") {
        return ".".to_string();
    }
    String::new()
}

fn mark_binding_pattern_idents(node: Node<'_>, source: &[u8], local_decls: &mut HashSet<usize>) {
    let kind = node.kind();
    if matches!(
        kind,
        "type_identifier" | "scoped_type_identifier" | "generic_type" | "primitive_type"
    ) {
        return;
    }
    if matches!(
        kind,
        "identifier"
            | "shorthand_field_identifier"
            | "shorthand_property_identifier_pattern"
            | "field_identifier"
    ) || (kind == "name" && node.parent().is_some_and(|p| p.kind() == "variable_name"))
    {
        if let Ok(text) = node.utf8_text(source) {
            let trimmed = text.trim();
            if trimmed
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
            {
                local_decls.insert(node.id());
            }
        }
        return;
    }
    if matches!(
        kind,
        "struct_pattern" | "tuple_struct_pattern" | "unit_struct_pattern"
    ) {
        let ty_id = node.child_by_field_name("type").map(|n| n.id());
        let path_id = node.child_by_field_name("path").map(|n| n.id());
        let mut cur = node.walk();
        for child in node.children(&mut cur) {
            if Some(child.id()) != ty_id && Some(child.id()) != path_id {
                mark_binding_pattern_idents(child, source, local_decls);
            }
        }
        return;
    }
    if kind == "field_pattern" {
        if let Some(pat) = node.child_by_field_name("pattern") {
            mark_binding_pattern_idents(pat, source, local_decls);
            return;
        }
    }
    if kind == "assignment_pattern" {
        if let Some(left) = node.child_by_field_name("left") {
            mark_binding_pattern_idents(left, source, local_decls);
        }
        return;
    }
    let mut cur = node.walk();
    for child in node.children(&mut cur) {
        mark_binding_pattern_idents(child, source, local_decls);
    }
}

fn mark_simple_lhs_idents(node: Node<'_>, source: &[u8], local_decls: &mut HashSet<usize>) {
    match node.kind() {
        "identifier" => {
            if let Ok(text) = node.utf8_text(source) {
                let trimmed = text.trim();
                if trimmed
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
                {
                    local_decls.insert(node.id());
                }
            }
        }
        "pattern_list"
        | "tuple_pattern"
        | "list_pattern"
        | "parenthesized_list_splat"
        | "list_splat_pattern" => {
            let mut cur = node.walk();
            for child in node.children(&mut cur) {
                mark_simple_lhs_idents(child, source, local_decls);
            }
        }
        _ => {}
    }
}

fn mark_c_decl_leaf(mut node: Node<'_>, local_decls: &mut HashSet<usize>) {
    loop {
        if node.kind() == "identifier" {
            local_decls.insert(node.id());
            break;
        }
        if let Some(inner) = node.child_by_field_name("declarator") {
            node = inner;
        } else {
            break;
        }
    }
}

fn enclosing_for_line(scopes: &[&BlobSymbol], line_no: i64) -> String {
    for sym in scopes {
        if line_no >= sym.start_line && line_no <= sym.end_line {
            return sym.symbol_qname.clone();
        }
    }
    String::new()
}

fn is_sql_noise_keyword(ident: &str) -> bool {
    matches!(
        ident.to_ascii_lowercase().as_str(),
        "select"
            | "from"
            | "where"
            | "set"
            | "values"
            | "into"
            | "join"
            | "update"
            | "delete"
            | "table"
            | "index"
            | "dual"
            | "lateral"
            | "only"
            | "if"
            | "not"
            | "exists"
            | "as"
            | "on"
            | "using"
            | "temp"
            | "temporary"
            | "or"
            | "and"
            | "null"
            | "default"
            | "order"
            | "group"
            | "having"
            | "limit"
            | "union"
            | "all"
            | "distinct"
    )
}

#[allow(clippy::too_many_arguments)]
fn collect_ts_refs_walk(
    node: Node<'_>,
    source: &[u8],
    scopes: &[&BlobSymbol],
    def_lines: &HashMap<(i64, &str), bool>,
    call_targets: &HashMap<usize, String>,
    local_decls: &HashSet<usize>,
    seen: &mut BTreeSet<(String, String, i64, bool, String, String)>,
    out: &mut Vec<BlobRef>,
) {
    let kind = node.kind();
    if node.is_extra() || kind.contains("comment") {
        return;
    }
    let line_no = node.start_position().row as i64 + 1;

    if is_leaf_ident_kind(kind) {
        if let Ok(text) = node.utf8_text(source) {
            let ident = text.trim();
            if is_significant_ident(ident) {
                let mut is_def = def_lines.contains_key(&(line_no, ident));
                if !is_def {
                    if let Some(parent) = node.parent() {
                        if matches!(
                            parent.kind(),
                            "function_definition"
                                | "class_definition"
                                | "async_function_definition"
                        ) {
                            if let Some(name_node) = parent.child_by_field_name("name") {
                                if name_node.id() == node.id() {
                                    is_def = true;
                                }
                            }
                        }
                    }
                }
                let (ref_kind, qualifier) = if is_def {
                    ("def".to_string(), String::new())
                } else if let Some(q) = call_targets.get(&node.id()) {
                    ("call".to_string(), q.clone())
                } else if matches!(
                    kind,
                    "shorthand_field_identifier" | "shorthand_property_identifier_pattern"
                ) || local_decls.contains(&node.id())
                {
                    ("local_decl".to_string(), String::new())
                } else {
                    ("ident".to_string(), String::new())
                };
                let enclosing = enclosing_for_line(scopes, line_no);
                push_unique_ref(
                    ident, enclosing, line_no, is_def, ref_kind, qualifier, seen, out,
                );
            }
        }
        return;
    }

    if matches!(
        kind,
        "string_content"
            | "string_fragment"
            | "multiline_string_fragment"
            | "interpreted_string_literal_content"
            | "raw_string_literal_content"
            | "string_literal_content"
            | "raw_string_content"
            | "template_string"
            | "verbatim_string_literal"
            | "interpreted_string_literal"
            | "raw_string_literal"
            | "string_literal"
            | "string"
    ) {
        if let Ok(text) = node.utf8_text(source) {
            let enclosing = enclosing_for_line(scopes, line_no);
            for cap in SNAKE_REF_RE.captures_iter(text) {
                if let Some(m) = cap.get(1) {
                    let ident = m.as_str();
                    if is_significant_ident(ident) {
                        push_unique_ref(
                            ident,
                            enclosing.clone(),
                            line_no,
                            false,
                            "string".to_string(),
                            String::new(),
                            seen,
                            out,
                        );
                    }
                }
            }
            if SQL_STMT_HINT_RE.is_match(text) {
                let normalized_sql: std::borrow::Cow<'_, str> = if text.contains('\\') {
                    std::borrow::Cow::Owned(text.replace("\\\"", "\"").replace("\\'", "'"))
                } else {
                    std::borrow::Cow::Borrowed(text)
                };
                for cap in SQL_STRING_TABLE_RE.captures_iter(&normalized_sql) {
                    if let Some(m) = cap.get(1) {
                        let ident = m.as_str();
                        if is_significant_ident(ident) && !is_sql_noise_keyword(ident) {
                            push_unique_ref(
                                ident,
                                enclosing.clone(),
                                line_no,
                                false,
                                "string".to_string(),
                                String::new(),
                                seen,
                                out,
                            );
                        }
                    }
                }
            }
        }
        if node.child_count() == 0 {
            return;
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_ts_refs_walk(
            child,
            source,
            scopes,
            def_lines,
            call_targets,
            local_decls,
            seen,
            out,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn push_unique_ref(
    target_name: &str,
    enclosing_qname: String,
    line_no: i64,
    is_definition: bool,
    ref_kind: String,
    qualifier: String,
    seen: &mut BTreeSet<(String, String, i64, bool, String, String)>,
    out: &mut Vec<BlobRef>,
) {
    let key = (
        target_name.to_string(),
        enclosing_qname.clone(),
        line_no,
        is_definition,
        ref_kind.clone(),
        qualifier.clone(),
    );
    if seen.insert(key) {
        out.push(BlobRef {
            target_lower: target_name.to_ascii_lowercase(),
            target_name: target_name.to_string(),
            enclosing_qname,
            line_no,
            is_definition,
            ref_kind,
            qualifier,
        });
    }
}

pub fn is_significant_ident(ident: &str) -> bool {
    if ident.len() < 2 {
        return false;
    }
    !matches!(
        ident.to_ascii_lowercase().as_str(),
        "self"
            | "super"
            | "crate"
            | "this"
            | "true"
            | "false"
            | "null"
            | "nil"
            | "none"
            | "some"
            | "void"
            | "bool"
            | "usize"
            | "isize"
            | "i32"
            | "i64"
            | "u32"
            | "u64"
            | "f32"
            | "f64"
            | "str"
            | "string"
            | "int"
            | "return"
            | "else"
    )
}

fn parse_lexical_fallback(text: &str, lines: &[&str]) -> (Vec<BlobSymbol>, Vec<BlobRef>) {
    let container_re = Regex::new(
        r"^\s*(?:(?:public|private|protected|internal|open|abstract|final|export|pub(?:\([^)]*\))?)\s+)*(?:class|struct|interface|enum|object|trait|module)\s+([A-Za-z_][A-Za-z0-9_]*)",
    )
    .expect("valid container regex");
    let callable_re = Regex::new(
        r"^\s*(?:(?:public|private|protected|internal|static|async|suspend|override|open|final|export|pub(?:\([^)]*\))?)\s+)*(?:fn|func|fun|def|function|sub|procedure)\s+([A-Za-z_][A-Za-z0-9_]*)",
    )
    .expect("valid callable regex");
    let ident_re = Regex::new(r"\b([A-Za-z_][A-Za-z0-9_]{1,})\b").expect("valid ident regex");

    let mut symbols = Vec::new();
    let mut brace_depth = 0i32;
    let mut container_stack: Vec<(String, i32)> = Vec::new();
    let mut pending_blocks: Vec<(usize, i32)> = Vec::new();
    let mut awaiting_brace: Option<(usize, Option<String>)> = None;

    for (idx, raw_line) in lines.iter().enumerate() {
        let line_no = idx as i64 + 1;
        let trimmed = raw_line.trim();
        let is_comment = trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || trimmed.starts_with("--")
            || trimmed.starts_with("/*");

        if !is_comment {
            // Attach Allman-style opening brace on the line immediately following a header.
            if let Some((sym_idx, container_name)) = awaiting_brace.take() {
                if !trimmed.is_empty() && trimmed.starts_with('{') {
                    if let Some(cname) = container_name {
                        container_stack.push((cname, brace_depth + 1));
                    }
                    pending_blocks.push((sym_idx, brace_depth + 1));
                }
            }

            if let Some(cap) = container_re.captures(raw_line) {
                let name = cap[1].to_string();
                let doc_start = find_doc_start_line(lines, line_no);
                let stack_names: Vec<String> =
                    container_stack.iter().map(|(n, _)| n.clone()).collect();
                let qname = qualify_name(&stack_names, &name);
                let sym_idx = symbols.len();
                symbols.push(BlobSymbol {
                    symbol_qname: qname,
                    symbol_name: name.clone(),
                    kind: SymbolKind::Container,
                    start_line: line_no,
                    doc_start_line: doc_start,
                    end_line: line_no,
                    signature: trimmed.chars().take(200).collect(),
                    norm_ast_hash: String::new(),
                });
                if raw_line.contains('{') {
                    container_stack.push((name, brace_depth + 1));
                    pending_blocks.push((sym_idx, brace_depth + 1));
                } else if !trimmed.ends_with(';') {
                    awaiting_brace = Some((sym_idx, Some(name)));
                }
            } else if let Some(cap) = callable_re.captures(raw_line) {
                let name = cap[1].to_string();
                let doc_start = find_doc_start_line(lines, line_no);
                let stack_names: Vec<String> =
                    container_stack.iter().map(|(n, _)| n.clone()).collect();
                let qname = qualify_name(&stack_names, &name);
                let sym_idx = symbols.len();
                symbols.push(BlobSymbol {
                    symbol_qname: qname,
                    symbol_name: name,
                    kind: SymbolKind::Callable,
                    start_line: line_no,
                    doc_start_line: doc_start,
                    end_line: line_no,
                    signature: trimmed.chars().take(200).collect(),
                    norm_ast_hash: String::new(),
                });
                if raw_line.contains('{') {
                    pending_blocks.push((sym_idx, brace_depth + 1));
                } else if !trimmed.ends_with(';') {
                    awaiting_brace = Some((sym_idx, None));
                }
            }
        }

        let opens = raw_line.matches('{').count() as i32;
        let closes = raw_line.matches('}').count() as i32;
        brace_depth = (brace_depth + opens - closes).max(0);

        while let Some(&(_, target_depth)) = pending_blocks.last() {
            if brace_depth < target_depth {
                let (sym_idx, _) = pending_blocks.pop().unwrap();
                symbols[sym_idx].end_line = line_no;
            } else {
                break;
            }
        }
        while let Some((_, c_depth)) = container_stack.last() {
            if brace_depth < *c_depth {
                container_stack.pop();
            } else {
                break;
            }
        }
    }

    let total_lines = lines.len() as i64;
    for (sym_idx, _) in pending_blocks {
        symbols[sym_idx].end_line = total_lines.max(symbols[sym_idx].start_line);
    }

    for sym in &mut symbols {
        let slice = slice_lines(text, sym.start_line, sym.end_line);
        let eff = effective_normalized_lines(&slice).join("\n");
        sym.norm_ast_hash = sha256_16hex(eff.as_bytes());
    }

    let mut refs = Vec::new();
    let mut seen: BTreeSet<(String, String, i64, bool, String, String)> = BTreeSet::new();
    let mut scopes: Vec<&BlobSymbol> = symbols
        .iter()
        .filter(|s| matches!(s.kind, SymbolKind::Callable | SymbolKind::Container))
        .collect();
    scopes.sort_by_key(|s| {
        (
            s.end_line - s.start_line,
            if s.kind == SymbolKind::Callable {
                0u8
            } else {
                1u8
            },
        )
    });

    let mut def_lines: HashMap<(i64, &str), bool> = HashMap::new();
    for sym in &symbols {
        def_lines.insert((sym.start_line, sym.symbol_name.as_str()), true);
    }

    for (idx, line) in lines.iter().enumerate() {
        let line_no = idx as i64 + 1;
        let trimmed = line.trim();
        if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("--") {
            continue;
        }
        let enclosing = enclosing_for_line(&scopes, line_no);
        for cap in ident_re.captures_iter(line) {
            let Some(m) = cap.get(1) else {
                continue;
            };
            let ident = m.as_str();
            if is_significant_ident(ident) {
                let is_def = def_lines.contains_key(&(line_no, ident));
                let before = line[..m.start()].trim_end();
                let after = line[m.end()..].trim_start();
                let prev_word = before
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .rfind(|w| !w.is_empty())
                    .unwrap_or("");
                let is_decl_kw = matches!(
                    prev_word,
                    "fn" | "func"
                        | "fun"
                        | "def"
                        | "function"
                        | "sub"
                        | "procedure"
                        | "class"
                        | "struct"
                        | "interface"
                        | "enum"
                        | "trait"
                        | "module"
                        | "let"
                        | "var"
                        | "const"
                );
                let is_local_kw =
                    !enclosing.is_empty() && matches!(prev_word, "let" | "var" | "const");
                let (ref_kind, qualifier) = if is_def {
                    ("def".to_string(), String::new())
                } else if is_local_kw {
                    ("local_decl".to_string(), String::new())
                } else if !is_decl_kw && after.starts_with('(') {
                    let qual = if let Some(b) = before.strip_suffix("::") {
                        let scope_part = b
                            .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != ':')
                            .next()
                            .unwrap_or("")
                            .trim_matches(':');
                        normalize_scoped_qualifier(scope_part.to_string())
                    } else if let Some(b) = before.strip_suffix('.') {
                        let recv_part = b
                            .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                            .next()
                            .unwrap_or("");
                        if matches!(recv_part, "self" | "Self" | "this") {
                            "self".to_string()
                        } else if recv_part
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_uppercase())
                        {
                            recv_part.to_string()
                        } else {
                            String::new()
                        }
                    } else {
                        String::new()
                    };
                    ("call".to_string(), qual)
                } else {
                    ("ident".to_string(), String::new())
                };
                push_unique_ref(
                    ident,
                    enclosing.clone(),
                    line_no,
                    is_def,
                    ref_kind,
                    qualifier,
                    &mut seen,
                    &mut refs,
                );
            }
        }
    }

    (symbols, refs)
}

/// Helper to load a blob's symbol map keyed by `symbol_qname` for commit diffing.
pub fn symbols_by_qname(parsed: &ParsedBlob) -> BTreeMap<String, BlobSymbol> {
    let mut map = BTreeMap::new();
    for sym in &parsed.symbols {
        map.entry(sym.symbol_qname.clone())
            .or_insert_with(|| sym.clone());
    }
    map
}

/// Group all extracted symbols by `symbol_qname` without discarding overloads or repeated trait impls.
pub fn symbols_grouped_by_qname(parsed: &ParsedBlob) -> BTreeMap<String, Vec<BlobSymbol>> {
    let mut map: BTreeMap<String, Vec<BlobSymbol>> = BTreeMap::new();
    for sym in &parsed.symbols {
        map.entry(sym.symbol_qname.clone())
            .or_default()
            .push(sym.clone());
    }
    map
}

/// Compute a deterministic hash for one or more symbols sharing a `symbol_qname`.
pub fn hash_symbol_group(syms: &[BlobSymbol]) -> String {
    if syms.len() == 1 {
        return syms[0].norm_ast_hash.clone();
    }
    let mut parts: Vec<String> = syms
        .iter()
        .map(|s| format!("{}={}", s.signature, s.norm_ast_hash))
        .collect();
    parts.sort();
    sha256_16hex(parts.join("\n").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue27_rust_ast_distinguishes_calls_qualifiers_and_local_decls() {
        let src = r#"
pub fn tokenize_for_index(input: &str) -> String {
    let run = Vec::<String>::new();
    let mut buf = Vec::new();
    let _idx = CodeIndex::new();
    let _helper = Self::new();
    let _s = self.helper();
    let _r = buf.run();
    okf::sync_okf();
    std::fs::read("a").ok();
    expire_exchange_points(input);
    run.push("x".to_string());
    String::new()
}
"#;
        let parsed = parse_source_in_memory("src/engine/tok.rs", src.as_bytes());
        let has_ref = |name: &str, rk: &str, qual: &str| {
            parsed
                .refs
                .iter()
                .any(|r| r.target_name == name && r.ref_kind == rk && r.qualifier == qual)
        };

        assert!(has_ref("tokenize_for_index", "def", ""));
        assert!(has_ref("input", "local_decl", ""));
        assert!(has_ref("run", "local_decl", ""));
        assert!(has_ref("buf", "local_decl", ""));
        assert!(!parsed
            .refs
            .iter()
            .any(|r| r.target_name == "run" && r.line_no == 3 && r.ref_kind == "call"));
        assert!(has_ref("new", "call", "Vec"));
        assert!(has_ref("new", "call", "CodeIndex"));
        assert!(has_ref("new", "call", "Self"));
        assert!(has_ref("helper", "call", "self"));
        assert!(has_ref("run", "call", "."));
        assert!(has_ref("sync_okf", "call", "okf"));
        assert!(has_ref("read", "call", "std::fs"));
        assert!(has_ref("expire_exchange_points", "call", ""));
        assert!(has_ref("push", "call", "."));
    }

    #[test]
    fn issue27_multilang_ast_extracts_calls_and_local_decls() {
        let go_src = r#"
package main
func RunBatch(limit int) {
    run := "x"
    var localTmp = 1
    PityService.Expire(limit)
    helper(run, localTmp)
}
"#;
        let go_parsed = parse_source_in_memory("handler/batch.go", go_src.as_bytes());
        assert!(go_parsed
            .refs
            .iter()
            .any(|r| r.target_name == "limit" && r.ref_kind == "local_decl"));
        assert!(go_parsed
            .refs
            .iter()
            .any(|r| r.target_name == "run" && r.ref_kind == "local_decl"));
        assert!(go_parsed
            .refs
            .iter()
            .any(|r| r.target_name == "localTmp" && r.ref_kind == "local_decl"));
        assert!(go_parsed.refs.iter().any(|r| r.target_name == "Expire"
            && r.ref_kind == "call"
            && r.qualifier == "PityService"));
        assert!(go_parsed
            .refs
            .iter()
            .any(|r| r.target_name == "helper" && r.ref_kind == "call"));

        let py_src = r#"
def process(run, limit: int = 10):
    local_var = limit
    PityService.expire(run)
    helper(local_var)
"#;
        let py_parsed = parse_source_in_memory("svc/pity.py", py_src.as_bytes());
        assert!(py_parsed
            .refs
            .iter()
            .any(|r| r.target_name == "run" && r.ref_kind == "local_decl"));
        assert!(py_parsed
            .refs
            .iter()
            .any(|r| r.target_name == "limit" && r.ref_kind == "local_decl"));
        assert!(py_parsed
            .refs
            .iter()
            .any(|r| r.target_name == "local_var" && r.ref_kind == "local_decl"));
        assert!(py_parsed.refs.iter().any(|r| r.target_name == "expire"
            && r.ref_kind == "call"
            && r.qualifier == "PityService"));
        assert!(py_parsed
            .refs
            .iter()
            .any(|r| r.target_name == "helper" && r.ref_kind == "call"));

        let ts_src = r#"
export function runFlow(argVal: number) {
    const localRun = new CodeIndex();
    return expirePoints(argVal, localRun);
}
"#;
        let ts_parsed = parse_source_in_memory("src/flow.ts", ts_src.as_bytes());
        assert!(ts_parsed
            .refs
            .iter()
            .any(|r| r.target_name == "argVal" && r.ref_kind == "local_decl"));
        assert!(ts_parsed
            .refs
            .iter()
            .any(|r| r.target_name == "localRun" && r.ref_kind == "local_decl"));
        assert!(ts_parsed
            .refs
            .iter()
            .any(|r| r.target_name == "CodeIndex" && r.ref_kind == "call"));
        assert!(ts_parsed
            .refs
            .iter()
            .any(|r| r.target_name == "expirePoints" && r.ref_kind == "call"));
    }

    #[test]
    fn issue27_shorthand_namespace_package_and_php_ref_kinds() {
        let rust_src = r#"struct Boxed { bar_field: i32 }
fn pat(f: Boxed) -> i32 {
    let Boxed { bar_field } = f;
    bar_field
}
fn lit(bar_field: i32) -> Boxed {
    Boxed { bar_field }
}
"#;
        let rust_parsed = parse_source_in_memory("src/shorthand.rs", rust_src.as_bytes());
        assert!(
            rust_parsed.refs.iter().any(|r| r.target_name == "bar_field"
                && r.line_no == 3
                && r.ref_kind == "local_decl"),
            "Rust shorthand_field_identifier in field_pattern must be local_decl: {:?}",
            rust_parsed.refs
        );
        assert!(
            rust_parsed
                .refs
                .iter()
                .any(|r| r.target_name == "bar_field" && r.line_no == 7 && r.ref_kind == "ident"),
            "Rust shorthand_field_initializer must be ident: {:?}",
            rust_parsed.refs
        );

        let ts_src = "export function f(obj: { ts_short: number }) {\n    const { ts_short } = obj;\n    const o = { ts_short };\n    return o;\n}\n";
        let ts_parsed = parse_source_in_memory("src/short.ts", ts_src.as_bytes());
        assert!(
            ts_parsed.refs.iter().any(|r| r.target_name == "ts_short"
                && r.line_no == 2
                && r.ref_kind == "local_decl"),
            "TS shorthand_property_identifier_pattern must be local_decl: {:?}",
            ts_parsed.refs
        );
        assert!(
            ts_parsed
                .refs
                .iter()
                .any(|r| r.target_name == "ts_short" && r.line_no == 3 && r.ref_kind == "ident"),
            "TS shorthand_property_identifier must be ident: {:?}",
            ts_parsed.refs
        );

        let go_src = "package go_pkg_tok\ntype Item struct{}\nvar g go_pkg_tok.Item\n";
        let go_parsed = parse_source_in_memory("src/pkg.go", go_src.as_bytes());
        assert!(
            go_parsed
                .refs
                .iter()
                .any(|r| r.target_name == "go_pkg_tok" && r.line_no == 1),
            "Go package_identifier declaration must index in blob_refs: {:?}",
            go_parsed.refs
        );
        assert!(
            go_parsed
                .refs
                .iter()
                .any(|r| r.target_name == "go_pkg_tok" && r.line_no == 3),
            "Go qualified package_identifier must index in blob_refs: {:?}",
            go_parsed.refs
        );

        let cpp_src = "namespace my_ns {\nint helper() { return 1; }\n}\nint caller() { return my_ns::helper(); }\n";
        let cpp_parsed = parse_source_in_memory("src/ns.cpp", cpp_src.as_bytes());
        assert!(
            cpp_parsed
                .refs
                .iter()
                .any(|r| r.target_name == "my_ns" && r.line_no == 1)
                && cpp_parsed
                    .refs
                    .iter()
                    .any(|r| r.target_name == "my_ns" && r.line_no == 4),
            "C++ namespace_identifier must index in blob_refs: {:?}",
            cpp_parsed.refs
        );

        let php_src = "<?php\nfunction php_fn() {\n    $run = 1;\n    return $run;\n}\n";
        let php_parsed = parse_source_in_memory("src/noise.php", php_src.as_bytes());
        assert!(
            php_parsed
                .refs
                .iter()
                .any(|r| r.target_name == "run" && r.line_no == 3 && r.ref_kind == "local_decl"),
            "PHP `$run = 1` assignment must be local_decl: {:?}",
            php_parsed.refs
        );
        assert!(
            php_parsed
                .refs
                .iter()
                .any(|r| r.target_name == "run" && r.line_no == 4 && r.ref_kind == "ident"),
            "PHP `return $run` read must remain ident: {:?}",
            php_parsed.refs
        );
    }
}
