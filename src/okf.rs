use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_yaml_ng::{Mapping, Value as YamlValue};
use tar::{Archive, Builder, EntryType};
use thiserror::Error;
use walkdir::WalkDir;

use crate::code_intel::{
    self, git_rev_exists, hash_symbol_group, list_files_at_ref, resolve_parsed_at_ref_ro,
    sha256_16hex, symbols_grouped_by_qname,
};
use crate::config::{normalize_rel_path, sanitize_repo_rel_path, CompiledConfig, ConfigError};
use crate::doc_ingest;
use crate::git_ingest;
use crate::schema_ingest;
use crate::store::{insert_fts_row_on_conn, FtsEntry, Store, StoreError};

static FOOTNOTE_REF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[\^([A-Za-z0-9_.-]+)\]").expect("valid footnote regex"));
static FOOTNOTE_DEF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\[\^[A-Za-z0-9_.-]+\]:").expect("valid footnote def regex"));
static MD_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"!?\[[^\]]*\]\(([^)]+)\)").expect("valid md link regex"));
static MD_HEADING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(#{1,6})\s+(.+?)(?:\s+#+\s*|\s*)$").expect("valid heading regex")
});
static LOG_DATE_HEADING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^##\s+\d{4}-\d{2}-\d{2}\b").expect("valid log date heading regex")
});
static BACKTICK_SPAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`([^`\n]+)`").expect("valid backtick regex"));

#[derive(Debug, Error)]
pub enum OkfError {
    #[error("config error: {0}")]
    Config(#[from] ConfigError),

    #[error("store error: {0}")]
    Store(#[from] StoreError),

    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("code_intel error: {0}")]
    CodeIntel(#[from] code_intel::CodeIntelError),

    #[error("git error: {0}")]
    Git(#[from] git_ingest::GitIngestError),

    #[error("yaml error: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid concept path or ID `{path}`: {reason}")]
    InvalidPath { path: String, reason: String },

    #[error("concept not found: `{0}`")]
    NotFound(String),

    #[error("invalid arguments: {0}")]
    InvalidInput(String),

    #[error("invalid archive entry `{0}`")]
    UnsafeArchive(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CitedLocation {
    pub line: usize,
    pub heading: String,
}

#[derive(Debug, Clone)]
pub struct ParsedSource {
    pub id: String,
    pub resource: String,
    pub title: String,
    pub recorded_hash: Option<String>,
    pub recorded_commit: Option<String>,
    pub cited_lines: Vec<CitedLocation>,
}

#[derive(Debug, Clone)]
pub struct ParsedConcept {
    pub concept_id: String,
    pub file_path: String, // repo-relative POSIX path
    pub abs_path: PathBuf,
    pub mtime_ns: i64,
    pub concept_type: String,
    pub title: String,
    pub description: String,
    pub status: String,
    pub superseded_by: Option<String>,
    pub trust_tier: String,
    pub generated_by: Option<String>,
    pub generated_at: Option<String>,
    pub verified_at: Option<String>,
    pub stale_after: Option<String>,
    pub tags: Vec<String>,
    pub aliases: Vec<String>,
    pub body_text: String,
    pub body_start_line: usize,
    pub char_count: usize,
    pub sources: Vec<ParsedSource>,
    pub links: Vec<String>,
    pub frontmatter_missing_type: bool,
}

#[derive(Debug, Clone, Default)]
pub struct OkfSyncStats {
    pub concepts_indexed: usize,
    pub sources_indexed: usize,
    pub links_indexed: usize,
    pub alias_entries_indexed: usize,
    pub non_concept_md_skipped: usize,
    pub invalid_concepts: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct CheckIssue {
    pub concept_id: String,
    pub file_path: String,
    pub layer: u8,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct CheckReport {
    pub checked_files: usize,
    pub clean_files: usize,
    pub issues: Vec<CheckIssue>,
}

#[derive(Debug, Clone)]
pub struct MutationOutcome {
    pub action: String,
    pub concept_ids: Vec<String>,
    pub summary: String,
    pub discovered_count: usize,
    pub refreshed_count: usize,
}

#[derive(Debug, Clone)]
pub struct WriteRequest {
    pub concept_id: String,
    pub concept_type: Option<String>,
    pub title: Option<String>,
    pub desc: Option<String>,
    pub tags: Option<Vec<String>>,
    pub aliases: Option<Vec<String>>,
    pub sources: Vec<(String, String)>, // (id, uri)
    pub status: Option<String>,
    pub by: Option<String>,
    pub body: Option<String>,
}

#[derive(Debug, Clone)]
enum FrontmatterSplit {
    NoFrontmatter,
    Valid {
        mapping: Mapping,
        body: String,
        body_start_line: usize,
    },
    InvalidYaml(String),
}

#[derive(Debug, Clone)]
enum SourceResolve {
    Resolved {
        hash: String,
        commit_short: Option<String>,
        canonical_path: String,
        canonical_symbol: Option<String>,
    },
    ValidTicket,
    ExternalUrl,
    MissingFile {
        raw_path: String,
        symbol: Option<String>,
    },
    MissingSymbol {
        path: String,
        symbol: String,
    },
    MissingTable {
        table: String,
    },
    MissingColumns {
        table: String,
        missing: Vec<String>,
    },
    MissingDoc {
        raw_target: String,
    },
    MissingTicket {
        ticket_id: String,
    },
    InvalidUri(String),
}

fn allow_bundle_entry(cfg: &CompiledConfig, entry: &walkdir::DirEntry) -> bool {
    if entry.file_type().is_symlink() {
        return false;
    }
    if entry.depth() > 0 && entry.file_name().to_string_lossy() == ".git" {
        return false;
    }
    let repo_rel = bundle_file_repo_rel(cfg, entry.path());
    if let Some(norm) = sanitize_repo_rel_path(&repo_rel) {
        if !norm.is_empty() {
            if entry.file_type().is_dir() {
                if cfg.is_excluded_dir(&norm) {
                    return false;
                }
            } else if cfg.is_excluded(&norm) {
                return false;
            }
        }
    }
    true
}

struct AnchoredTargets {
    code_paths: HashSet<String>,
    symbols: HashSet<String>,
    tables: HashSet<String>,
}

impl AnchoredTargets {
    fn from_uris(cfg: &CompiledConfig, uris: &[String]) -> Self {
        let mut out = Self {
            code_paths: HashSet::new(),
            symbols: HashSet::new(),
            tables: HashSet::new(),
        };
        for uri in uris {
            out.insert_uri(cfg, uri);
        }
        out
    }

    fn insert_uri(&mut self, cfg: &CompiledConfig, uri: &str) {
        let Some((scheme, rest)) = uri.trim().split_once("://") else {
            return;
        };
        match scheme.to_ascii_lowercase().as_str() {
            "db" => {
                let tbl = rest.split('#').next().unwrap_or("").trim();
                if !tbl.is_empty() {
                    self.tables.insert(tbl.to_ascii_lowercase());
                }
            }
            "code" => {
                let (raw_path, opt_sym) = match rest.split_once('#') {
                    Some((p, s)) => (p.trim(), Some(s.trim()).filter(|x| !x.is_empty())),
                    None => (rest.trim(), None),
                };
                if !raw_path.is_empty() {
                    for cand in build_code_candidate_paths(cfg, raw_path) {
                        self.code_paths.insert(cand.to_ascii_lowercase());
                    }
                    let stripped = cfg.strip_display_prefix(raw_path);
                    if !stripped.is_empty() {
                        self.code_paths.insert(stripped.to_ascii_lowercase());
                    }
                }
                if let Some(sym) = opt_sym {
                    let sym_l = sym.to_ascii_lowercase();
                    self.symbols.insert(sym_l.clone());
                    if let Some((_, leaf)) = sym_l.rsplit_once('.') {
                        if !leaf.is_empty() {
                            self.symbols.insert(leaf.to_string());
                        }
                    }
                    if let Some((_, leaf)) = sym_l.rsplit_once("::") {
                        if !leaf.is_empty() {
                            self.symbols.insert(leaf.to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn find_inline_code_span(line: &str, open_byte: usize) -> Option<(usize, usize, usize)> {
    let bytes = line.as_bytes();
    let n = bytes.len();
    if open_byte >= n || bytes[open_byte] != b'`' {
        return None;
    }
    let mut open_end = open_byte;
    while open_end < n && bytes[open_end] == b'`' {
        open_end += 1;
    }
    let k = open_end - open_byte;
    let mut i = open_end;
    while i < n {
        if bytes[i] == b'`' {
            let run_start = i;
            while i < n && bytes[i] == b'`' {
                i += 1;
            }
            if i - run_start == k {
                return Some((open_end, run_start, i));
            }
        } else {
            i += 1;
        }
    }
    None
}

fn strip_inline_code_spans(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    let bytes = line.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'`' {
            if let Some((_, _, close_end)) = find_inline_code_span(line, i) {
                for _ in i..close_end {
                    out.push(' ');
                }
                i = close_end;
                continue;
            }
            while i < bytes.len() && bytes[i] == b'`' {
                out.push('`');
                i += 1;
            }
            continue;
        }
        let ch = line[i..].chars().next().expect("valid char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn inject_footnote_outside_fences(body: &mut String, tok: &str, footnote_marker: &str) {
    let had_trailing_nl = body.ends_with('\n');
    let mut lines: Vec<String> = body.lines().map(ToString::to_string).collect();
    let mut fence_state: Option<(char, usize)> = None;
    let mut injected = false;

    for line in lines.iter_mut() {
        let trimmed = line.trim_start();
        if let Some((fc, flen)) = fence_state {
            let run = trimmed.chars().take_while(|&c| c == fc).count();
            if run >= flen && trimmed.trim_start_matches(fc).trim().is_empty() {
                fence_state = None;
            }
            continue;
        }
        let bt = trimmed.chars().take_while(|&c| c == '`').count();
        if bt >= 3 {
            fence_state = Some(('`', bt));
            continue;
        }
        let ti = trimmed.chars().take_while(|&c| c == '~').count();
        if ti >= 3 {
            fence_state = Some(('~', ti));
            continue;
        }

        let mut i = 0usize;
        while i < line.len() {
            if line.as_bytes()[i] == b'`' {
                if let Some((content_start, content_end, close_end)) =
                    find_inline_code_span(line, i)
                {
                    if line[content_start..content_end].trim() == tok {
                        if !line[close_end..].starts_with(footnote_marker) {
                            line.insert_str(close_end, footnote_marker);
                        }
                        injected = true;
                        break;
                    }
                    i = close_end;
                    continue;
                }
                while i < line.len() && line.as_bytes()[i] == b'`' {
                    i += 1;
                }
                continue;
            }
            let ch = line[i..].chars().next().expect("valid char boundary");
            i += ch.len_utf8();
        }
        if injected {
            break;
        }
    }

    if injected {
        let mut rebuilt = lines.join("\n");
        if had_trailing_nl {
            rebuilt.push('\n');
        }
        *body = rebuilt;
    }
}

/// Count concept Markdown files under the OKF bundle (excluding reserved index.md and log.md).
pub fn count_bundle_concepts(cfg: &CompiledConfig) -> usize {
    let Ok(bundle_dir) = ensure_bundle_dir_safe(cfg) else {
        return 0;
    };
    if !bundle_dir.is_dir() {
        return 0;
    }
    let mut count = 0usize;
    for entry in WalkDir::new(&bundle_dir)
        .follow_root_links(false)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| allow_bundle_entry(cfg, e))
        .flatten()
    {
        if entry.file_type().is_symlink() || !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let rel = path.strip_prefix(&bundle_dir).unwrap_or(path);
        if rel.components().count() == 1 {
            if let Some(name) = rel.file_name().and_then(|n| n.to_str()) {
                if name == "index.md" || name == "log.md" {
                    continue;
                }
            }
        }
        if let Ok(text) = fs::read_to_string(path) {
            if matches!(split_frontmatter(&text), FrontmatterSplit::Valid { .. }) {
                count += 1;
            }
        }
    }
    count
}

pub fn compute_bundle_signature(cfg: &CompiledConfig) -> String {
    let Ok(bundle_dir) = ensure_bundle_dir_safe(cfg) else {
        return "none".to_string();
    };
    if !bundle_dir.is_dir() {
        return "none".to_string();
    }
    let mut entries = Vec::new();
    for entry in WalkDir::new(&bundle_dir)
        .follow_root_links(false)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| allow_bundle_entry(cfg, e))
        .flatten()
    {
        if entry.file_type().is_symlink() || !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let rel = path
            .strip_prefix(&bundle_dir)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        if let Ok(meta) = entry.metadata() {
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            entries.push(format!("{rel}:{mtime_ns}:{}", meta.len()));
        }
    }
    entries.sort();
    if entries.is_empty() {
        "empty".to_string()
    } else {
        sha256_16hex(entries.join("\n").as_bytes())
    }
}

pub fn adapters_ready(cfg: &CompiledConfig, store: &Store) -> bool {
    code_intel::is_ready(cfg, store)
        && git_ingest::is_ready(cfg, store)
        && schema_ingest::is_ready(cfg, store)
        && doc_ingest::is_ready(cfg, store)
}

/// Normalize a caller-provided concept ID or path into a bundle-relative concept ID (without `.md`).
pub fn normalize_concept_arg(
    cfg: &CompiledConfig,
    raw: &str,
    allow_reserved: bool,
) -> Result<String, OkfError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.contains('\\') {
        return Err(OkfError::InvalidPath {
            path: raw.to_string(),
            reason: "empty, null byte, or backslash not allowed".to_string(),
        });
    }

    let bundle_dir = cfg.okf_bundle_dir();
    let candidate_path = Path::new(trimmed);
    let rel_str = if candidate_path.is_absolute() {
        let canon_bundle = bundle_dir
            .canonicalize()
            .map_err(|e| OkfError::InvalidPath {
                path: raw.to_string(),
                reason: format!("bundle directory does not exist ({e})"),
            })?;
        let canon_target = match candidate_path.canonicalize() {
            Ok(p) => p,
            Err(_) => {
                // Allow nonexistent leaf file inside an existing directory under bundle_dir.
                let parent = candidate_path
                    .parent()
                    .ok_or_else(|| OkfError::InvalidPath {
                        path: raw.to_string(),
                        reason: "absolute path outside bundle".to_string(),
                    })?;
                let file_name =
                    candidate_path
                        .file_name()
                        .ok_or_else(|| OkfError::InvalidPath {
                            path: raw.to_string(),
                            reason: "missing file name".to_string(),
                        })?;
                parent
                    .canonicalize()
                    .map_err(|_| OkfError::InvalidPath {
                        path: raw.to_string(),
                        reason: "absolute path outside bundle".to_string(),
                    })?
                    .join(file_name)
            }
        };
        if !canon_target.starts_with(&canon_bundle) {
            return Err(OkfError::InvalidPath {
                path: raw.to_string(),
                reason: "path escapes OKF bundle directory".to_string(),
            });
        }
        canon_target
            .strip_prefix(&canon_bundle)
            .map_err(|_| OkfError::InvalidPath {
                path: raw.to_string(),
                reason: "path escapes OKF bundle directory".to_string(),
            })?
            .to_string_lossy()
            .replace('\\', "/")
    } else {
        // Reject explicit traversal before sanitization.
        if Path::new(trimmed).components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            return Err(OkfError::InvalidPath {
                path: raw.to_string(),
                reason: "path traversal or root prefix is forbidden".to_string(),
            });
        }
        let mut s = normalize_rel_path(trimmed);
        while let Some(rest) = s.strip_prefix("./") {
            s = rest.to_string();
        }
        let bundle_rel = sanitize_repo_rel_path(&cfg.raw.project.okf_bundle).unwrap_or_default();
        if !bundle_rel.is_empty() && s.starts_with(&format!("{bundle_rel}/")) {
            s = s[bundle_rel.len() + 1..].to_string();
        }
        s
    };

    if rel_str.is_empty()
        || rel_str.starts_with('/')
        || rel_str
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == ".." || seg == ".git")
    {
        return Err(OkfError::InvalidPath {
            path: raw.to_string(),
            reason: "invalid segment in concept identifier".to_string(),
        });
    }

    let id = rel_str.strip_suffix(".md").unwrap_or(&rel_str).to_string();
    if id.is_empty() {
        return Err(OkfError::InvalidPath {
            path: raw.to_string(),
            reason: "empty concept identifier".to_string(),
        });
    }
    if !allow_reserved && (id == "index" || id == "log") {
        return Err(OkfError::InvalidPath {
            path: raw.to_string(),
            reason: "cannot overwrite reserved bundle file index.md or log.md directly".to_string(),
        });
    }
    Ok(id)
}

fn ensure_no_symlink_components(base: &Path, rel_parts: &[&str]) -> Result<(), OkfError> {
    let mut cur = base.to_path_buf();
    if let Ok(meta) = fs::symlink_metadata(&cur) {
        if meta.file_type().is_symlink() {
            return Err(OkfError::InvalidPath {
                path: cur.display().to_string(),
                reason: "bundle directory cannot be a symlink".to_string(),
            });
        }
    }
    for part in rel_parts {
        cur.push(part);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(OkfError::InvalidPath {
                    path: cur.display().to_string(),
                    reason: "symlink inside OKF bundle path is forbidden".to_string(),
                });
            }
        }
    }
    Ok(())
}

fn ensure_bundle_dir_safe(cfg: &CompiledConfig) -> Result<PathBuf, OkfError> {
    let bundle_dir = cfg.okf_bundle_dir();
    let raw_bundle = cfg.raw.project.okf_bundle.trim();
    if Path::new(raw_bundle).is_relative() {
        let mut cur = cfg.repo_root.clone();
        for comp in Path::new(raw_bundle).components() {
            match comp {
                Component::Normal(s) => {
                    cur.push(s);
                    if let Ok(meta) = fs::symlink_metadata(&cur) {
                        if meta.file_type().is_symlink() {
                            return Err(OkfError::InvalidPath {
                                path: cur.display().to_string(),
                                reason: "symlink inside OKF bundle path is forbidden".to_string(),
                            });
                        }
                    }
                }
                Component::CurDir => {}
                _ => {
                    cur.push(comp);
                }
            }
        }
    }
    ensure_no_symlink_components(&bundle_dir, &[])?;
    Ok(bundle_dir)
}

fn concept_abs_path(cfg: &CompiledConfig, concept_id: &str) -> Result<PathBuf, OkfError> {
    let bundle_dir = ensure_bundle_dir_safe(cfg)?;
    let rel_md = format!("{concept_id}.md");
    let parts: Vec<&str> = rel_md.split('/').collect();
    ensure_no_symlink_components(&bundle_dir, &parts)?;
    let target = bundle_dir.join(&rel_md);
    let repo_rel = bundle_file_repo_rel(cfg, &target);
    if cfg.is_excluded(&repo_rel) {
        return Err(OkfError::InvalidPath {
            path: concept_id.to_string(),
            reason: "path matches [paths].exclude".to_string(),
        });
    }
    Ok(target)
}

fn bundle_file_repo_rel(cfg: &CompiledConfig, abs_path: &Path) -> String {
    if let Ok(rel) = abs_path.strip_prefix(&cfg.repo_root) {
        return normalize_rel_path(&rel.to_string_lossy());
    }
    let bundle_norm =
        sanitize_repo_rel_path(&cfg.raw.project.okf_bundle).unwrap_or_else(|| "knowledge".into());
    if let Ok(rel) = abs_path.strip_prefix(cfg.okf_bundle_dir()) {
        return format!(
            "{bundle_norm}/{}",
            normalize_rel_path(&rel.to_string_lossy())
        );
    }
    normalize_rel_path(&abs_path.to_string_lossy())
}

fn split_frontmatter(raw: &str) -> FrontmatterSplit {
    let normalized = raw
        .strip_prefix('\u{feff}')
        .unwrap_or(raw)
        .replace("\r\n", "\n");
    let mut lines: Vec<&str> = normalized.split('\n').collect();
    // Handle empty trailing split element if file ended with '\n' consistently via slice indexing
    let _ = &lines;
    if lines.is_empty() || lines[0].trim_end() != "---" {
        return FrontmatterSplit::NoFrontmatter;
    }

    let mut close_idx: Option<usize> = None;
    for (idx, line) in lines.iter().enumerate().skip(1) {
        let t = line.trim_end();
        if t == "---" || t == "..." {
            close_idx = Some(idx);
            break;
        }
    }
    let Some(end_line_idx) = close_idx else {
        return FrontmatterSplit::InvalidYaml(
            "unclosed YAML frontmatter (missing closing `---`)".to_string(),
        );
    };

    let yaml_slice = lines[1..end_line_idx].join("\n");
    let mapping = if yaml_slice.trim().is_empty() {
        Mapping::new()
    } else {
        match serde_yaml_ng::from_str::<YamlValue>(&yaml_slice) {
            Ok(YamlValue::Mapping(m)) => m,
            Ok(_) => {
                return FrontmatterSplit::InvalidYaml(
                    "OKF frontmatter root must be a YAML mapping".to_string(),
                )
            }
            Err(e) => return FrontmatterSplit::InvalidYaml(format!("YAML parse error: {e}")),
        }
    };

    lines.drain(..=end_line_idx);
    let body = lines.join("\n");
    FrontmatterSplit::Valid {
        mapping,
        body,
        body_start_line: end_line_idx + 2,
    }
}

fn render_frontmatter_and_body(mapping: &Mapping, body: &str) -> Result<String, OkfError> {
    let serialized = serde_yaml_ng::to_string(&YamlValue::Mapping(mapping.clone()))?;
    let trimmed = serialized
        .strip_prefix("---\n")
        .unwrap_or(&serialized)
        .trim_end_matches('\n');
    let clean_body = body.replace("\r\n", "\n");
    let mut out = format!("---\n{trimmed}\n---\n");
    out.push_str(&clean_body);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

fn yaml_key(s: &str) -> YamlValue {
    YamlValue::String(s.to_string())
}

fn yaml_get_str<'a>(map: &'a Mapping, key: &str) -> Option<&'a str> {
    map.get(yaml_key(key)).and_then(|v| v.as_str())
}

fn yaml_get_string_list(map: &Mapping, key: &str) -> Vec<String> {
    match map.get(yaml_key(key)) {
        Some(YamlValue::Sequence(seq)) => seq
            .iter()
            .filter_map(|v| match v {
                YamlValue::String(s) => {
                    let t = s.trim();
                    (!t.is_empty()).then(|| t.to_string())
                }
                YamlValue::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .collect(),
        Some(YamlValue::String(s)) => s
            .split(',')
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(ToString::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_timestamp_utc(s: &str) -> Option<DateTime<Utc>> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S") {
        return Some(DateTime::from_naive_utc_and_offset(ndt, Utc));
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        return Some(DateTime::from_naive_utc_and_offset(ndt, Utc));
    }
    if let Ok(nd) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return nd
            .and_hms_opt(0, 0, 0)
            .map(|ndt| DateTime::from_naive_utc_and_offset(ndt, Utc));
    }
    None
}

fn compute_trust_tier(mapping: &Mapping, generated_at: Option<&str>) -> (String, Option<String>) {
    let gen_dt = generated_at.and_then(parse_timestamp_utc);

    let Some(YamlValue::Sequence(entries)) = mapping.get(yaml_key("verified")) else {
        return ("unverified".to_string(), None);
    };

    let mut has_human = false;
    let mut has_machine = false;
    let mut latest_verified: Option<(Option<DateTime<Utc>>, String)> = None;

    for entry in entries {
        let Some(emap) = entry.as_mapping() else {
            continue;
        };
        let by = yaml_get_str(emap, "by").unwrap_or("").trim();
        let at_raw = yaml_get_str(emap, "at").unwrap_or("").trim();
        if by.is_empty() || at_raw.is_empty() {
            continue;
        }
        let at_dt = parse_timestamp_utc(at_raw);

        let qualifies = match (gen_dt, at_dt) {
            (Some(g), Some(v)) => v >= g,
            (Some(_), None) => generated_at.is_some_and(|g| at_raw >= g),
            (None, Some(_)) => true,
            (None, None) => !at_raw.is_empty(),
        };
        if !qualifies {
            continue;
        }

        if by.starts_with("human:") {
            has_human = true;
        } else {
            has_machine = true;
        }

        let replace_latest = match (&latest_verified, at_dt) {
            (None, _) => true,
            (Some((Some(prev_dt), _)), Some(cur_dt)) => cur_dt >= *prev_dt,
            (Some((None, prev_s)), _) => at_raw >= prev_s.as_str(),
            _ => false,
        };
        if replace_latest {
            latest_verified = Some((at_dt, at_raw.to_string()));
        }
    }

    let tier = if has_human {
        "human_verified"
    } else if has_machine {
        "machine_verified"
    } else {
        "unverified"
    };
    (tier.to_string(), latest_verified.map(|(_, s)| s))
}

fn extract_body_links_and_citations(
    concept_id: &str,
    body: &str,
    body_start_line: usize,
) -> (
    HashMap<String, Vec<CitedLocation>>,
    Vec<String>,
    Option<String>,
) {
    let mut citations: HashMap<String, Vec<CitedLocation>> = HashMap::new();
    let mut links: BTreeSet<String> = BTreeSet::new();
    let mut first_h1: Option<String> = None;

    let mut current_heading = "(intro)".to_string();
    let mut fence_state: Option<(char, usize)> = None;

    let current_dir = match concept_id.rsplit_once('/') {
        Some((dir, _)) => dir.to_string(),
        None => String::new(),
    };

    for (rel_idx, line) in body.split('\n').enumerate() {
        let full_line = body_start_line + rel_idx;
        let trimmed = line.trim_start();

        if let Some((fc, flen)) = fence_state {
            let run = trimmed.chars().take_while(|&c| c == fc).count();
            if run >= flen && trimmed.trim_start_matches(fc).trim().is_empty() {
                fence_state = None;
            }
            continue;
        }
        let bt = trimmed.chars().take_while(|&c| c == '`').count();
        if bt >= 3 {
            fence_state = Some(('`', bt));
            continue;
        }
        let ti = trimmed.chars().take_while(|&c| c == '~').count();
        if ti >= 3 {
            fence_state = Some(('~', ti));
            continue;
        }

        if let Some(hcaps) = MD_HEADING_RE.captures(trimmed) {
            let level = hcaps[1].len();
            let title = hcaps[2].trim().to_string();
            if level == 1 && first_h1.is_none() {
                first_h1 = Some(title.clone());
            }
            current_heading = title;
        }

        let masked = strip_inline_code_spans(line);

        // Skip footnote definition lines (`[^id]: text`) for inline citation line reporting.
        if !FOOTNOTE_DEF_RE.is_match(line) {
            for cap in FOOTNOTE_REF_RE.captures_iter(&masked) {
                let id = cap[1].to_string();
                citations.entry(id).or_default().push(CitedLocation {
                    line: full_line,
                    heading: current_heading.clone(),
                });
            }
        }

        for cap in MD_LINK_RE.captures_iter(&masked) {
            if cap[0].starts_with('!') {
                continue;
            }
            let raw_target = cap[1].trim();
            let dest = raw_target
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c| c == '<' || c == '>');
            if dest.is_empty()
                || dest.starts_with('#')
                || dest.contains("://")
                || dest.starts_with("mailto:")
            {
                continue;
            }
            let path_part = dest.split('#').next().unwrap_or("");
            if path_part.is_empty() {
                continue;
            }
            if let Some(target_cid) = resolve_relative_concept_link(&current_dir, path_part) {
                if target_cid != concept_id && target_cid != "index" && target_cid != "log" {
                    links.insert(target_cid);
                }
            }
        }
    }

    (citations, links.into_iter().collect(), first_h1)
}

fn resolve_relative_concept_link(current_dir: &str, raw_target: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    let is_bundle_abs = raw_target.starts_with('/');
    if !is_bundle_abs && !current_dir.is_empty() {
        for p in current_dir.split('/').filter(|s| !s.is_empty()) {
            parts.push(p);
        }
    }
    let trimmed = raw_target.trim_start_matches('/');
    for seg in trimmed.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            ".git" => return None,
            other => {
                if other.contains('\\') {
                    return None;
                }
                parts.push(other);
            }
        }
    }
    let joined = parts.join("/");
    if joined.is_empty() {
        return None;
    }
    let no_ext = joined.strip_suffix(".md").unwrap_or(&joined);
    if no_ext.is_empty() {
        None
    } else {
        Some(no_ext.to_string())
    }
}

fn parse_concept_file(
    cfg: &CompiledConfig,
    concept_id: &str,
    abs_path: &Path,
) -> Result<Option<ParsedConcept>, OkfError> {
    let meta = fs::symlink_metadata(abs_path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Ok(None);
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0);

    let raw = fs::read_to_string(abs_path)?;
    match split_frontmatter(&raw) {
        FrontmatterSplit::NoFrontmatter => Ok(None),
        FrontmatterSplit::InvalidYaml(msg) => Err(OkfError::InvalidInput(msg)),
        FrontmatterSplit::Valid {
            mapping,
            body,
            body_start_line,
        } => {
            let concept_type_opt = yaml_get_str(&mapping, "type")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let frontmatter_missing_type = concept_type_opt.is_none();
            let concept_type = concept_type_opt.unwrap_or_else(|| "Concept".to_string());

            let (citations, links, first_h1) =
                extract_body_links_and_citations(concept_id, &body, body_start_line);

            let title = yaml_get_str(&mapping, "title")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or(first_h1)
                .unwrap_or_else(|| concept_id.to_string());
            let description = yaml_get_str(&mapping, "description")
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            let status = yaml_get_str(&mapping, "status")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("stable")
                .to_string();
            let superseded_by = yaml_get_str(&mapping, "superseded_by")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let stale_after = mapping
                .get(yaml_key("stale_after"))
                .and_then(yaml_scalar_to_string);

            let (generated_by, generated_at) = if let Some(gen_map) = mapping
                .get(yaml_key("generated"))
                .and_then(|v| v.as_mapping())
            {
                (
                    yaml_get_str(gen_map, "by")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string),
                    gen_map.get(yaml_key("at")).and_then(yaml_scalar_to_string),
                )
            } else {
                (None, None)
            };

            let (trust_tier, verified_at) = compute_trust_tier(&mapping, generated_at.as_deref());

            let tags = yaml_get_string_list(&mapping, "tags");
            let aliases = yaml_get_string_list(&mapping, "x-kcli-aliases");

            let mut sources = Vec::new();
            if let Some(YamlValue::Sequence(src_seq)) = mapping.get(yaml_key("sources")) {
                for (idx, item) in src_seq.iter().enumerate() {
                    let Some(smap) = item.as_mapping() else {
                        continue;
                    };
                    let id = yaml_get_str(smap, "id")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("src-{}", idx + 1));
                    let resource = yaml_get_str(smap, "resource")
                        .map(str::trim)
                        .unwrap_or("")
                        .to_string();
                    if resource.is_empty() {
                        continue;
                    }
                    let src_title = yaml_get_str(smap, "title")
                        .map(str::trim)
                        .unwrap_or("")
                        .to_string();
                    let recorded_hash = yaml_get_str(smap, "x-kcli-hash")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let recorded_commit = yaml_get_str(smap, "x-kcli-commit")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let cited_lines = citations.get(&id).cloned().unwrap_or_default();
                    sources.push(ParsedSource {
                        id,
                        resource,
                        title: src_title,
                        recorded_hash,
                        recorded_commit,
                        cited_lines,
                    });
                }
            }

            let file_path = bundle_file_repo_rel(cfg, abs_path);
            let char_count = body.chars().count();

            Ok(Some(ParsedConcept {
                concept_id: concept_id.to_string(),
                file_path,
                abs_path: abs_path.to_path_buf(),
                mtime_ns,
                concept_type,
                title,
                description,
                status,
                superseded_by,
                trust_tier,
                generated_by,
                generated_at,
                verified_at,
                stale_after,
                tags,
                aliases,
                body_text: body,
                body_start_line,
                char_count,
                sources,
                links,
                frontmatter_missing_type,
            }))
        }
    }
}

fn yaml_scalar_to_string(v: &YamlValue) -> Option<String> {
    match v {
        YamlValue::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        YamlValue::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn scan_bundle_concepts(
    cfg: &CompiledConfig,
) -> (Vec<ParsedConcept>, usize, Vec<(String, String)>) {
    let Ok(bundle_dir) = ensure_bundle_dir_safe(cfg) else {
        return (Vec::new(), 0, Vec::new());
    };
    if !bundle_dir.is_dir() {
        return (Vec::new(), 0, Vec::new());
    }

    let mut parsed_list = Vec::new();
    let mut skipped_non_concept = 0usize;
    let mut invalid = Vec::new();
    let mut md_paths: Vec<(String, PathBuf)> = Vec::new();

    for entry in WalkDir::new(&bundle_dir)
        .follow_root_links(false)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| allow_bundle_entry(cfg, e))
        .flatten()
    {
        if entry.file_type().is_symlink() || !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Ok(rel) = path.strip_prefix(&bundle_dir) else {
            continue;
        };
        let rel_norm = normalize_rel_path(&rel.to_string_lossy());
        if rel_norm == "index.md" || rel_norm == "log.md" {
            continue;
        }
        if let Some(cid) = rel_norm.strip_suffix(".md") {
            md_paths.push((cid.to_string(), path.to_path_buf()));
        }
    }

    md_paths.sort_by(|a, b| a.0.cmp(&b.0));

    for (cid, abs_path) in md_paths {
        match parse_concept_file(cfg, &cid, &abs_path) {
            Ok(Some(c)) => parsed_list.push(c),
            Ok(None) => skipped_non_concept += 1,
            Err(e) => invalid.push((cid, e.to_string())),
        }
    }

    (parsed_list, skipped_non_concept, invalid)
}

/// Synchronize OKF v0.3 concepts, sources, links, alias_groups, and FTS5 (`entity_kind = 'okf'`) into SQLite.
pub fn sync_okf(cfg: &CompiledConfig, store: &Store) -> Result<OkfSyncStats, OkfError> {
    let (concepts, non_concept_md_skipped, invalid_concepts) = scan_bundle_concepts(cfg);
    let mut stats = OkfSyncStats {
        concepts_indexed: concepts.len(),
        sources_indexed: 0,
        links_indexed: 0,
        alias_entries_indexed: 0,
        non_concept_md_skipped,
        invalid_concepts,
    };

    let tx = store.conn().unchecked_transaction()?;
    tx.execute("DELETE FROM okf_sources", [])?;
    tx.execute("DELETE FROM okf_links", [])?;
    tx.execute("DELETE FROM okf_concepts", [])?;
    tx.execute(
        "DELETE FROM alias_groups WHERE source_concept IS NOT NULL",
        [],
    )?;
    tx.execute("DELETE FROM fts_all WHERE entity_kind = 'okf'", [])?;

    for c in &concepts {
        let tags_text = c.tags.join(", ");
        let aliases_text = c.aliases.join(", ");

        tx.execute(
            "INSERT INTO okf_concepts (
                concept_id, file_path, mtime_ns, concept_type, title, description,
                status, superseded_by, trust_tier, generated_by, generated_at,
                verified_at, stale_after, tags_text, aliases_text, body_text, char_count
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            rusqlite::params![
                c.concept_id,
                c.file_path,
                c.mtime_ns,
                c.concept_type,
                c.title,
                c.description,
                c.status,
                c.superseded_by,
                c.trust_tier,
                c.generated_by,
                c.generated_at,
                c.verified_at,
                c.stale_after,
                tags_text,
                aliases_text,
                c.body_text,
                c.char_count as i64,
            ],
        )?;

        let mut source_syms = Vec::new();
        for src in &c.sources {
            stats.sources_indexed += 1;
            let cited_json =
                serde_json::to_string(&src.cited_lines).unwrap_or_else(|_| "[]".to_string());
            tx.execute(
                "INSERT INTO okf_sources (
                    concept_id, source_id, resource_uri, title, recorded_hash, recorded_commit, cited_lines
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    c.concept_id,
                    src.id,
                    src.resource,
                    src.title,
                    src.recorded_hash,
                    src.recorded_commit,
                    cited_json,
                ],
            )?;
            source_syms.push(src.resource.as_str());
            if !src.title.is_empty() {
                source_syms.push(src.title.as_str());
            }
        }

        for target in &c.links {
            stats.links_indexed += 1;
            tx.execute(
                "INSERT OR IGNORE INTO okf_links (from_concept_id, to_concept_id) VALUES (?1, ?2)",
                rusqlite::params![c.concept_id, target],
            )?;
        }

        let mut seen_terms: HashSet<String> = HashSet::new();
        let domain_term_title = c
            .concept_type
            .trim()
            .eq_ignore_ascii_case("Domain Term")
            .then_some(c.title.as_str());
        for term in c
            .aliases
            .iter()
            .map(String::as_str)
            .chain(domain_term_title)
        {
            let lower = term.trim().to_ascii_lowercase();
            if lower.is_empty() || !seen_terms.insert(lower.clone()) {
                continue;
            }
            stats.alias_entries_indexed += 1;
            tx.execute(
                "INSERT OR IGNORE INTO alias_groups (term_lower, group_id, source_concept)
                 VALUES (?1, ?2, ?3)",
                rusqlite::params![lower, c.concept_id, c.concept_id],
            )?;
        }

        let alias_str = format!(
            "{} {} {}",
            c.aliases.join(" "),
            c.tags.join(" "),
            c.concept_id
        );
        let sym_str = source_syms.join(" ");
        insert_fts_row_on_conn(
            &tx,
            &FtsEntry {
                entity_kind: "okf",
                entity_id: &c.concept_id,
                title: &c.title,
                alias: &alias_str,
                summary: &c.description,
                symbol: &sym_str,
                body: &c.body_text,
            },
        )?;
    }

    tx.commit()?;
    Ok(stats)
}

/// Regenerate `knowledge/index.md` TOC while losslessly preserving all existing frontmatter keys.
pub fn sync_index_md(cfg: &CompiledConfig) -> Result<PathBuf, OkfError> {
    let bundle_dir = ensure_bundle_dir_safe(cfg)?;
    fs::create_dir_all(&bundle_dir)?;
    ensure_no_symlink_components(&bundle_dir, &["index.md"])?;
    let index_path = bundle_dir.join("index.md");

    let mut fm_map = Mapping::new();
    if index_path.is_file() {
        let existing = fs::read_to_string(&index_path)?;
        match split_frontmatter(&existing) {
            FrontmatterSplit::Valid { mapping, .. } => fm_map = mapping,
            FrontmatterSplit::InvalidYaml(msg) => {
                return Err(OkfError::InvalidInput(format!(
                    "invalid YAML frontmatter in index.md: {msg}"
                )));
            }
            FrontmatterSplit::NoFrontmatter => {}
        }
    }

    if !fm_map.contains_key(yaml_key("okf_version")) {
        fm_map.insert(yaml_key("okf_version"), yaml_key("0.3"));
    }
    if !fm_map.contains_key(yaml_key("title")) {
        fm_map.insert(
            yaml_key("title"),
            YamlValue::String(format!("{} Knowledge Base", cfg.project_name())),
        );
    }
    if !fm_map.contains_key(yaml_key("description")) {
        fm_map.insert(
            yaml_key("description"),
            yaml_key("OKF v0.3 concept bundle index managed by kcli"),
        );
    }

    let (concepts, _, _) = scan_bundle_concepts(cfg);
    let mut by_dir: BTreeMap<String, Vec<&ParsedConcept>> = BTreeMap::new();
    for c in &concepts {
        let group = match c.concept_id.rsplit_once('/') {
            Some((dir, _)) => dir.to_string(),
            None => "(root)".to_string(),
        };
        by_dir.entry(group).or_default().push(c);
    }

    let mut body = String::from("# Knowledge Index\n\n");
    if by_dir.is_empty() {
        body.push_str("_No OKF concepts indexed yet._\n");
    } else {
        for (group, mut items) in by_dir {
            items.sort_by(|a, b| a.concept_id.cmp(&b.concept_id));
            body.push_str(&format!("## {group}\n\n"));
            for c in items {
                let dep_badge = if c.status == "deprecated" {
                    if let Some(ref sup) = c.superseded_by {
                        format!(", deprecated -> {sup}")
                    } else {
                        ", deprecated".to_string()
                    }
                } else {
                    String::new()
                };
                let desc_part = if c.description.is_empty() {
                    String::new()
                } else {
                    format!(" — {}", c.description)
                };
                body.push_str(&format!(
                    "- [{}]({}.md) (`{}`, `{}`{}){}\n",
                    c.title, c.concept_id, c.concept_type, c.trust_tier, dep_badge, desc_part
                ));
            }
            body.push('\n');
        }
    }

    let rendered = render_frontmatter_and_body(&fm_map, &body)?;
    atomic_write_file(&index_path, rendered.as_bytes())?;
    Ok(index_path)
}

/// Append a timestamped entry to `knowledge/log.md` under `## YYYY-MM-DD`.
pub fn append_log_md(
    cfg: &CompiledConfig,
    action: &str,
    details: &str,
) -> Result<PathBuf, OkfError> {
    let bundle_dir = ensure_bundle_dir_safe(cfg)?;
    fs::create_dir_all(&bundle_dir)?;
    ensure_no_symlink_components(&bundle_dir, &["log.md"])?;
    let log_path = bundle_dir.join("log.md");

    let now = Utc::now();
    let date_heading = format!("## {}", now.format("%Y-%m-%d"));
    let time_str = now.format("%H:%M:%SZ");
    let bullet = format!("- {time_str} {action}: {details}");

    let existing = if log_path.is_file() {
        fs::read_to_string(&log_path)?.replace("\r\n", "\n")
    } else {
        "# Knowledge Log\n".to_string()
    };

    let updated = if existing.lines().any(|l| l.trim() == date_heading) {
        let mut out_lines: Vec<String> = Vec::new();
        let mut in_today = false;
        let mut inserted = false;
        for line in existing.lines() {
            if !inserted && in_today && line.trim_start().starts_with("## ") {
                let mut trailing_blanks = 0usize;
                while out_lines.last().is_some_and(|l| l.trim().is_empty()) {
                    out_lines.pop();
                    trailing_blanks += 1;
                }
                out_lines.push(bullet.clone());
                for _ in 0..trailing_blanks {
                    out_lines.push(String::new());
                }
                inserted = true;
                in_today = false;
            }
            if line.trim() == date_heading {
                in_today = true;
            }
            out_lines.push(line.to_string());
        }
        if !inserted {
            while out_lines.last().is_some_and(|l| l.trim().is_empty()) {
                out_lines.pop();
            }
            out_lines.push(bullet);
        }
        let mut s = out_lines.join("\n");
        if !s.ends_with('\n') {
            s.push('\n');
        }
        s
    } else {
        let mut s = existing.trim_end().to_string();
        if !s.is_empty() {
            s.push_str("\n\n");
        }
        s.push_str(&date_heading);
        s.push('\n');
        s.push_str(&bullet);
        s.push('\n');
        s
    };

    atomic_write_file(&log_path, updated.as_bytes())?;
    Ok(log_path)
}

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn atomic_write_file(target: &Path, bytes: &[u8]) -> Result<(), OkfError> {
    let parent = target.parent().ok_or_else(|| OkfError::InvalidPath {
        path: target.display().to_string(),
        reason: "missing parent directory".to_string(),
    })?;
    fs::create_dir_all(parent)?;
    let fname = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");

    let mut tmp_file_opt = None;
    let mut tmp_path = PathBuf::new();
    for _ in 0..128 {
        let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let cand = parent.join(format!(".{fname}.tmp.{}.{seq}", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&cand)
        {
            Ok(f) => {
                tmp_path = cand;
                tmp_file_opt = Some(f);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(OkfError::Io(e)),
        }
    }
    let Some(mut tmp_file) = tmp_file_opt else {
        return Err(OkfError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to allocate unique temporary file",
        )));
    };

    if let Err(e) = tmp_file.write_all(bytes).and_then(|()| tmp_file.flush()) {
        drop(tmp_file);
        let _ = fs::remove_file(&tmp_path);
        return Err(OkfError::Io(e));
    }
    drop(tmp_file);

    if let Err(e) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(OkfError::Io(e));
    }
    Ok(())
}

fn current_head_short_sha(cfg: &CompiledConfig) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(&cfg.repo_root)
        .args(["rev-parse", "--short=7", "HEAD"])
        .output()
        .ok()?;
    if out.status.success() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!s.is_empty()).then_some(s)
    } else {
        None
    }
}

fn resolve_ref_short_sha(cfg: &CompiledConfig, rev: &str) -> Option<String> {
    code_intel::validate_git_rev(rev).ok()?;
    let verify_arg = format!("{rev}^{{commit}}");
    let out = Command::new("git")
        .arg("-C")
        .arg(&cfg.repo_root)
        .args(["rev-parse", "--short=7", "--verify", &verify_arg])
        .output()
        .ok()?;
    if out.status.success() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

fn build_code_candidate_paths(cfg: &CompiledConfig, raw_path: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(norm) = sanitize_repo_rel_path(raw_path) {
        if !norm.is_empty() && !norm.split('/').any(|c| c == ".git") {
            out.push(norm.clone());
            for prefix in &cfg.raw.paths.strip_prefixes {
                if let Some(pref_norm) = sanitize_repo_rel_path(prefix) {
                    if !pref_norm.is_empty() {
                        let candidate = format!("{pref_norm}/{norm}");
                        if !out.contains(&candidate) {
                            out.push(candidate);
                        }
                    }
                }
            }
        }
    }
    out
}

fn resolve_source_uri(
    cfg: &CompiledConfig,
    store: &Store,
    uri: &str,
    git_ref: Option<&str>,
) -> Result<SourceResolve, OkfError> {
    let trimmed = uri.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Ok(SourceResolve::InvalidUri(format!(
            "missing URI scheme in `{trimmed}`"
        )));
    };
    let commit_short = match git_ref {
        Some(rev) => resolve_ref_short_sha(cfg, rev),
        None => current_head_short_sha(cfg),
    };

    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" => Ok(SourceResolve::ExternalUrl),
        "ticket" => {
            let tid = rest.trim();
            if tid.is_empty() {
                return Ok(SourceResolve::InvalidUri("empty ticket id".to_string()));
            }
            let cnt: i64 = store.conn().query_row(
                "SELECT COUNT(*) FROM tickets WHERE ticket_id = ?1",
                [tid],
                |r| r.get(0),
            )?;
            if cnt > 0 {
                Ok(SourceResolve::ValidTicket)
            } else {
                Ok(SourceResolve::MissingTicket {
                    ticket_id: tid.to_string(),
                })
            }
        }
        "code" => {
            let (raw_path, opt_sym) = match rest.split_once('#') {
                Some((p, s)) => (p.trim(), Some(s.trim()).filter(|x| !x.is_empty())),
                None => (rest.trim(), None),
            };
            let candidates = build_code_candidate_paths(cfg, raw_path);
            if candidates.is_empty() {
                return Ok(SourceResolve::InvalidUri(format!(
                    "unsafe or empty code path `{raw_path}`"
                )));
            }
            for cand in &candidates {
                if cfg.is_excluded(cand) {
                    continue;
                }
                if let Some(parsed) = resolve_parsed_at_ref_ro(cfg, store, cand, git_ref)? {
                    if let Some(sym_target) = opt_sym {
                        let by_q = symbols_grouped_by_qname(&parsed);
                        let matched_group = if let Some(syms) = by_q.get(sym_target) {
                            Some((syms[0].symbol_qname.as_str(), syms.as_slice()))
                        } else {
                            let suffix = format!(".{sym_target}");
                            let by_name: Vec<_> = by_q
                                .iter()
                                .filter(|(qname, syms)| {
                                    qname.ends_with(&suffix)
                                        || syms.iter().any(|s| s.symbol_name == sym_target)
                                })
                                .collect();
                            (by_name.len() == 1)
                                .then(|| (by_name[0].0.as_str(), by_name[0].1.as_slice()))
                        };
                        if let Some((canonical_qname, syms)) = matched_group {
                            return Ok(SourceResolve::Resolved {
                                hash: hash_symbol_group(syms),
                                commit_short,
                                canonical_path: cand.clone(),
                                canonical_symbol: Some(canonical_qname.to_string()),
                            });
                        } else {
                            return Ok(SourceResolve::MissingSymbol {
                                path: cand.clone(),
                                symbol: sym_target.to_string(),
                            });
                        }
                    } else {
                        let hash = if !parsed.symbols.is_empty() {
                            let mut parts: Vec<String> = parsed
                                .symbols
                                .iter()
                                .map(|s| format!("{}={}", s.symbol_qname, s.norm_ast_hash))
                                .collect();
                            parts.sort();
                            sha256_16hex(parts.join("\n").as_bytes())
                        } else {
                            sha256_16hex(parsed.blob_sha.as_bytes())
                        };
                        return Ok(SourceResolve::Resolved {
                            hash,
                            commit_short,
                            canonical_path: cand.clone(),
                            canonical_symbol: None,
                        });
                    }
                }
            }
            Ok(SourceResolve::MissingFile {
                raw_path: candidates[0].clone(),
                symbol: opt_sym.map(ToString::to_string),
            })
        }
        "db" => {
            let (raw_table, opt_cols) = match rest.split_once('#') {
                Some((t, c)) => (t.trim(), Some(c.trim()).filter(|x| !x.is_empty())),
                None => (rest.trim(), None),
            };
            if raw_table.is_empty() {
                return Ok(SourceResolve::InvalidUri("empty db table name".to_string()));
            }
            let tbl_row: Option<(String, String)> = store
                .conn()
                .query_row(
                    "SELECT table_name, norm_schema_hash FROM db_tables WHERE LOWER(table_name) = LOWER(?1)",
                    [raw_table],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok();
            let Some((table_name, norm_schema_hash)) = tbl_row else {
                return Ok(SourceResolve::MissingTable {
                    table: raw_table.to_string(),
                });
            };
            let Some(cols_str) = opt_cols else {
                return Ok(SourceResolve::Resolved {
                    hash: norm_schema_hash,
                    commit_short,
                    canonical_path: table_name,
                    canonical_symbol: None,
                });
            };

            let mut stmt = store.conn().prepare(
                "SELECT column_name, norm_col_hash FROM db_columns WHERE LOWER(table_name) = LOWER(?1)",
            )?;
            let col_map: HashMap<String, String> = stmt
                .query_map([&table_name], |r| {
                    Ok((
                        r.get::<_, String>(0)?.to_ascii_lowercase(),
                        r.get::<_, String>(1)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .collect();

            let mut requested: Vec<String> = cols_str
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect();
            if requested.is_empty() {
                return Ok(SourceResolve::Resolved {
                    hash: norm_schema_hash,
                    commit_short,
                    canonical_path: table_name,
                    canonical_symbol: None,
                });
            }

            let mut missing = Vec::new();
            let mut pairs = Vec::new();
            for c in &requested {
                let lower = c.to_ascii_lowercase();
                if let Some(h) = col_map.get(&lower) {
                    pairs.push(format!("{lower}={h}"));
                } else {
                    missing.push(c.clone());
                }
            }
            if !missing.is_empty() {
                return Ok(SourceResolve::MissingColumns {
                    table: table_name,
                    missing,
                });
            }
            pairs.sort();
            pairs.dedup();
            requested.sort();
            let hash = sha256_16hex(pairs.join(";").as_bytes());
            Ok(SourceResolve::Resolved {
                hash,
                commit_short,
                canonical_path: table_name,
                canonical_symbol: None,
            })
        }
        "doc" => {
            let (raw_path, opt_slug) = match rest.split_once('#') {
                Some((p, s)) => (p.trim(), Some(s.trim()).filter(|x| !x.is_empty())),
                None => (rest.trim(), None),
            };
            let candidates = build_code_candidate_paths(cfg, raw_path);
            if let Some(rev) = git_ref {
                for cand in &candidates {
                    if cfg.is_excluded(cand) {
                        continue;
                    }
                    let Some(doc_cfg) = cfg.docs.iter().find(|d| d.glob.is_match(cand)) else {
                        continue;
                    };
                    let Ok(Some(text)) =
                        code_intel::read_file_text_at_ref(cfg, store, cand, Some(rev))
                    else {
                        continue;
                    };
                    if code_intel::is_probably_binary(text.as_bytes()) {
                        continue;
                    }
                    let low = cand.to_ascii_lowercase();
                    let secs = if low.ends_with(".html") || low.ends_with(".htm") {
                        doc_ingest::section_html(doc_cfg, cand, &text)
                    } else {
                        doc_ingest::section_markdown(doc_cfg, cand, &text)
                    };
                    if let Some(slug) = opt_slug {
                        let target_sid = format!("{cand}#{slug}");
                        if let Some(sec) = secs.iter().find(|s| s.section_id == target_sid) {
                            return Ok(SourceResolve::Resolved {
                                hash: sec.norm_sec_hash.clone(),
                                commit_short,
                                canonical_path: cand.clone(),
                                canonical_symbol: Some(slug.to_string()),
                            });
                        }
                    } else if !secs.is_empty() {
                        let hashes: Vec<&str> =
                            secs.iter().map(|s| s.norm_sec_hash.as_str()).collect();
                        return Ok(SourceResolve::Resolved {
                            hash: sha256_16hex(hashes.join(":").as_bytes()),
                            commit_short,
                            canonical_path: cand.clone(),
                            canonical_symbol: None,
                        });
                    }
                }
                return Ok(SourceResolve::MissingDoc {
                    raw_target: rest.to_string(),
                });
            }
            for cand in &candidates {
                if cfg.is_excluded(cand) {
                    continue;
                }
                if let Some(slug) = opt_slug {
                    let target_sid = format!("{cand}#{slug}");
                    if let Ok(h) = store.conn().query_row(
                        "SELECT norm_sec_hash FROM doc_sections WHERE section_id = ?1",
                        [&target_sid],
                        |r| r.get::<_, String>(0),
                    ) {
                        return Ok(SourceResolve::Resolved {
                            hash: h,
                            commit_short,
                            canonical_path: cand.clone(),
                            canonical_symbol: Some(slug.to_string()),
                        });
                    }
                } else {
                    let mut stmt = store.conn().prepare(
                        "SELECT norm_sec_hash FROM doc_sections WHERE file_path = ?1 ORDER BY start_line ASC",
                    )?;
                    let hashes: Vec<String> = stmt
                        .query_map([cand], |r| r.get(0))?
                        .collect::<Result<Vec<_>, _>>()?;
                    if !hashes.is_empty() {
                        return Ok(SourceResolve::Resolved {
                            hash: sha256_16hex(hashes.join(":").as_bytes()),
                            commit_short,
                            canonical_path: cand.clone(),
                            canonical_symbol: None,
                        });
                    }
                }
            }
            Ok(SourceResolve::MissingDoc {
                raw_target: rest.to_string(),
            })
        }
        other => Ok(SourceResolve::InvalidUri(format!(
            "unsupported source scheme `{other}://` in `{trimmed}`"
        ))),
    }
}

fn resolve_since_timestamp(
    store: &Store,
    recorded_commit: Option<&str>,
    verified_at: Option<&str>,
    generated_at: Option<&str>,
) -> Option<DateTime<Utc>> {
    if let Some(rc) = recorded_commit {
        let rc_t = rc.trim();
        if !rc_t.is_empty() {
            if let Ok(date_str) = store.conn().query_row(
                "SELECT author_date FROM commits WHERE commit_sha LIKE ?1 || '%' ORDER BY author_date DESC LIMIT 1",
                [rc_t],
                |r| r.get::<_, String>(0),
            ) {
                if let Some(dt) = parse_timestamp_utc(&date_str) {
                    return Some(dt);
                }
            }
        }
    }
    verified_at
        .and_then(parse_timestamp_utc)
        .or_else(|| generated_at.and_then(parse_timestamp_utc))
}

fn find_code_changes_after(
    cfg: &CompiledConfig,
    store: &Store,
    file_path: &str,
    sym: Option<&str>,
    recorded_commit: Option<&str>,
    since_dt: Option<DateTime<Utc>>,
    recorded_hash: &str,
) -> Vec<String> {
    let mut hits = Vec::new();
    let rec_prefix = recorded_commit.map(str::trim).unwrap_or("");

    // Check if local worktree has uncommitted modification relative to HEAD matching recorded_hash.
    if let Ok(Some(head_parsed)) = resolve_parsed_at_ref_ro(cfg, store, file_path, Some("HEAD")) {
        let head_hash = if let Some(s) = sym {
            symbols_grouped_by_qname(&head_parsed)
                .get(s)
                .map(|syms| hash_symbol_group(syms))
        } else if !head_parsed.symbols.is_empty() {
            let mut parts: Vec<String> = head_parsed
                .symbols
                .iter()
                .map(|x| format!("{}={}", x.symbol_qname, x.norm_ast_hash))
                .collect();
            parts.sort();
            Some(sha256_16hex(parts.join("\n").as_bytes()))
        } else {
            Some(sha256_16hex(head_parsed.blob_sha.as_bytes()))
        };
        if head_hash.as_deref() == Some(recorded_hash) {
            hits.push("UNCOMMITTED worktree changes".to_string());
        }
    }

    if let Some(s) = sym {
        if let Ok(mut stmt) = store.conn().prepare(
            "SELECT DISTINCT c.ticket_id, substr(c.commit_sha, 1, 7), c.author_date, c.commit_sha
             FROM commit_symbols cs
             JOIN commits c ON c.commit_sha = cs.commit_sha
             WHERE c.is_reachable = 1 AND cs.file_path = ?1
               AND (cs.symbol_qname = ?2 OR cs.symbol_name = ?2)
             ORDER BY c.author_date DESC
             LIMIT 10",
        ) {
            if let Ok(rows) = stmt.query_map([file_path, s], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            }) {
                for (tid, sha7, adate, full_sha) in rows.flatten() {
                    if !rec_prefix.is_empty() && full_sha.starts_with(rec_prefix) {
                        continue;
                    }
                    if let (Some(sdt), Some(cdt)) = (since_dt, parse_timestamp_utc(&adate)) {
                        if !rec_prefix.is_empty() && cdt < sdt {
                            continue;
                        }
                        if rec_prefix.is_empty() && cdt <= sdt {
                            continue;
                        }
                    }
                    hits.push(format!("{tid} ({sha7})"));
                }
            }
        }
    }

    if hits.is_empty() {
        if let Ok(mut stmt) = store.conn().prepare(
            "SELECT DISTINCT c.ticket_id, substr(c.commit_sha, 1, 7), c.author_date, c.commit_sha
             FROM commit_files cf
             JOIN commits c ON c.commit_sha = cf.commit_sha
             WHERE c.is_reachable = 1 AND cf.file_path = ?1
             ORDER BY c.author_date DESC
             LIMIT 5",
        ) {
            if let Ok(rows) = stmt.query_map([file_path], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            }) {
                for (tid, sha7, adate, full_sha) in rows.flatten() {
                    if !rec_prefix.is_empty() && full_sha.starts_with(rec_prefix) {
                        continue;
                    }
                    if let (Some(sdt), Some(cdt)) = (since_dt, parse_timestamp_utc(&adate)) {
                        if !rec_prefix.is_empty() && cdt < sdt {
                            continue;
                        }
                        if rec_prefix.is_empty() && cdt <= sdt {
                            continue;
                        }
                    }
                    hits.push(format!("{tid} ({sha7})"));
                }
            }
        }
    }

    hits.truncate(3);
    hits
}

fn find_doc_changes_after(
    cfg: &CompiledConfig,
    store: &Store,
    resource_uri: &str,
    file_path: &str,
    recorded_commit: Option<&str>,
    since_dt: Option<DateTime<Utc>>,
    recorded_hash: &str,
) -> Vec<String> {
    let mut hits = Vec::new();
    let rec_prefix = recorded_commit.map(str::trim).unwrap_or("");

    if let Ok(SourceResolve::Resolved {
        hash: head_hash, ..
    }) = resolve_source_uri(cfg, store, resource_uri, Some("HEAD"))
    {
        if head_hash == recorded_hash {
            hits.push("UNCOMMITTED worktree changes".to_string());
        }
    }

    if let Ok(mut stmt) = store.conn().prepare(
        "SELECT DISTINCT c.ticket_id, substr(c.commit_sha, 1, 7), c.author_date, c.commit_sha
         FROM commit_files cf
         JOIN commits c ON c.commit_sha = cf.commit_sha
         WHERE c.is_reachable = 1 AND cf.file_path = ?1
         ORDER BY c.author_date DESC
         LIMIT 5",
    ) {
        if let Ok(rows) = stmt.query_map([file_path], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        }) {
            for (tid, sha7, adate, full_sha) in rows.flatten() {
                if !rec_prefix.is_empty() && full_sha.starts_with(rec_prefix) {
                    continue;
                }
                if let (Some(sdt), Some(cdt)) = (since_dt, parse_timestamp_utc(&adate)) {
                    if !rec_prefix.is_empty() && cdt < sdt {
                        continue;
                    }
                    if rec_prefix.is_empty() && cdt <= sdt {
                        continue;
                    }
                }
                hits.push(format!("{tid} ({sha7})"));
            }
        }
    }

    hits.truncate(3);
    hits
}

fn find_db_changes(store: &Store, table_name: &str) -> Vec<String> {
    let mut hits = Vec::new();
    if let Ok(mut stmt) = store.conn().prepare(
        "SELECT op_kind, COALESCE(ticket_id, ''), COALESCE(substr(commit_sha, 1, 7), ''), source_path
         FROM ddl_events
         WHERE LOWER(table_name) = LOWER(?1)
         ORDER BY COALESCE(event_date, '') DESC
         LIMIT 5",
    ) {
        if let Ok(rows) = stmt.query_map([table_name], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        }) {
            for (op, tid, sha7, src_path) in rows.flatten() {
                if !tid.is_empty() && !sha7.is_empty() {
                    hits.push(format!("{op} in {tid} ({sha7}) [{src_path}]"));
                } else {
                    hits.push(format!("{op} [{src_path}]"));
                }
            }
        }
    }
    hits.truncate(3);
    hits
}

fn levenshtein(a: &str, b: &str) -> usize {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    if ac.is_empty() {
        return bc.len();
    }
    if bc.is_empty() {
        return ac.len();
    }
    let mut prev: Vec<usize> = (0..=bc.len()).collect();
    let mut cur = vec![0usize; bc.len() + 1];
    for (i, &ca) in ac.iter().enumerate() {
        cur[0] = i + 1;
        for (j, &cb) in bc.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[bc.len()]
}

fn top_similar_candidates(query: &str, pool: &[String], limit: usize) -> Vec<String> {
    let q_lower = query.to_ascii_lowercase();
    let mut scored: Vec<(i64, usize, String)> = pool
        .iter()
        .filter(|s| !s.is_empty())
        .map(|cand| {
            let c_lower = cand.to_ascii_lowercase();
            let sub_bonus = if c_lower.contains(&q_lower) || q_lower.contains(&c_lower) {
                0i64
            } else {
                100i64
            };
            let dist = levenshtein(&q_lower, &c_lower);
            (sub_bonus, dist, cand.clone())
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let max_dist = (q_lower.len() / 2).max(4);
    let mut out = Vec::new();
    for (bonus, dist, cand) in scored {
        if (bonus == 0 || dist <= max_dist) && !out.contains(&cand) {
            out.push(cand);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

fn load_candidate_files_and_symbols(
    cfg: &CompiledConfig,
    store: &Store,
) -> (Vec<String>, Vec<String>) {
    let files: Vec<String> = store
        .conn()
        .prepare(
            "SELECT DISTINCT file_path FROM worktree_stat_cache
             UNION
             SELECT DISTINCT file_path FROM commit_files",
        )
        .ok()
        .and_then(|mut s| {
            s.query_map([], |r| r.get::<_, String>(0))
                .ok()
                .map(|it| it.flatten().filter(|f| !cfg.is_excluded(f)).collect())
        })
        .unwrap_or_default();

    let symbols: Vec<String> = store
        .conn()
        .prepare(
            "SELECT DISTINCT w.file_path, bs.symbol_qname
             FROM worktree_stat_cache w
             JOIN blob_symbols bs ON bs.blob_sha = w.blob_sha
             UNION
             SELECT DISTINCT file_path, symbol_qname FROM commit_symbols",
        )
        .ok()
        .and_then(|mut s| {
            s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .ok()
                .map(|it| {
                    it.flatten()
                        .filter(|(fp, _)| !cfg.is_excluded(fp))
                        .map(|(_, sym)| sym)
                        .collect::<BTreeSet<String>>()
                        .into_iter()
                        .collect()
                })
        })
        .unwrap_or_default();

    (files, symbols)
}

fn load_candidate_tables(store: &Store) -> Vec<String> {
    store
        .conn()
        .prepare("SELECT table_name FROM db_tables")
        .ok()
        .and_then(|mut s| {
            s.query_map([], |r| r.get::<_, String>(0))
                .ok()
                .map(|it| it.flatten().collect())
        })
        .unwrap_or_default()
}

fn diagnose_missing_code(
    cfg: &CompiledConfig,
    store: &Store,
    raw_path: &str,
    opt_sym: Option<&str>,
    file_exists_locally: bool,
) -> (String, String) {
    // Way 1: Does resource exist on another local or remote branch?
    let mut refs_to_scan: Vec<String> = Vec::new();
    if let Ok(refs) = git_ingest::current_git_refs(&cfg.repo_root) {
        let mut locals = Vec::new();
        let mut remotes = Vec::new();
        for ref_name in refs.keys() {
            if ref_name.starts_with("refs/heads/") {
                locals.push(ref_name.clone());
            } else if ref_name.starts_with("refs/remotes/") {
                remotes.push(ref_name.clone());
            }
        }
        refs_to_scan.extend(locals);
        refs_to_scan.extend(remotes);
    }

    let cands = build_code_candidate_paths(cfg, raw_path);
    for ref_name in refs_to_scan.iter().take(50) {
        for cand in &cands {
            if cfg.is_excluded(cand) {
                continue;
            }
            if let Ok(Some(parsed)) = resolve_parsed_at_ref_ro(cfg, store, cand, Some(ref_name)) {
                let sym_ok = match opt_sym {
                    Some(sym_t) => {
                        symbols_grouped_by_qname(&parsed).contains_key(sym_t)
                            || parsed.symbols.iter().any(|s| {
                                s.symbol_name == sym_t
                                    || s.symbol_qname.ends_with(&format!(".{sym_t}"))
                            })
                    }
                    None => true,
                };
                if sym_ok {
                    let short_branch = ref_name
                        .strip_prefix("refs/heads/")
                        .or_else(|| ref_name.strip_prefix("refs/remotes/"))
                        .unwrap_or(ref_name);
                    return (
                        "MISSING-OTHER-BRANCH".to_string(),
                        format!(
                            "resource absent in current tree but exists on branch `{short_branch}`"
                        ),
                    );
                }
            }
        }
    }

    // Way 2: Was symbol (or file, if absent locally) deleted/renamed/modified in reachable history?
    if let Some(sym_t) = opt_sym {
        for cand in &cands {
            if cfg.is_excluded(cand) {
                continue;
            }
            if let Ok(row) = store.conn().query_row(
                "SELECT substr(c.commit_sha, 1, 7), c.ticket_id, cs.change_kind
                 FROM commit_symbols cs
                 JOIN commits c ON c.commit_sha = cs.commit_sha
                 WHERE c.is_reachable = 1 AND cs.file_path = ?1
                   AND (cs.symbol_qname = ?2 OR cs.symbol_name = ?2)
                 ORDER BY CASE WHEN cs.change_kind IN ('del', 'rename') THEN 0 ELSE 1 END, c.author_date DESC
                 LIMIT 1",
                [cand.as_str(), sym_t],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            ) {
                return (
                    "MISSING-HISTORY".to_string(),
                    format!(
                        "symbol `{sym_t}` in `{cand}` was changed/deleted ({}) in commit {} ({})",
                        row.2, row.0, row.1
                    ),
                );
            }
        }
    }

    if !file_exists_locally {
        for cand in &cands {
            if cfg.is_excluded(cand) {
                continue;
            }
            if let Ok(row) = store.conn().query_row(
                "SELECT substr(c.commit_sha, 1, 7), c.ticket_id, cf.change_type
                 FROM commit_files cf
                 JOIN commits c ON c.commit_sha = cf.commit_sha
                 WHERE c.is_reachable = 1 AND cf.file_path = ?1
                 ORDER BY CASE WHEN cf.change_type IN ('D', 'R') THEN 0 ELSE 1 END, c.author_date DESC
                 LIMIT 1",
                [cand.as_str()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            ) {
                let desc = if row.2 == "D" {
                    "deleted"
                } else if row.2 == "R" {
                    "renamed"
                } else {
                    "last touched before removal"
                };
                return (
                    "MISSING-HISTORY".to_string(),
                    format!(
                        "file `{cand}` was {desc} in commit {} ({})",
                        row.0, row.1
                    ),
                );
            }
        }
    }

    // Way 3: Never existed in any branch or history -> possible typo + top 5 suggestions.
    let (files, symbols) = load_candidate_files_and_symbols(cfg, store);
    let suggestions = if let Some(sym_t) = opt_sym {
        let mut s = top_similar_candidates(sym_t, &symbols, 5);
        if s.is_empty() && !file_exists_locally {
            s = top_similar_candidates(raw_path, &files, 5);
        }
        s
    } else {
        top_similar_candidates(raw_path, &files, 5)
    };
    let hint = if suggestions.is_empty() {
        "no close candidates found".to_string()
    } else {
        format!("did you mean: {}", suggestions.join(", "))
    };
    (
        "MISSING-NOT-FOUND".to_string(),
        format!("not found on any branch or git history ({hint})"),
    )
}

fn diagnose_missing_db(store: &Store, table_name: &str) -> (String, String) {
    if let Ok(row) = store.conn().query_row(
        "SELECT op_kind, COALESCE(substr(commit_sha, 1, 7), ''), COALESCE(ticket_id, '')
         FROM ddl_events
         WHERE LOWER(table_name) = LOWER(?1)
         ORDER BY CASE WHEN op_kind IN ('DROP', 'RENAME') THEN 0 ELSE 1 END, COALESCE(event_date, '') DESC
         LIMIT 1",
        [table_name],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        },
    ) {
        let who = if !row.1.is_empty() && !row.2.is_empty() {
            format!("commit {} ({})", row.1, row.2)
        } else {
            "DDL migrations".to_string()
        };
        return (
            "MISSING-HISTORY".to_string(),
            format!("table `{table_name}` saw {} in {who}", row.0),
        );
    }

    let tables = load_candidate_tables(store);
    let suggestions = top_similar_candidates(table_name, &tables, 5);
    let hint = if suggestions.is_empty() {
        "no similar tables indexed".to_string()
    } else {
        format!("did you mean: {}", suggestions.join(", "))
    };
    (
        "MISSING-NOT-FOUND".to_string(),
        format!("table `{table_name}` not found in live DB or DDL history ({hint})"),
    )
}

fn extract_backtick_tokens(body: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut fence_state: Option<(char, usize)> = None;

    for line in body.split('\n') {
        let trimmed = line.trim_start();
        if let Some((fc, flen)) = fence_state {
            let run = trimmed.chars().take_while(|&c| c == fc).count();
            if run >= flen && trimmed.trim_start_matches(fc).trim().is_empty() {
                fence_state = None;
            }
            continue;
        }
        let bt = trimmed.chars().take_while(|&c| c == '`').count();
        if bt >= 3 {
            fence_state = Some(('`', bt));
            continue;
        }
        let ti = trimmed.chars().take_while(|&c| c == '~').count();
        if ti >= 3 {
            fence_state = Some(('~', ti));
            continue;
        }
        for cap in BACKTICK_SPAN_RE.captures_iter(line) {
            let tok = cap[1].trim();
            if tok.len() >= 3 && !tok.contains(' ') {
                seen.insert(tok.to_string());
            }
        }
    }
    seen.into_iter().collect()
}

fn check_layer3_unanchored(
    cfg: &CompiledConfig,
    store: &Store,
    concept: &ParsedConcept,
) -> Vec<CheckIssue> {
    let baseline_dt = match (
        concept
            .generated_at
            .as_deref()
            .and_then(parse_timestamp_utc),
        concept.verified_at.as_deref().and_then(parse_timestamp_utc),
    ) {
        (Some(g), Some(v)) => g.max(v),
        (Some(g), None) => g,
        (None, Some(v)) => v,
        (None, None) => return Vec::new(),
    };
    let raw_uris: Vec<String> = concept.sources.iter().map(|s| s.resource.clone()).collect();
    let anchored = AnchoredTargets::from_uris(cfg, &raw_uris);

    let mut issues = Vec::new();
    let tokens = extract_backtick_tokens(&concept.body_text);
    for tok in tokens {
        let lower = tok.to_ascii_lowercase();

        // Check DB table match
        if let Ok(tbl_name) = store.conn().query_row(
            "SELECT table_name FROM db_tables WHERE LOWER(table_name) = ?1",
            [&lower],
            |r| r.get::<_, String>(0),
        ) {
            if !anchored.tables.contains(&lower) {
                if let Ok(mut stmt) = store.conn().prepare(
                    "SELECT COALESCE(ticket_id, ''), COALESCE(substr(commit_sha, 1, 7), ''), COALESCE(event_date, '')
                     FROM ddl_events WHERE LOWER(table_name) = LOWER(?1)
                     ORDER BY COALESCE(event_date, '') DESC LIMIT 5",
                ) {
                    if let Ok(rows) = stmt.query_map([&tbl_name], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    }) {
                        for (tid, sha7, edate) in rows.flatten() {
                            if parse_timestamp_utc(&edate).is_some_and(|dt| dt > baseline_dt) {
                                issues.push(CheckIssue {
                                    concept_id: concept.concept_id.clone(),
                                    file_path: concept.file_path.clone(),
                                    layer: 3,
                                    code: "UNANCHORED".to_string(),
                                    message: format!(
                                        "[UNANCHORED] table `{tbl_name}` referenced in body changed in {} ({sha7}) after generated_at/verified_at",
                                        if tid.is_empty() { "DDL" } else { &tid }
                                    ),
                                });
                                break;
                            }
                        }
                    }
                }
            }
            continue;
        }

        // Check worktree code file match
        let cands: Vec<String> = build_code_candidate_paths(cfg, &tok)
            .into_iter()
            .filter(|p| !cfg.is_excluded(p))
            .collect();
        let file_match: Option<String> = cands
            .iter()
            .find(|p| {
                store
                    .conn()
                    .query_row(
                        "SELECT COUNT(*) FROM worktree_stat_cache WHERE file_path = ?1",
                        [p],
                        |r| r.get::<_, i64>(0),
                    )
                    .unwrap_or(0)
                    > 0
            })
            .cloned();
        if let Some(fpath) = file_match {
            if !cands
                .iter()
                .any(|c| anchored.code_paths.contains(&c.to_ascii_lowercase()))
            {
                if let Ok(mut stmt) = store.conn().prepare(
                    "SELECT c.ticket_id, substr(c.commit_sha, 1, 7), c.author_date
                     FROM commit_files cf
                     JOIN commits c ON c.commit_sha = cf.commit_sha
                     WHERE c.is_reachable = 1 AND cf.file_path = ?1
                     ORDER BY c.author_date DESC LIMIT 5",
                ) {
                    if let Ok(rows) = stmt.query_map([&fpath], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    }) {
                        for (tid, sha7, adate) in rows.flatten() {
                            if parse_timestamp_utc(&adate).is_some_and(|dt| dt > baseline_dt) {
                                issues.push(CheckIssue {
                                    concept_id: concept.concept_id.clone(),
                                    file_path: concept.file_path.clone(),
                                    layer: 3,
                                    code: "UNANCHORED".to_string(),
                                    message: format!(
                                        "[UNANCHORED] file `{tok}` changed in {tid} ({sha7}) after generated_at/verified_at"
                                    ),
                                });
                                break;
                            }
                        }
                    }
                }
            }
            continue;
        }

        // Check symbol match in commit_symbols (unanchored symbol modified since baseline_dt)
        if !anchored.symbols.contains(&lower) {
            if let Ok(mut stmt) = store.conn().prepare(
                "SELECT c.ticket_id, substr(c.commit_sha, 1, 7), c.author_date, cs.file_path
                 FROM commit_symbols cs
                 JOIN commits c ON c.commit_sha = cs.commit_sha
                 WHERE c.is_reachable = 1 AND (cs.symbol_qname = ?1 OR cs.symbol_name = ?1)
                 ORDER BY c.author_date DESC LIMIT 5",
            ) {
                if let Ok(rows) = stmt.query_map([&tok], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                }) {
                    for (tid, sha7, adate, fpath) in rows.flatten() {
                        if cfg.is_excluded(&fpath) {
                            continue;
                        }
                        if parse_timestamp_utc(&adate).is_some_and(|dt| dt > baseline_dt) {
                            issues.push(CheckIssue {
                                concept_id: concept.concept_id.clone(),
                                file_path: concept.file_path.clone(),
                                layer: 3,
                                code: "UNANCHORED".to_string(),
                                message: format!(
                                    "[UNANCHORED] symbol `{tok}` ({fpath}) changed in {tid} ({sha7}) after generated_at/verified_at"
                                ),
                            });
                            break;
                        }
                    }
                }
            }
        }
    }
    issues
}

/// Run the 4-layer pinpoint freshness checker across specific targets or the whole OKF bundle.
pub fn check_bundle(
    cfg: &CompiledConfig,
    store: &Store,
    targets: &[String],
    git_ref: Option<&str>,
) -> Result<CheckReport, OkfError> {
    if let Some(rev) = git_ref {
        code_intel::validate_git_rev(rev)?;
    }
    let bundle_dir = ensure_bundle_dir_safe(cfg)?;
    let mut report = CheckReport::default();

    let mut check_reserved_index = targets.is_empty();
    let mut check_reserved_log = targets.is_empty();
    let mut concept_targets: Vec<(String, PathBuf)> = Vec::new();

    if targets.is_empty() {
        if bundle_dir.is_dir() {
            for entry in WalkDir::new(&bundle_dir)
                .follow_root_links(false)
                .follow_links(false)
                .into_iter()
                .filter_entry(|e| allow_bundle_entry(cfg, e))
                .flatten()
            {
                if entry.file_type().is_symlink() || !entry.file_type().is_file() {
                    continue;
                }
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) != Some("md") {
                    continue;
                }
                let Ok(rel) = p.strip_prefix(&bundle_dir) else {
                    continue;
                };
                let rel_s = normalize_rel_path(&rel.to_string_lossy());
                if rel_s == "index.md" || rel_s == "log.md" {
                    continue;
                }
                if let Some(cid) = rel_s.strip_suffix(".md") {
                    concept_targets.push((cid.to_string(), p.to_path_buf()));
                }
            }
            concept_targets.sort_by(|a, b| a.0.cmp(&b.0));
        }
    } else {
        for raw_t in targets {
            let cid = normalize_concept_arg(cfg, raw_t, true)?;
            if cid == "index" {
                check_reserved_index = true;
            } else if cid == "log" {
                check_reserved_log = true;
            } else {
                let p = concept_abs_path(cfg, &cid)?;
                if !p.is_file() {
                    return Err(OkfError::NotFound(cid));
                }
                concept_targets.push((cid, p));
            }
        }
    }

    // Layer 4 check on reserved index.md & log.md if present.
    if check_reserved_index {
        let idx_p = bundle_dir.join("index.md");
        let file_rel = bundle_file_repo_rel(cfg, &idx_p);
        if !cfg.is_excluded(&file_rel) && fs::symlink_metadata(&idx_p).is_ok() {
            ensure_no_symlink_components(&bundle_dir, &["index.md"])?;
        }
        if !cfg.is_excluded(&file_rel) && idx_p.is_file() {
            report.checked_files += 1;
            let before = report.issues.len();
            match fs::read_to_string(&idx_p) {
                Ok(text) => match split_frontmatter(&text) {
                    FrontmatterSplit::InvalidYaml(msg) => report.issues.push(CheckIssue {
                        concept_id: "index".to_string(),
                        file_path: file_rel,
                        layer: 4,
                        code: "INVALID-OKF".to_string(),
                        message: format!("invalid YAML frontmatter in index.md: {msg}"),
                    }),
                    FrontmatterSplit::NoFrontmatter => report.issues.push(CheckIssue {
                        concept_id: "index".to_string(),
                        file_path: file_rel,
                        layer: 4,
                        code: "INVALID-OKF".to_string(),
                        message: "index.md is missing OKF v0.3 YAML frontmatter".to_string(),
                    }),
                    FrontmatterSplit::Valid { mapping, .. } => {
                        if yaml_get_str(&mapping, "okf_version").is_none()
                            && mapping.get(yaml_key("okf_version")).is_none()
                        {
                            report.issues.push(CheckIssue {
                                concept_id: "index".to_string(),
                                file_path: file_rel,
                                layer: 4,
                                code: "INVALID-OKF".to_string(),
                                message: "index.md frontmatter missing `okf_version`".to_string(),
                            });
                        }
                    }
                },
                Err(e) => report.issues.push(CheckIssue {
                    concept_id: "index".to_string(),
                    file_path: file_rel,
                    layer: 4,
                    code: "INVALID-OKF".to_string(),
                    message: format!("cannot read index.md: {e}"),
                }),
            }
            if report.issues.len() == before {
                report.clean_files += 1;
            }
        }
    }

    if check_reserved_log {
        let log_p = bundle_dir.join("log.md");
        let file_rel = bundle_file_repo_rel(cfg, &log_p);
        if !cfg.is_excluded(&file_rel) && fs::symlink_metadata(&log_p).is_ok() {
            ensure_no_symlink_components(&bundle_dir, &["log.md"])?;
        }
        if !cfg.is_excluded(&file_rel) && log_p.is_file() {
            report.checked_files += 1;
            let before = report.issues.len();
            match fs::read_to_string(&log_p) {
                Ok(text) => {
                    let has_content = text.lines().any(|l| {
                        let t = l.trim();
                        !t.is_empty() && !t.starts_with("# ")
                    });
                    let has_date_heading =
                        text.lines().any(|l| LOG_DATE_HEADING_RE.is_match(l.trim()));
                    if has_content && !has_date_heading {
                        report.issues.push(CheckIssue {
                            concept_id: "log".to_string(),
                            file_path: file_rel,
                            layer: 4,
                            code: "INVALID-OKF".to_string(),
                            message: "log.md lacks Markdown date headings (`## YYYY-MM-DD`)"
                                .to_string(),
                        });
                    }
                }
                Err(e) => report.issues.push(CheckIssue {
                    concept_id: "log".to_string(),
                    file_path: file_rel,
                    layer: 4,
                    code: "INVALID-OKF".to_string(),
                    message: format!("cannot read log.md: {e}"),
                }),
            }
            if report.issues.len() == before {
                report.clean_files += 1;
            }
        }
    }

    let now = Utc::now();
    let max_chars = cfg.raw.limits.max_okf_concept_chars;
    let downstream_active = cfg
        .raw
        .history
        .downstream_branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|ds| git_rev_exists(&cfg.repo_root, ds));

    for (cid, abs_path) in concept_targets {
        let file_rel = bundle_file_repo_rel(cfg, &abs_path);
        let parsed = match parse_concept_file(cfg, &cid, &abs_path) {
            Ok(Some(c)) => c,
            Ok(None) => {
                // Frontmatter-less non-concept Markdown: skip without failing unless explicitly targeted.
                if !targets.is_empty() {
                    report.checked_files += 1;
                    report.issues.push(CheckIssue {
                        concept_id: cid,
                        file_path: file_rel,
                        layer: 4,
                        code: "NON-CONCEPT".to_string(),
                        message: "target markdown file lacks OKF v0.3 YAML frontmatter".to_string(),
                    });
                }
                continue;
            }
            Err(e) => {
                report.checked_files += 1;
                report.issues.push(CheckIssue {
                    concept_id: cid,
                    file_path: file_rel,
                    layer: 4,
                    code: "INVALID-OKF".to_string(),
                    message: e.to_string(),
                });
                continue;
            }
        };

        report.checked_files += 1;
        let issue_start = report.issues.len();

        // Layer 4: required type, stale_after, max_okf_concept_chars
        if parsed.frontmatter_missing_type {
            report.issues.push(CheckIssue {
                concept_id: parsed.concept_id.clone(),
                file_path: parsed.file_path.clone(),
                layer: 4,
                code: "INVALID-OKF".to_string(),
                message: "missing required YAML frontmatter key `type`".to_string(),
            });
        }
        if let Some(ref sa) = parsed.stale_after {
            if let Some(sa_dt) = parse_timestamp_utc(sa) {
                if sa_dt < now {
                    report.issues.push(CheckIssue {
                        concept_id: parsed.concept_id.clone(),
                        file_path: parsed.file_path.clone(),
                        layer: 4,
                        code: "STALE-AFTER".to_string(),
                        message: format!("concept `stale_after` ({sa}) has expired"),
                    });
                }
            } else {
                report.issues.push(CheckIssue {
                    concept_id: parsed.concept_id.clone(),
                    file_path: parsed.file_path.clone(),
                    layer: 4,
                    code: "INVALID-OKF".to_string(),
                    message: format!("unparseable `stale_after` timestamp: {sa}"),
                });
            }
        }
        if parsed.char_count > max_chars {
            report.issues.push(CheckIssue {
                concept_id: parsed.concept_id.clone(),
                file_path: parsed.file_path.clone(),
                layer: 4,
                code: "TOO-LARGE".to_string(),
                message: format!(
                    "body length {} chars exceeds max_okf_concept_chars ({max_chars}); consider splitting concept",
                    parsed.char_count
                ),
            });
        }

        // Layer 1 & Layer 2: Explicit sources[] checks
        let since_dt = resolve_since_timestamp(
            store,
            None,
            parsed.verified_at.as_deref(),
            parsed.generated_at.as_deref(),
        );
        for src in &parsed.sources {
            let cite_summary = if src.cited_lines.is_empty() {
                "uncited in body".to_string()
            } else {
                src.cited_lines
                    .iter()
                    .map(|cl| format!("\"{}\" line {}", cl.heading, cl.line))
                    .collect::<Vec<_>>()
                    .join(", ")
            };

            match resolve_source_uri(cfg, store, &src.resource, git_ref)? {
                SourceResolve::ExternalUrl | SourceResolve::ValidTicket => {}
                SourceResolve::InvalidUri(reason) => {
                    report.issues.push(CheckIssue {
                        concept_id: parsed.concept_id.clone(),
                        file_path: parsed.file_path.clone(),
                        layer: 4,
                        code: "INVALID-URI".to_string(),
                        message: format!("source `[{}]` ({}): {reason}", src.id, src.resource),
                    });
                }
                SourceResolve::Resolved {
                    hash: cur_hash,
                    canonical_path,
                    canonical_symbol,
                    ..
                } => {
                    let res_lower = src.resource.to_ascii_lowercase();
                    if let Some(ref rec_hash) = src.recorded_hash {
                        if rec_hash != &cur_hash {
                            let src_since = resolve_since_timestamp(
                                store,
                                src.recorded_commit.as_deref(),
                                parsed.verified_at.as_deref(),
                                parsed.generated_at.as_deref(),
                            )
                            .or(since_dt);
                            let changes = if res_lower.starts_with("code://") {
                                find_code_changes_after(
                                    cfg,
                                    store,
                                    &canonical_path,
                                    canonical_symbol.as_deref(),
                                    src.recorded_commit.as_deref(),
                                    src_since,
                                    rec_hash,
                                )
                            } else if res_lower.starts_with("doc://") {
                                find_doc_changes_after(
                                    cfg,
                                    store,
                                    &src.resource,
                                    &canonical_path,
                                    src.recorded_commit.as_deref(),
                                    src_since,
                                    rec_hash,
                                )
                            } else {
                                find_db_changes(store, &canonical_path)
                            };
                            let change_note = if changes.is_empty() {
                                format!("hash changed ({rec_hash} -> {cur_hash})")
                            } else {
                                format!(
                                    "hash changed ({rec_hash} -> {cur_hash}; modified by {})",
                                    changes.join(", ")
                                )
                            };
                            report.issues.push(CheckIssue {
                                concept_id: parsed.concept_id.clone(),
                                file_path: parsed.file_path.clone(),
                                layer: 1,
                                code: "STALE-ANCHOR".to_string(),
                                message: format!(
                                    "[STALE] [^{}] ({}) {change_note} — cited at {cite_summary}",
                                    src.id, src.resource
                                ),
                            });
                        } else if git_ref.is_none()
                            && (res_lower.starts_with("code://") || res_lower.starts_with("doc://"))
                        {
                            // Worktree matches recorded hash cleanly -> inspect downstream_branch if configured.
                            if let Some(ds_branch) = downstream_active {
                                match resolve_source_uri(
                                    cfg,
                                    store,
                                    &src.resource,
                                    Some(ds_branch),
                                )? {
                                    SourceResolve::Resolved { hash: ds_hash, .. }
                                        if &ds_hash != rec_hash =>
                                    {
                                        report.issues.push(CheckIssue {
                                            concept_id: parsed.concept_id.clone(),
                                            file_path: parsed.file_path.clone(),
                                            layer: 1,
                                            code: "UPSTREAM-CHANGED".to_string(),
                                            message: format!(
                                                "[UPSTREAM-CHANGED in {ds_branch}] [^{}] ({}) changed upstream ({rec_hash} -> {ds_hash}) — cited at {cite_summary}",
                                                src.id, src.resource
                                            ),
                                        });
                                    }
                                    SourceResolve::MissingFile { .. }
                                    | SourceResolve::MissingSymbol { .. }
                                    | SourceResolve::MissingDoc { .. } => {
                                        report.issues.push(CheckIssue {
                                            concept_id: parsed.concept_id.clone(),
                                            file_path: parsed.file_path.clone(),
                                            layer: 1,
                                            code: "UPSTREAM-CHANGED".to_string(),
                                            message: format!(
                                                "[UPSTREAM-CHANGED in {ds_branch}] [^{}] ({}) absent/renamed in {ds_branch} — cited at {cite_summary}",
                                                src.id, src.resource
                                            ),
                                        });
                                    }
                                    _ => {}
                                }
                            }
                        }
                    } else {
                        report.issues.push(CheckIssue {
                            concept_id: parsed.concept_id.clone(),
                            file_path: parsed.file_path.clone(),
                            layer: 1,
                            code: "UNHASHED-ANCHOR".to_string(),
                            message: format!(
                                "[UNHASHED-ANCHOR] [^{}] ({}) missing `x-kcli-hash` (run `kcli kb anchor --refresh-hashes`) — cited at {cite_summary}",
                                src.id, src.resource
                            ),
                        });
                    }
                }
                SourceResolve::MissingFile { raw_path, symbol } => {
                    let (code, diag) =
                        diagnose_missing_code(cfg, store, &raw_path, symbol.as_deref(), false);
                    report.issues.push(CheckIssue {
                        concept_id: parsed.concept_id.clone(),
                        file_path: parsed.file_path.clone(),
                        layer: 2,
                        code,
                        message: format!(
                            "[^{}] ({}) {diag} — cited at {cite_summary}",
                            src.id, src.resource
                        ),
                    });
                }
                SourceResolve::MissingSymbol { path, symbol } => {
                    let (code, diag) =
                        diagnose_missing_code(cfg, store, &path, Some(&symbol), true);
                    report.issues.push(CheckIssue {
                        concept_id: parsed.concept_id.clone(),
                        file_path: parsed.file_path.clone(),
                        layer: 2,
                        code,
                        message: format!(
                            "[^{}] ({}) {diag} — cited at {cite_summary}",
                            src.id, src.resource
                        ),
                    });
                }
                SourceResolve::MissingTable { table } => {
                    let (code, diag) = diagnose_missing_db(store, &table);
                    report.issues.push(CheckIssue {
                        concept_id: parsed.concept_id.clone(),
                        file_path: parsed.file_path.clone(),
                        layer: 2,
                        code,
                        message: format!(
                            "[^{}] ({}) {diag} — cited at {cite_summary}",
                            src.id, src.resource
                        ),
                    });
                }
                SourceResolve::MissingColumns { table, missing } => {
                    report.issues.push(CheckIssue {
                        concept_id: parsed.concept_id.clone(),
                        file_path: parsed.file_path.clone(),
                        layer: 2,
                        code: "MISSING-COLUMNS".to_string(),
                        message: format!(
                            "[^{}] ({}) columns [{}] absent on table `{table}` — cited at {cite_summary}",
                            src.id,
                            src.resource,
                            missing.join(", ")
                        ),
                    });
                }
                SourceResolve::MissingDoc { raw_target } => {
                    report.issues.push(CheckIssue {
                        concept_id: parsed.concept_id.clone(),
                        file_path: parsed.file_path.clone(),
                        layer: 2,
                        code: "MISSING-DOC".to_string(),
                        message: format!(
                            "[^{}] ({}) doc section `{raw_target}` not found in indexed docs — cited at {cite_summary}",
                            src.id, src.resource
                        ),
                    });
                }
                SourceResolve::MissingTicket { ticket_id } => {
                    report.issues.push(CheckIssue {
                        concept_id: parsed.concept_id.clone(),
                        file_path: parsed.file_path.clone(),
                        layer: 2,
                        code: "MISSING-TICKET".to_string(),
                        message: format!(
                            "[^{}] ({}) ticket `{ticket_id}` not found in reachable git index — cited at {cite_summary}",
                            src.id, src.resource
                        ),
                    });
                }
            }
        }

        // Layer 3: Unanchored backtick references modified since generated_at
        let l3 = check_layer3_unanchored(cfg, store, &parsed);
        report.issues.extend(l3);

        if report.issues.len() == issue_start {
            report.clean_files += 1;
        }
    }

    Ok(report)
}

fn upsert_source_entry(
    sources_seq: &mut Vec<YamlValue>,
    id: &str,
    uri: &str,
    resolved_hash: Option<String>,
    resolved_commit: Option<String>,
) {
    for item in sources_seq.iter_mut() {
        let Some(m) = item.as_mapping_mut() else {
            continue;
        };
        if yaml_get_str(m, "id") == Some(id) {
            m.insert(yaml_key("resource"), yaml_key(uri));
            if let Some(ref h) = resolved_hash {
                m.insert(yaml_key("x-kcli-hash"), yaml_key(h));
            }
            if let Some(ref c) = resolved_commit {
                m.insert(yaml_key("x-kcli-commit"), yaml_key(c));
            }
            return;
        }
    }
    let mut m = Mapping::new();
    m.insert(yaml_key("id"), yaml_key(id));
    m.insert(yaml_key("resource"), yaml_key(uri));
    if let Some(h) = resolved_hash {
        m.insert(yaml_key("x-kcli-hash"), yaml_key(&h));
    }
    if let Some(c) = resolved_commit {
        m.insert(yaml_key("x-kcli-commit"), yaml_key(&c));
    }
    sources_seq.push(YamlValue::Mapping(m));
}

/// Create or losslessly update an OKF v0.3 concept, compute source hashes, and update index.md + log.md.
pub fn write_concept(
    cfg: &CompiledConfig,
    store: &Store,
    req: WriteRequest,
) -> Result<MutationOutcome, OkfError> {
    let cid = normalize_concept_arg(cfg, &req.concept_id, false)?;
    let abs_path = concept_abs_path(cfg, &cid)?;
    let exists = abs_path.is_file();

    let (mut mapping, existing_body) = if exists {
        let raw = fs::read_to_string(&abs_path)?;
        match split_frontmatter(&raw) {
            FrontmatterSplit::Valid { mapping, body, .. } => (mapping, body),
            FrontmatterSplit::NoFrontmatter => (Mapping::new(), raw),
            FrontmatterSplit::InvalidYaml(msg) => {
                return Err(OkfError::InvalidInput(format!(
                    "cannot update `{cid}` with invalid YAML frontmatter: {msg}"
                )));
            }
        }
    } else {
        (Mapping::new(), String::new())
    };

    if !exists
        && req
            .concept_type
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
    {
        return Err(OkfError::InvalidInput(format!(
            "`--type` is required when creating new concept `{cid}`"
        )));
    }

    if let Some(ref t) = req.concept_type {
        let trimmed = t.trim();
        if trimmed.is_empty() {
            return Err(OkfError::InvalidInput(
                "`--type` cannot be empty".to_string(),
            ));
        }
        mapping.insert(yaml_key("type"), yaml_key(trimmed));
    }
    if let Some(ref title) = req.title {
        mapping.insert(yaml_key("title"), yaml_key(title.trim()));
    } else if !exists && !mapping.contains_key(yaml_key("title")) {
        mapping.insert(yaml_key("title"), yaml_key(&cid));
    }
    if let Some(ref desc) = req.desc {
        mapping.insert(yaml_key("description"), yaml_key(desc.trim()));
    }
    if let Some(ref tags) = req.tags {
        let seq = tags
            .iter()
            .map(|t| YamlValue::String(t.trim().to_string()))
            .collect();
        mapping.insert(yaml_key("tags"), YamlValue::Sequence(seq));
    }
    if let Some(ref aliases) = req.aliases {
        let mut merged = if exists {
            yaml_get_string_list(&mapping, "x-kcli-aliases")
        } else {
            Vec::new()
        };
        for a in aliases {
            let trimmed = a.trim();
            if !trimmed.is_empty() && !merged.iter().any(|x| x == trimmed) {
                merged.push(trimmed.to_string());
            }
        }
        let seq = merged.into_iter().map(YamlValue::String).collect();
        mapping.insert(yaml_key("x-kcli-aliases"), YamlValue::Sequence(seq));
    }
    if let Some(ref st) = req.status {
        mapping.insert(yaml_key("status"), yaml_key(st.trim()));
    } else if !exists && !mapping.contains_key(yaml_key("status")) {
        mapping.insert(yaml_key("status"), yaml_key("stable"));
    }

    let normalize_body_for_compare = |s: &str| {
        let mut n = s.replace("\r\n", "\n");
        if !n.ends_with('\n') {
            n.push('\n');
        }
        n
    };
    let body_changed = !exists
        || req.body.as_deref().is_some_and(|b| {
            normalize_body_for_compare(b) != normalize_body_for_compare(&existing_body)
        });
    let prev_sources = mapping.get(yaml_key("sources")).cloned();

    let mut refreshed_count = 0usize;
    if !req.sources.is_empty() {
        let mut src_seq = match mapping.get(yaml_key("sources")) {
            Some(YamlValue::Sequence(s)) => s.clone(),
            _ => Vec::new(),
        };
        for (src_id, src_uri) in &req.sources {
            match resolve_source_uri(cfg, store, src_uri, None)? {
                SourceResolve::Resolved {
                    hash, commit_short, ..
                } => {
                    refreshed_count += 1;
                    upsert_source_entry(&mut src_seq, src_id, src_uri, Some(hash), commit_short);
                }
                SourceResolve::ValidTicket | SourceResolve::ExternalUrl => {
                    upsert_source_entry(&mut src_seq, src_id, src_uri, None, None);
                }
                SourceResolve::InvalidUri(msg) => {
                    return Err(OkfError::InvalidInput(msg));
                }
                _ => {
                    return Err(OkfError::InvalidInput(format!(
                        "source `{src_id}` ({src_uri}) could not be resolved in current repository/DB"
                    )));
                }
            }
        }
        mapping.insert(yaml_key("sources"), YamlValue::Sequence(src_seq));
    }
    let sources_changed =
        !req.sources.is_empty() && mapping.get(yaml_key("sources")) != prev_sources.as_ref();

    let now_rfc = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let explicit_by = req.by.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let mut gen_map = match mapping.get(yaml_key("generated")) {
        Some(YamlValue::Mapping(m)) => m.clone(),
        _ => Mapping::new(),
    };
    let has_existing_at = gen_map
        .get(yaml_key("at"))
        .and_then(yaml_scalar_to_string)
        .is_some();
    if !exists || body_changed || sources_changed || !has_existing_at {
        gen_map.insert(yaml_key("by"), yaml_key(explicit_by.unwrap_or("kcli/1.0")));
        gen_map.insert(yaml_key("at"), yaml_key(&now_rfc));
        mapping.insert(yaml_key("generated"), YamlValue::Mapping(gen_map.clone()));
    } else if let Some(by) = explicit_by {
        gen_map.insert(yaml_key("by"), yaml_key(by));
        mapping.insert(yaml_key("generated"), YamlValue::Mapping(gen_map.clone()));
    }
    let log_actor = explicit_by
        .or_else(|| yaml_get_str(&gen_map, "by"))
        .unwrap_or("kcli/1.0")
        .to_string();

    let new_body = req.body.unwrap_or(existing_body);
    let rendered = render_frontmatter_and_body(&mapping, &new_body)?;
    atomic_write_file(&abs_path, rendered.as_bytes())?;

    let _ = sync_index_md(cfg)?;
    let verb = if exists { "update" } else { "create" };
    let _ = append_log_md(cfg, "kb write", &format!("{verb} `{cid}` (by {log_actor})"))?;

    Ok(MutationOutcome {
        action: "kb write".to_string(),
        concept_ids: vec![cid.clone()],
        summary: format!("{verb}d OKF concept `{cid}` ({refreshed_count} source hashes computed)"),
        discovered_count: 0,
        refreshed_count,
    })
}

fn slugify_anchor_id(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// Refresh source hashes and/or auto-discover backtick references into `sources[]` + footnotes.
pub fn anchor_concepts(
    cfg: &CompiledConfig,
    store: &Store,
    targets: &[String],
    discover: bool,
    refresh_hashes: bool,
) -> Result<MutationOutcome, OkfError> {
    let target_pairs: Vec<(String, Option<String>)> = if targets.is_empty() {
        let _ = ensure_bundle_dir_safe(cfg)?;
        let (list, _, _) = scan_bundle_concepts(cfg);
        list.into_iter().map(|c| (c.concept_id, None)).collect()
    } else {
        targets.iter().map(|t| (t.clone(), None)).collect()
    };
    anchor_concepts_with_refs(cfg, store, &target_pairs, discover, refresh_hashes, true)
}

/// Auto-discover backtick references and populate unhashed anchors for migrated concepts without
/// overwriting any existing non-empty `x-kcli-hash` (resolving against optional historical baseline).
pub fn anchor_migrated_concepts(
    cfg: &CompiledConfig,
    store: &Store,
    targets_with_refs: &[(String, Option<String>)],
) -> Result<MutationOutcome, OkfError> {
    anchor_concepts_with_refs(cfg, store, targets_with_refs, true, false, false)
}

fn resolve_with_optional_baseline(
    cfg: &CompiledConfig,
    store: &Store,
    uri: &str,
    baseline_ref: Option<&str>,
) -> Result<Option<(String, Option<String>)>, OkfError> {
    if let Some(rev) = baseline_ref {
        if let SourceResolve::Resolved {
            hash, commit_short, ..
        } = resolve_source_uri(cfg, store, uri, Some(rev))?
        {
            return Ok(Some((hash, commit_short)));
        }
    }
    match resolve_source_uri(cfg, store, uri, None)? {
        SourceResolve::Resolved {
            hash, commit_short, ..
        } => Ok(Some((hash, commit_short))),
        _ => Ok(None),
    }
}

fn anchor_concepts_with_refs(
    cfg: &CompiledConfig,
    store: &Store,
    targets_with_refs: &[(String, Option<String>)],
    discover: bool,
    refresh_hashes: bool,
    write_log: bool,
) -> Result<MutationOutcome, OkfError> {
    let _ = ensure_bundle_dir_safe(cfg)?;
    let do_refresh = refresh_hashes || !discover;
    let mut target_ids: Vec<(String, PathBuf, Option<String>)> = Vec::new();
    for (t, baseline_ref) in targets_with_refs {
        let cid = normalize_concept_arg(cfg, t, false)?;
        let p = concept_abs_path(cfg, &cid)?;
        if !p.is_file() {
            return Err(OkfError::NotFound(cid));
        }
        target_ids.push((cid, p, baseline_ref.clone()));
    }

    let mut total_discovered = 0usize;
    let mut total_refreshed = 0usize;
    let mut updated_ids = Vec::new();

    for (cid, abs_path, baseline_ref) in target_ids {
        let raw = fs::read_to_string(&abs_path)?;
        let FrontmatterSplit::Valid {
            mut mapping,
            mut body,
            ..
        } = split_frontmatter(&raw)
        else {
            continue;
        };

        let mut src_seq = match mapping.get(yaml_key("sources")) {
            Some(YamlValue::Sequence(s)) => s.clone(),
            _ => Vec::new(),
        };

        let mut changed = false;

        for item in src_seq.iter_mut() {
            let Some(smap) = item.as_mapping_mut() else {
                continue;
            };
            let Some(uri) = yaml_get_str(smap, "resource").map(ToString::to_string) else {
                continue;
            };
            let prev_hash = yaml_get_str(smap, "x-kcli-hash").map(|s| s.trim().to_string());
            let prev_missing = prev_hash.as_deref().is_none_or(|h| h.is_empty());

            if !do_refresh && !prev_missing {
                continue;
            }

            if let Some((hash, commit_short)) =
                resolve_with_optional_baseline(cfg, store, &uri, baseline_ref.as_deref())?
            {
                if prev_hash.as_deref() != Some(hash.as_str()) {
                    smap.insert(yaml_key("x-kcli-hash"), yaml_key(&hash));
                    if let Some(c) = commit_short {
                        smap.insert(yaml_key("x-kcli-commit"), yaml_key(&c));
                    }
                    changed = true;
                } else if yaml_get_str(smap, "x-kcli-commit").is_none() {
                    if let Some(c) = commit_short {
                        smap.insert(yaml_key("x-kcli-commit"), yaml_key(&c));
                        changed = true;
                    }
                }
                total_refreshed += 1;
            }
        }

        if discover {
            let tokens = extract_backtick_tokens(&body);
            let mut existing_ids: HashSet<String> = src_seq
                .iter()
                .filter_map(|v| v.as_mapping())
                .filter_map(|m| yaml_get_str(m, "id"))
                .map(ToString::to_string)
                .collect();
            let raw_uris: Vec<String> = src_seq
                .iter()
                .filter_map(|v| v.as_mapping())
                .filter_map(|m| yaml_get_str(m, "resource"))
                .map(ToString::to_string)
                .collect();
            let mut existing_uris: HashSet<String> =
                raw_uris.iter().map(|u| u.to_ascii_lowercase()).collect();
            let mut anchored = AnchoredTargets::from_uris(cfg, &raw_uris);

            let worktree_files = list_files_at_ref(cfg, None).unwrap_or_default();

            for tok in tokens {
                let lower = tok.to_ascii_lowercase();

                // 1) Try DB table (exact table match, not URI substring)
                let mut discovered_uri: Option<String> = if !anchored.tables.contains(&lower) {
                    store
                        .conn()
                        .query_row(
                            "SELECT table_name FROM db_tables WHERE LOWER(table_name) = ?1",
                            [&lower],
                            |r| r.get::<_, String>(0),
                        )
                        .ok()
                        .map(|tbl| format!("db://{tbl}"))
                } else {
                    None
                };

                // 2) Try exact or strip-prefixed worktree file path
                if discovered_uri.is_none() {
                    let cands = build_code_candidate_paths(cfg, &tok);
                    if !cands
                        .iter()
                        .any(|c| anchored.code_paths.contains(&c.to_ascii_lowercase()))
                    {
                        if let Some(f) = cands.iter().find(|c| worktree_files.contains(*c)) {
                            discovered_uri = Some(format!("code://{f}"));
                        }
                    }
                }

                // 3) Try unique indexed symbol name/qname
                if discovered_uri.is_none() && !anchored.symbols.contains(&lower) {
                    if let Ok(mut stmt) = store.conn().prepare(
                        "SELECT DISTINCT w.file_path, bs.symbol_qname
                         FROM worktree_stat_cache w
                         JOIN blob_symbols bs ON bs.blob_sha = w.blob_sha
                         WHERE bs.symbol_qname = ?1 OR bs.symbol_name = ?1",
                    ) {
                        if let Ok(rows) = stmt.query_map([&tok], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        }) {
                            let matched: Vec<(String, String)> = rows
                                .flatten()
                                .filter(|(fp, _)| !cfg.is_excluded(fp))
                                .collect();
                            if matched.len() == 1 {
                                discovered_uri =
                                    Some(format!("code://{}#{}", matched[0].0, matched[0].1));
                            }
                        }
                    }
                }

                if let Some(uri) = discovered_uri {
                    if !existing_uris.insert(uri.to_ascii_lowercase()) {
                        continue;
                    }
                    anchored.insert_uri(cfg, &uri);
                    let (hash, commit_short) = match resolve_with_optional_baseline(
                        cfg,
                        store,
                        &uri,
                        baseline_ref.as_deref(),
                    )? {
                        Some((hash, commit_short)) => (Some(hash), commit_short),
                        None => (None, None),
                    };
                    let mut base_id = slugify_anchor_id(&tok);
                    if base_id.is_empty() {
                        base_id = "anchor".to_string();
                    }
                    let mut final_id = base_id.clone();
                    let mut n = 2usize;
                    while existing_ids.contains(&final_id) {
                        final_id = format!("{base_id}-{n}");
                        n += 1;
                    }
                    existing_ids.insert(final_id.clone());

                    upsert_source_entry(&mut src_seq, &final_id, &uri, hash, commit_short);

                    // Inject footnote marker `[^id]` after the first matching inline backtick span OUTSIDE code fences.
                    let footnote_marker = format!("[^{final_id}]");
                    if !body.contains(&footnote_marker) {
                        inject_footnote_outside_fences(&mut body, &tok, &footnote_marker);
                    }
                    total_discovered += 1;
                    changed = true;
                }
            }
        }

        if let Some(YamlValue::Sequence(existing)) = mapping.get_mut(yaml_key("sources")) {
            *existing = src_seq;
        } else if !src_seq.is_empty() {
            mapping.insert(yaml_key("sources"), YamlValue::Sequence(src_seq));
        }
        if changed {
            let rendered = render_frontmatter_and_body(&mapping, &body)?;
            atomic_write_file(&abs_path, rendered.as_bytes())?;
            updated_ids.push(cid);
        }
    }

    let _ = sync_index_md(cfg)?;
    if write_log && !updated_ids.is_empty() {
        let _ = append_log_md(
            cfg,
            "kb anchor",
            &format!(
                "updated {} concepts (discovered: {total_discovered}, refreshed: {total_refreshed})",
                updated_ids.len()
            ),
        )?;
    }

    Ok(MutationOutcome {
        action: "kb anchor".to_string(),
        concept_ids: updated_ids,
        summary: format!(
            "anchored OKF bundle (discovered: {total_discovered}, refreshed: {total_refreshed})"
        ),
        discovered_count: total_discovered,
        refreshed_count: total_refreshed,
    })
}

/// Add or remove aliases on `x-kcli-aliases` losslessly.
pub fn update_aliases(
    cfg: &CompiledConfig,
    concept_id: &str,
    terms: &[String],
    remove: bool,
) -> Result<MutationOutcome, OkfError> {
    let cid = normalize_concept_arg(cfg, concept_id, false)?;
    let abs_path = concept_abs_path(cfg, &cid)?;
    if !abs_path.is_file() {
        return Err(OkfError::NotFound(cid));
    }

    let raw = fs::read_to_string(&abs_path)?;
    let FrontmatterSplit::Valid {
        mut mapping, body, ..
    } = split_frontmatter(&raw)
    else {
        return Err(OkfError::InvalidInput(format!(
            "concept `{cid}` lacks valid YAML frontmatter"
        )));
    };

    let mut aliases = yaml_get_string_list(&mapping, "x-kcli-aliases");
    if remove {
        let rm_set: HashSet<String> = terms
            .iter()
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        aliases.retain(|a| !rm_set.contains(&a.to_ascii_lowercase()));
    } else {
        for t in terms {
            let trimmed = t.trim();
            if !trimmed.is_empty() && !aliases.iter().any(|a| a.eq_ignore_ascii_case(trimmed)) {
                aliases.push(trimmed.to_string());
            }
        }
    }

    let seq = aliases.into_iter().map(YamlValue::String).collect();
    mapping.insert(yaml_key("x-kcli-aliases"), YamlValue::Sequence(seq));

    let rendered = render_frontmatter_and_body(&mapping, &body)?;
    atomic_write_file(&abs_path, rendered.as_bytes())?;

    let verb = if remove { "removed" } else { "added" };
    let summary = format!("{verb} aliases [{}] on `{cid}`", terms.join(", "));
    let _ = append_log_md(cfg, "kb alias", &summary)?;
    Ok(MutationOutcome {
        action: "kb alias".to_string(),
        concept_ids: vec![cid.clone()],
        summary,
        discovered_count: 0,
        refreshed_count: 0,
    })
}

/// Append a `verified[]` event AND refresh source anchor hashes.
pub fn verify_concept(
    cfg: &CompiledConfig,
    store: &Store,
    concept_id: &str,
    by: &str,
) -> Result<MutationOutcome, OkfError> {
    let actor = by.trim();
    if actor.is_empty() {
        return Err(OkfError::InvalidInput("`--by` cannot be empty".to_string()));
    }
    let cid = normalize_concept_arg(cfg, concept_id, false)?;
    let abs_path = concept_abs_path(cfg, &cid)?;
    if !abs_path.is_file() {
        return Err(OkfError::NotFound(cid));
    }

    let raw = fs::read_to_string(&abs_path)?;
    let FrontmatterSplit::Valid {
        mut mapping, body, ..
    } = split_frontmatter(&raw)
    else {
        return Err(OkfError::InvalidInput(format!(
            "concept `{cid}` lacks valid YAML frontmatter"
        )));
    };

    let now_rfc = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut event_map = Mapping::new();
    event_map.insert(yaml_key("by"), yaml_key(actor));
    event_map.insert(yaml_key("at"), yaml_key(&now_rfc));
    if let Some(YamlValue::Sequence(ver_seq)) = mapping.get_mut(yaml_key("verified")) {
        ver_seq.push(YamlValue::Mapping(event_map));
    } else {
        mapping.insert(
            yaml_key("verified"),
            YamlValue::Sequence(vec![YamlValue::Mapping(event_map)]),
        );
    }

    let mut refreshed = 0usize;
    if let Some(YamlValue::Sequence(ref mut src_seq)) = mapping.get_mut(yaml_key("sources")) {
        for item in src_seq.iter_mut() {
            let Some(smap) = item.as_mapping_mut() else {
                continue;
            };
            let Some(uri) = yaml_get_str(smap, "resource").map(ToString::to_string) else {
                continue;
            };
            if let SourceResolve::Resolved {
                hash, commit_short, ..
            } = resolve_source_uri(cfg, store, &uri, None)?
            {
                smap.insert(yaml_key("x-kcli-hash"), yaml_key(&hash));
                if let Some(c) = commit_short {
                    smap.insert(yaml_key("x-kcli-commit"), yaml_key(&c));
                }
                refreshed += 1;
            }
        }
    }

    let rendered = render_frontmatter_and_body(&mapping, &body)?;
    atomic_write_file(&abs_path, rendered.as_bytes())?;
    let _ = sync_index_md(cfg)?;
    let _ = append_log_md(cfg, "kb verify", &format!("verified `{cid}` by `{actor}`"))?;

    Ok(MutationOutcome {
        action: "kb verify".to_string(),
        concept_ids: vec![cid.clone()],
        summary: format!("verified `{cid}` by `{actor}` (refreshed {refreshed} anchors)"),
        discovered_count: 0,
        refreshed_count: refreshed,
    })
}

/// Mark a concept `status: deprecated` with optional `superseded_by` target and sync index/log.
pub fn deprecate_concept(
    cfg: &CompiledConfig,
    concept_id: &str,
    superseded_by: Option<&str>,
) -> Result<MutationOutcome, OkfError> {
    let cid = normalize_concept_arg(cfg, concept_id, false)?;
    let abs_path = concept_abs_path(cfg, &cid)?;
    if !abs_path.is_file() {
        return Err(OkfError::NotFound(cid));
    }

    let raw = fs::read_to_string(&abs_path)?;
    let FrontmatterSplit::Valid {
        mut mapping, body, ..
    } = split_frontmatter(&raw)
    else {
        return Err(OkfError::InvalidInput(format!(
            "concept `{cid}` lacks valid YAML frontmatter"
        )));
    };

    mapping.insert(yaml_key("status"), yaml_key("deprecated"));
    if let Some(sup) = superseded_by {
        let norm_sup = normalize_concept_arg(cfg, sup, false)?;
        mapping.insert(yaml_key("superseded_by"), yaml_key(&norm_sup));
    }

    let rendered = render_frontmatter_and_body(&mapping, &body)?;
    atomic_write_file(&abs_path, rendered.as_bytes())?;
    let _ = sync_index_md(cfg)?;
    let note = match superseded_by {
        Some(s) => format!("deprecated `{cid}` -> superseded by `{s}`"),
        None => format!("deprecated `{cid}`"),
    };
    let _ = append_log_md(cfg, "kb deprecate", &note)?;

    Ok(MutationOutcome {
        action: "kb deprecate".to_string(),
        concept_ids: vec![cid],
        summary: note,
        discovered_count: 0,
        refreshed_count: 0,
    })
}

/// Package regular `.md` files inside the OKF bundle into a compressed `.tar.gz` archive.
pub fn pack_bundle(cfg: &CompiledConfig, out_archive: &Path) -> Result<MutationOutcome, OkfError> {
    let bundle_dir = cfg.okf_bundle_dir();
    if !bundle_dir.is_dir() {
        return Err(OkfError::NotFound(bundle_dir.display().to_string()));
    }
    if let Some(parent) = out_archive.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let _ = ensure_bundle_dir_safe(cfg)?;

    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for entry in WalkDir::new(&bundle_dir)
        .follow_root_links(false)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| allow_bundle_entry(cfg, e))
        .flatten()
    {
        if entry.file_type().is_symlink() || !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Ok(rel) = path.strip_prefix(&bundle_dir) else {
            continue;
        };
        files.push((
            normalize_rel_path(&rel.to_string_lossy()),
            path.to_path_buf(),
        ));
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let out_file = fs::File::create(out_archive)?;
    let encoder = GzEncoder::new(out_file, Compression::default());
    let mut builder = Builder::new(encoder);

    for (rel_path, abs_path) in &files {
        builder.append_path_with_name(abs_path, rel_path)?;
    }
    let encoder = builder.into_inner()?;
    encoder.finish()?;

    Ok(MutationOutcome {
        action: "kb pack".to_string(),
        concept_ids: files.iter().map(|(r, _)| r.clone()).collect(),
        summary: format!(
            "packed {} markdown files into `{}`",
            files.len(),
            out_archive.display()
        ),
        discovered_count: 0,
        refreshed_count: files.len(),
    })
}

fn validate_safe_archive_rel_md(raw_path: &Path) -> Result<Option<String>, OkfError> {
    if raw_path.is_absolute() {
        return Err(OkfError::UnsafeArchive(raw_path.display().to_string()));
    }
    let mut segs = Vec::new();
    for comp in raw_path.components() {
        match comp {
            Component::Normal(os) => {
                let s = os.to_string_lossy();
                if s.is_empty() || s == ".." || s == ".git" || s.contains('\\') || s.contains('\0')
                {
                    return Err(OkfError::UnsafeArchive(raw_path.display().to_string()));
                }
                segs.push(s.into_owned());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(OkfError::UnsafeArchive(raw_path.display().to_string()));
            }
        }
    }
    if segs.is_empty() {
        return Ok(None);
    }
    let joined = segs.join("/");
    if joined.ends_with(".md") {
        Ok(Some(joined))
    } else {
        Ok(None)
    }
}

/// Safely import an external OKF directory or `.tar.gz` archive into `cfg.okf_bundle_dir()`.
pub fn import_bundle(cfg: &CompiledConfig, src: &Path) -> Result<MutationOutcome, OkfError> {
    if fs::symlink_metadata(src).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(OkfError::UnsafeArchive(src.display().to_string()));
    }
    if !src.exists() {
        return Err(OkfError::NotFound(src.display().to_string()));
    }

    let bundle_dir = ensure_bundle_dir_safe(cfg)?;
    fs::create_dir_all(&bundle_dir)?;

    let mut pending_files: Vec<(String, Vec<u8>)> = Vec::new();

    if src.is_dir() {
        for entry in WalkDir::new(src)
            .follow_root_links(false)
            .follow_links(false)
            .into_iter()
        {
            let entry = entry.map_err(|e| OkfError::Io(std::io::Error::other(e.to_string())))?;
            if entry.file_type().is_symlink() {
                return Err(OkfError::UnsafeArchive(entry.path().display().to_string()));
            }
            if entry.file_name().to_string_lossy() == ".git" {
                return Err(OkfError::UnsafeArchive(entry.path().display().to_string()));
            }
            if !entry.file_type().is_file() {
                continue;
            }
            let rel = entry
                .path()
                .strip_prefix(src)
                .map_err(|_| OkfError::UnsafeArchive(entry.path().display().to_string()))?;
            if let Some(norm) = validate_safe_archive_rel_md(rel)? {
                pending_files.push((norm, fs::read(entry.path())?));
            }
        }
    } else {
        let f = fs::File::open(src)?;
        let decoder = GzDecoder::new(f);
        let mut archive = Archive::new(decoder);
        for entry_res in archive.entries()? {
            let mut entry = entry_res?;
            let etype = entry.header().entry_type();
            let raw_p = entry.path()?.into_owned();
            if etype == EntryType::Symlink || etype == EntryType::Link {
                return Err(OkfError::UnsafeArchive(raw_p.display().to_string()));
            }
            if etype.is_dir() {
                let _ = validate_safe_archive_rel_md(&raw_p)?;
                continue;
            }
            if !etype.is_file() {
                return Err(OkfError::UnsafeArchive(raw_p.display().to_string()));
            }
            if let Some(norm) = validate_safe_archive_rel_md(&raw_p)? {
                use std::io::Read;
                let mut buf = Vec::new();
                entry.read_to_end(&mut buf)?;
                pending_files.push((norm, buf));
            }
        }
    }

    pending_files.sort_by(|a, b| a.0.cmp(&b.0));

    let bundle_rel = sanitize_repo_rel_path(&cfg.raw.project.okf_bundle).unwrap_or_default();
    let mut validated: Vec<(String, PathBuf, Vec<u8>)> = Vec::new();
    for (raw_rel_md, bytes) in pending_files {
        let rel_md = if !bundle_rel.is_empty() && raw_rel_md.starts_with(&format!("{bundle_rel}/"))
        {
            raw_rel_md[bundle_rel.len() + 1..].to_string()
        } else {
            raw_rel_md
        };
        // Do not blindly clobber host bundle's index.md/log.md during import; sync_index_md regenerates index.md cleanly.
        if rel_md == "index.md" || rel_md == "log.md" {
            continue;
        }
        let cid = rel_md.strip_suffix(".md").unwrap_or(&rel_md).to_string();
        let norm_cid = normalize_concept_arg(cfg, &cid, false)?;
        let dst_path = concept_abs_path(cfg, &norm_cid)?;
        validated.push((norm_cid, dst_path, bytes));
    }

    let mut imported_cids = Vec::new();
    for (norm_cid, dst_path, bytes) in validated {
        atomic_write_file(&dst_path, &bytes)?;
        if let Ok(text) = std::str::from_utf8(&bytes) {
            if matches!(
                split_frontmatter(text),
                FrontmatterSplit::Valid { .. } | FrontmatterSplit::InvalidYaml(_)
            ) {
                imported_cids.push(norm_cid);
            }
        } else {
            imported_cids.push(norm_cid);
        }
    }

    let _ = sync_index_md(cfg)?;
    let _ = append_log_md(
        cfg,
        "kb import",
        &format!(
            "imported {} concept files from `{}`",
            imported_cids.len(),
            src.display()
        ),
    )?;

    Ok(MutationOutcome {
        action: "kb import".to_string(),
        concept_ids: imported_cids.clone(),
        summary: format!(
            "imported {} concepts from `{}`",
            imported_cids.len(),
            src.display()
        ),
        discovered_count: 0,
        refreshed_count: imported_cids.len(),
    })
}

#[derive(Debug, Clone)]
pub struct FrontmatterHeaderInfo {
    pub concept_type: Option<String>,
    pub title: Option<String>,
    pub migrated_from: Option<String>,
}

/// Inspect existing Markdown frontmatter without modifying anything on disk.
pub fn inspect_frontmatter_header(raw: &str) -> Option<FrontmatterHeaderInfo> {
    match split_frontmatter(raw) {
        FrontmatterSplit::Valid { mapping, .. } => {
            let concept_type = yaml_get_str(&mapping, "type").map(ToString::to_string);
            let title = yaml_get_str(&mapping, "title").map(ToString::to_string);
            let migrated_from =
                yaml_get_str(&mapping, "x-kcli-migrated-from").map(ToString::to_string);
            if concept_type.is_some() || title.is_some() || migrated_from.is_some() {
                Some(FrontmatterHeaderInfo {
                    concept_type,
                    title,
                    migrated_from,
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct MigratedConceptRequest {
    pub concept_id: String,
    pub concept_type: String,
    pub title: String,
    pub desc: Option<String>,
    pub tags: Vec<String>,
    pub aliases: Vec<String>,
    pub verified_at_rfc: Option<String>,
    pub legacy_branch: Option<String>,
    pub migrated_from: String,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrateWriteOutcome {
    Created,
    Updated,
    SkippedExistingNative,
}

/// Losslessly create or update a migrated OKF v0.3 concept file, preserving unknown custom keys
/// and optional existing footnote-annotated bodies/sources during idempotent re-runs.
pub fn write_migrated_concept(
    cfg: &CompiledConfig,
    req: MigratedConceptRequest,
) -> Result<MigrateWriteOutcome, OkfError> {
    let cid = normalize_concept_arg(cfg, &req.concept_id, false)?;
    let _ = ensure_bundle_dir_safe(cfg)?;
    let abs_path = concept_abs_path(cfg, &cid)?;
    let exists = abs_path.is_file();

    let (mut mapping, existing_body) = if exists {
        let raw = fs::read_to_string(&abs_path)?;
        match split_frontmatter(&raw) {
            FrontmatterSplit::Valid { mapping, body, .. } => (mapping, body),
            FrontmatterSplit::NoFrontmatter => (Mapping::new(), raw),
            FrontmatterSplit::InvalidYaml(msg) => {
                return Err(OkfError::InvalidInput(format!(
                    "cannot migrate over `{cid}` with invalid YAML frontmatter: {msg}"
                )));
            }
        }
    } else {
        (Mapping::new(), String::new())
    };

    if exists
        && yaml_get_str(&mapping, "type").is_some()
        && yaml_get_str(&mapping, "x-kcli-migrated-from").is_none()
    {
        return Ok(MigrateWriteOutcome::SkippedExistingNative);
    }

    mapping.insert(yaml_key("type"), yaml_key(req.concept_type.trim()));
    if !req.title.trim().is_empty() {
        mapping.insert(yaml_key("title"), yaml_key(req.title.trim()));
    } else if !mapping.contains_key(yaml_key("title")) {
        mapping.insert(yaml_key("title"), yaml_key(&cid));
    }
    if let Some(ref desc) = req.desc {
        let d = desc.trim();
        if !d.is_empty() {
            mapping.insert(yaml_key("description"), yaml_key(d));
        }
    }

    if !req.tags.is_empty() {
        let mut merged = if exists {
            yaml_get_string_list(&mapping, "tags")
        } else {
            Vec::new()
        };
        for t in req.tags {
            let trimmed = t.trim();
            if !trimmed.is_empty() && !merged.iter().any(|x| x == trimmed) {
                merged.push(trimmed.to_string());
            }
        }
        let seq = merged.into_iter().map(YamlValue::String).collect();
        mapping.insert(yaml_key("tags"), YamlValue::Sequence(seq));
    }

    if !req.aliases.is_empty() {
        let mut merged = if exists {
            yaml_get_string_list(&mapping, "x-kcli-aliases")
        } else {
            Vec::new()
        };
        for a in req.aliases {
            let trimmed = a.trim();
            if !trimmed.is_empty() && !merged.iter().any(|x| x == trimmed) {
                merged.push(trimmed.to_string());
            }
        }
        let seq = merged.into_iter().map(YamlValue::String).collect();
        mapping.insert(yaml_key("x-kcli-aliases"), YamlValue::Sequence(seq));
    }

    if !mapping.contains_key(yaml_key("status")) {
        mapping.insert(yaml_key("status"), yaml_key("stable"));
    }

    let final_migrated_from =
        if exists && req.concept_type.trim().eq_ignore_ascii_case("Domain Term") {
            let mut merged_sources: Vec<String> = Vec::new();
            if let Some(prev) = yaml_get_str(&mapping, "x-kcli-migrated-from") {
                for seg in prev.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if !merged_sources.iter().any(|s| s == seg) {
                        merged_sources.push(seg.to_string());
                    }
                }
            }
            for seg in req
                .migrated_from
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !merged_sources.iter().any(|s| s == seg) {
                    merged_sources.push(seg.to_string());
                }
            }
            merged_sources.join(", ")
        } else {
            req.migrated_from.trim().to_string()
        };
    mapping.insert(
        yaml_key("x-kcli-migrated-from"),
        yaml_key(&final_migrated_from),
    );
    if let Some(ref branch) = req.legacy_branch {
        let br = branch.trim();
        if !br.is_empty() {
            mapping.insert(yaml_key("x-kcli-legacy-branch"), yaml_key(br));
        }
    }

    if let Some(ref verified_at) = req.verified_at_rfc {
        let existing_ver = match mapping.get(yaml_key("verified")) {
            Some(YamlValue::Sequence(s)) => s.clone(),
            _ => Vec::new(),
        };
        if existing_ver.is_empty() {
            let mut ev = Mapping::new();
            ev.insert(yaml_key("by"), yaml_key("human:legacy-migration"));
            ev.insert(yaml_key("at"), yaml_key(verified_at));
            mapping.insert(
                yaml_key("verified"),
                YamlValue::Sequence(vec![YamlValue::Mapping(ev)]),
            );
        }
    }

    if !mapping.contains_key(yaml_key("generated")) {
        let now_rfc = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let gen_at = req.verified_at_rfc.as_deref().unwrap_or(&now_rfc);
        let mut gen_map = Mapping::new();
        gen_map.insert(yaml_key("by"), yaml_key("kcli/1.0"));
        gen_map.insert(yaml_key("at"), yaml_key(gen_at));
        mapping.insert(yaml_key("generated"), YamlValue::Mapping(gen_map));
    }

    let has_sources = matches!(
        mapping.get(yaml_key("sources")),
        Some(YamlValue::Sequence(s)) if !s.is_empty()
    );
    let out_body = if exists && has_sources && existing_body.contains("[^") {
        existing_body
    } else {
        req.body
    };

    let rendered = render_frontmatter_and_body(&mapping, &out_body)?;
    atomic_write_file(&abs_path, rendered.as_bytes())?;

    Ok(if exists {
        MigrateWriteOutcome::Updated
    } else {
        MigrateWriteOutcome::Created
    })
}

#[cfg(test)]
mod tests {
    use super::atomic_write_file;
    use std::fs;
    use std::sync::{Arc, Barrier};
    use std::thread;

    #[test]
    fn atomic_write_file_is_thread_safe_and_leaves_no_tmp_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("concurrent.md");
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for tid in 0..8 {
            let b = Arc::clone(&barrier);
            let p = target.clone();
            handles.push(thread::spawn(move || {
                b.wait();
                for iter in 0..20 {
                    let payload = format!("thread={tid} iter={iter}\n");
                    atomic_write_file(&p, payload.as_bytes()).expect("atomic_write_file");
                }
            }));
        }
        for h in handles {
            h.join().expect("thread join");
        }
        let final_txt = fs::read_to_string(&target).expect("read final");
        assert!(final_txt.starts_with("thread=") && final_txt.ends_with('\n'));
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .expect("readdir")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "unexpected temporary files leftover: {leftovers:?}"
        );
    }
}
