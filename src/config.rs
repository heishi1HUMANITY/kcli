use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};
use regex::Regex;
use serde::Deserialize;
use thiserror::Error;

pub const DEFAULT_INDEX_PATH: &str = ".git/kcli/index.sqlite";
pub const DEFAULT_OKF_BUNDLE: &str = "knowledge";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("not a git repository (and no kcli.toml found) from {0}")]
    RepoNotFound(PathBuf),

    #[error("KCLI_CONFIG points to missing or unreadable file: {0}")]
    MissingExplicitConfig(PathBuf),

    #[error("failed to read config file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse TOML config {path}: {source}")]
    TomlParse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },

    #[error("invalid glob pattern '{pattern}' in {field}: {source}")]
    InvalidGlob {
        field: String,
        pattern: String,
        #[source]
        source: globset::Error,
    },

    #[error("invalid regex pattern '{pattern}' in {field}: {source}")]
    InvalidRegex {
        field: String,
        pattern: String,
        #[source]
        source: regex::Error,
    },

    #[error("invalid configuration value in {field}: {message}")]
    InvalidValue { field: String, message: String },
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KcliConfig {
    pub project: ProjectConfig,
    pub paths: PathsConfig,
    pub roles: RolesConfig,
    pub history: HistoryConfig,
    pub schemas: Vec<SchemaConfig>,
    pub docs: Vec<DocConfig>,
    pub limits: LimitsConfig,
    pub legacy: LegacyConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LegacyConfig {
    pub synonyms_paths: Vec<String>,
    pub glossary_paths: Vec<String>,
    pub notes_globs: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectConfig {
    pub name: Option<String>,
    pub index_path: String,
    pub okf_bundle: String,
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            name: None,
            index_path: DEFAULT_INDEX_PATH.to_string(),
            okf_bundle: DEFAULT_OKF_BUNDLE.to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PathsConfig {
    pub exclude: Vec<String>,
    pub strip_prefixes: Vec<String>,
}

impl Default for PathsConfig {
    fn default() -> Self {
        Self {
            exclude: vec![
                "vendor/**".to_string(),
                "node_modules/**".to_string(),
                "**/generated/**".to_string(),
                "secrets/**".to_string(),
            ],
            strip_prefixes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct RolesConfig {
    pub code: BTreeMap<String, Vec<String>>,
    pub data: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryConfig {
    pub ticket_patterns: Vec<String>,
    pub pr_merge_pattern: Option<String>,
    pub parent_ticket_pattern: Option<String>,
    pub strip_title_patterns: Vec<String>,
    pub release_branches: Vec<String>,
    pub release_notes_glob: Option<String>,
    pub doc_only_globs: Vec<String>,
    pub downstream_branch: Option<String>,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            ticket_patterns: vec![r"(?i)\b([A-Z][A-Z0-9_]+-\d+)\b".to_string()],
            pr_merge_pattern: Some(
                r#"(?i)(?:Merge pull request #(\d+)|\(#(\d+)\)"?\s*$)"#.to_string(),
            ),
            parent_ticket_pattern: Some(
                r"(?i)parent(?:_ticket)?:\s*([A-Z][A-Z0-9_]+-\d+)".to_string(),
            ),
            strip_title_patterns: vec![r"^\[(?:STG|DEV|PROD)\]\s*".to_string()],
            release_branches: Vec::new(),
            release_notes_glob: None,
            doc_only_globs: vec![
                "releases/**".to_string(),
                "docs/**".to_string(),
                "**/*.md".to_string(),
            ],
            downstream_branch: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchemaConfig {
    pub driver: String,
    #[serde(default)]
    pub dsn_env: Option<String>,
    #[serde(default)]
    pub migrations_dir: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocConfig {
    pub name: String,
    pub glob: String,
    #[serde(default = "default_split_headings")]
    pub split_headings: Vec<String>,
}

fn default_split_headings() -> Vec<String> {
    vec!["h2".to_string(), "h3".to_string(), "h4".to_string()]
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitsConfig {
    pub default_list_limit: usize,
    pub tail_ids_limit: usize,
    pub max_okf_concept_chars: usize,
    pub max_indexed_ticket_body_chars: usize,
    pub max_commit_functions_tracked: usize,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            default_list_limit: 20,
            tail_ids_limit: 100,
            max_okf_concept_chars: 9000,
            max_indexed_ticket_body_chars: 20000,
            max_commit_functions_tracked: 60,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompiledDocConfig {
    pub name: String,
    pub glob: GlobSet,
    pub split_headings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CompiledConfig {
    pub repo_root: PathBuf,
    pub config_source: Option<PathBuf>,
    pub raw: KcliConfig,
    exclude_set: GlobSet,
    code_roles: Vec<(String, GlobSet)>,
    data_roles: Vec<(String, GlobSet)>,
    doc_only_set: GlobSet,
    pub release_notes_set: Option<GlobSet>,
    pub legacy_notes_set: Option<GlobSet>,
    pub ticket_regexes: Vec<Regex>,
    pub pr_merge_regex: Option<Regex>,
    pub parent_ticket_regex: Option<Regex>,
    pub strip_title_regexes: Vec<Regex>,
    pub docs: Vec<CompiledDocConfig>,
}

impl CompiledConfig {
    pub fn load_from_dir(start_dir: &Path) -> Result<Self, ConfigError> {
        let repo_root = discover_repo_root(start_dir)?;
        Self::load_for_repo_root(&repo_root)
    }

    pub fn load_for_repo_root(repo_root: &Path) -> Result<Self, ConfigError> {
        let canonical_root = repo_root
            .canonicalize()
            .unwrap_or_else(|_| repo_root.to_path_buf());

        if let Some(env_val) = env::var_os("KCLI_CONFIG") {
            let env_str = env_val.to_string_lossy();
            if !env_str.trim().is_empty() {
                let candidate = PathBuf::from(&env_val);
                let resolved = if candidate.is_absolute() {
                    candidate
                } else {
                    canonical_root.join(candidate)
                };
                if !resolved.is_file() {
                    return Err(ConfigError::MissingExplicitConfig(resolved));
                }
                let text = fs::read_to_string(&resolved).map_err(|source| ConfigError::Io {
                    path: resolved.clone(),
                    source,
                })?;
                return Self::from_toml_str(&text, canonical_root, Some(resolved));
            }
        }

        let default_path = canonical_root.join("kcli.toml");
        if default_path.is_file() {
            let text = fs::read_to_string(&default_path).map_err(|source| ConfigError::Io {
                path: default_path.clone(),
                source,
            })?;
            Self::from_toml_str(&text, canonical_root, Some(default_path))
        } else {
            Self::compile(KcliConfig::default(), canonical_root, None)
        }
    }

    pub fn from_toml_str(
        toml_text: &str,
        repo_root: PathBuf,
        source: Option<PathBuf>,
    ) -> Result<Self, ConfigError> {
        let parsed: KcliConfig = toml::from_str(toml_text).map_err(|e| ConfigError::TomlParse {
            path: source
                .clone()
                .unwrap_or_else(|| repo_root.join("kcli.toml")),
            source: e,
        })?;
        Self::compile(parsed, repo_root, source)
    }

    pub fn compile(
        mut raw: KcliConfig,
        repo_root: PathBuf,
        config_source: Option<PathBuf>,
    ) -> Result<Self, ConfigError> {
        if raw.project.index_path.trim().is_empty() {
            return Err(ConfigError::InvalidValue {
                field: "project.index_path".to_string(),
                message: "must not be empty".to_string(),
            });
        }
        if raw.project.okf_bundle.trim().is_empty() {
            return Err(ConfigError::InvalidValue {
                field: "project.okf_bundle".to_string(),
                message: "must not be empty".to_string(),
            });
        }
        for (field, val) in [
            ("limits.default_list_limit", raw.limits.default_list_limit),
            ("limits.tail_ids_limit", raw.limits.tail_ids_limit),
            (
                "limits.max_okf_concept_chars",
                raw.limits.max_okf_concept_chars,
            ),
            (
                "limits.max_indexed_ticket_body_chars",
                raw.limits.max_indexed_ticket_body_chars,
            ),
            (
                "limits.max_commit_functions_tracked",
                raw.limits.max_commit_functions_tracked,
            ),
        ] {
            if val == 0 {
                return Err(ConfigError::InvalidValue {
                    field: field.to_string(),
                    message: "must be greater than 0".to_string(),
                });
            }
        }

        for (idx, schema) in raw.schemas.iter().enumerate() {
            if !matches!(
                schema.driver.as_str(),
                "mysql" | "postgres" | "sqlite" | "ddl_only"
            ) {
                return Err(ConfigError::InvalidValue {
                    field: format!("schemas[{idx}].driver"),
                    message: format!(
                        "unsupported driver '{}' (expected mysql|postgres|sqlite|ddl_only)",
                        schema.driver
                    ),
                });
            }
        }

        if !raw.roles.code.contains_key("test") {
            raw.roles.code.insert(
                "test".to_string(),
                vec![
                    "**/*_test.*".to_string(),
                    "**/tests/**".to_string(),
                    "**/*.spec.*".to_string(),
                    "**/*.test.*".to_string(),
                ],
            );
        }

        let exclude_set = build_exclude_globset(&raw.paths.exclude)?;

        let mut code_roles = Vec::new();
        if let Some(pats) = raw.roles.code.get("test") {
            code_roles.push(("test".to_string(), build_globset(pats, "roles.code.test")?));
        }
        if let Some(pats) = raw.roles.code.get("entrypoint") {
            code_roles.push((
                "entrypoint".to_string(),
                build_globset(pats, "roles.code.entrypoint")?,
            ));
        }
        for (role, pats) in &raw.roles.code {
            if role != "test" && role != "entrypoint" {
                code_roles.push((
                    role.clone(),
                    build_globset(pats, &format!("roles.code.{role}"))?,
                ));
            }
        }

        let mut data_roles = Vec::new();
        for (role, pats) in &raw.roles.data {
            data_roles.push((
                role.clone(),
                build_globset(pats, &format!("roles.data.{role}"))?,
            ));
        }

        let doc_only_set = build_globset(&raw.history.doc_only_globs, "history.doc_only_globs")?;
        let release_notes_set = match &raw.history.release_notes_glob {
            Some(pat) if !pat.trim().is_empty() => Some(build_globset(
                std::slice::from_ref(pat),
                "history.release_notes_glob",
            )?),
            _ => None,
        };
        let legacy_notes_set = if raw.legacy.notes_globs.is_empty() {
            None
        } else {
            Some(build_globset(
                &raw.legacy.notes_globs,
                "legacy.notes_globs",
            )?)
        };

        let mut ticket_regexes = Vec::with_capacity(raw.history.ticket_patterns.len());
        for pat in &raw.history.ticket_patterns {
            ticket_regexes.push(Regex::new(pat).map_err(|source| ConfigError::InvalidRegex {
                field: "history.ticket_patterns".to_string(),
                pattern: pat.clone(),
                source,
            })?);
        }

        let pr_merge_regex = match &raw.history.pr_merge_pattern {
            Some(pat) if !pat.trim().is_empty() => {
                Some(Regex::new(pat).map_err(|source| ConfigError::InvalidRegex {
                    field: "history.pr_merge_pattern".to_string(),
                    pattern: pat.clone(),
                    source,
                })?)
            }
            _ => None,
        };

        let parent_ticket_regex = match &raw.history.parent_ticket_pattern {
            Some(pat) if !pat.trim().is_empty() => {
                Some(Regex::new(pat).map_err(|source| ConfigError::InvalidRegex {
                    field: "history.parent_ticket_pattern".to_string(),
                    pattern: pat.clone(),
                    source,
                })?)
            }
            _ => None,
        };

        let mut strip_title_regexes = Vec::with_capacity(raw.history.strip_title_patterns.len());
        for pat in &raw.history.strip_title_patterns {
            strip_title_regexes.push(Regex::new(pat).map_err(|source| {
                ConfigError::InvalidRegex {
                    field: "history.strip_title_patterns".to_string(),
                    pattern: pat.clone(),
                    source,
                }
            })?);
        }

        let mut docs = Vec::with_capacity(raw.docs.len());
        for (idx, doc) in raw.docs.iter().enumerate() {
            if doc.name.trim().is_empty() {
                return Err(ConfigError::InvalidValue {
                    field: format!("docs[{idx}].name"),
                    message: "must not be empty".to_string(),
                });
            }
            if doc.glob.trim().is_empty() {
                return Err(ConfigError::InvalidValue {
                    field: format!("docs[{idx}].glob"),
                    message: "must not be empty".to_string(),
                });
            }
            let glob = build_globset(
                std::slice::from_ref(&doc.glob),
                &format!("docs[{idx}].glob"),
            )?;
            docs.push(CompiledDocConfig {
                name: doc.name.clone(),
                glob,
                split_headings: doc.split_headings.clone(),
            });
        }

        Ok(Self {
            repo_root,
            config_source,
            raw,
            exclude_set,
            code_roles,
            data_roles,
            doc_only_set,
            release_notes_set,
            legacy_notes_set,
            ticket_regexes,
            pr_merge_regex,
            parent_ticket_regex,
            strip_title_regexes,
            docs,
        })
    }

    pub fn project_name(&self) -> String {
        if let Some(name) = &self.raw.project.name {
            if !name.trim().is_empty() {
                return name.clone();
            }
        }
        self.repo_root
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("kcli-project")
            .to_string()
    }

    pub fn index_path(&self) -> PathBuf {
        let norm_raw = self.raw.project.index_path.trim().replace('\\', "/");
        let trimmed = norm_raw.trim_start_matches("./");
        if let Some(sub) = trimmed.strip_prefix(".git/") {
            if let Some(safe_sub) = sanitize_repo_rel_path(sub) {
                if !safe_sub.is_empty() {
                    if let Some(git_dir) = resolve_git_dir(&self.repo_root) {
                        return git_dir.join(safe_sub);
                    }
                }
            }
        }
        resolve_rel_or_abs(&self.repo_root, &self.raw.project.index_path)
    }

    pub fn lock_path(&self) -> PathBuf {
        let idx = self.index_path();
        match idx.parent() {
            Some(parent) => parent.join("index.lock"),
            None => resolve_git_dir(&self.repo_root)
                .unwrap_or_else(|| self.repo_root.join(".git"))
                .join("kcli/index.lock"),
        }
    }

    pub fn okf_bundle_dir(&self) -> PathBuf {
        resolve_rel_or_abs(&self.repo_root, &self.raw.project.okf_bundle)
    }

    pub fn exclude_matcher(&self) -> ExcludeMatcher {
        ExcludeMatcher {
            exclude_set: self.exclude_set.clone(),
        }
    }

    pub fn is_excluded(&self, rel_path: &str) -> bool {
        is_excluded_with_set(&self.exclude_set, rel_path)
    }

    pub fn is_excluded_dir(&self, rel_dir: &str) -> bool {
        self.is_excluded(rel_dir)
    }

    pub fn classify_code_role(&self, rel_path: &str) -> Option<&str> {
        let norm = normalize_rel_path(rel_path);
        for (role, set) in &self.code_roles {
            if set.is_match(&norm) {
                return Some(role.as_str());
            }
        }
        None
    }

    pub fn classify_data_role(&self, table_name: &str) -> Option<&str> {
        for (role, set) in &self.data_roles {
            if set.is_match(table_name) {
                return Some(role.as_str());
            }
        }
        None
    }

    pub fn is_doc_only(&self, rel_path: &str) -> bool {
        let norm = normalize_rel_path(rel_path);
        self.doc_only_set.is_match(&norm)
    }

    pub fn strip_display_prefix(&self, rel_path: &str) -> String {
        let norm = normalize_rel_path(rel_path);
        for prefix in &self.raw.paths.strip_prefixes {
            let pnorm = normalize_rel_path(prefix);
            let with_slash = if pnorm.ends_with('/') {
                pnorm
            } else {
                format!("{pnorm}/")
            };
            if let Some(rest) = norm.strip_prefix(&with_slash) {
                if !rest.is_empty() {
                    return rest.to_string();
                }
            }
        }
        norm
    }
}

#[derive(Debug, Clone)]
pub struct ExcludeMatcher {
    exclude_set: GlobSet,
}

impl ExcludeMatcher {
    pub fn is_excluded(&self, rel_path: &str) -> bool {
        is_excluded_with_set(&self.exclude_set, rel_path)
    }

    pub fn is_excluded_dir(&self, rel_dir: &str) -> bool {
        self.is_excluded(rel_dir)
    }
}

fn is_excluded_with_set(exclude_set: &GlobSet, rel_path: &str) -> bool {
    let Some(norm) = sanitize_repo_rel_path(rel_path) else {
        return true;
    };
    if norm.is_empty() {
        return false;
    }
    if exclude_set.is_match(&norm) {
        return true;
    }
    // Also check directory-subtree probes so `exclude_dir("vendor")` catches `vendor/**`.
    let probe = format!("{norm}/_kcli_probe");
    if exclude_set.is_match(&probe) {
        return true;
    }
    // Check ancestor directory prefixes against direct file/dir exclusions.
    for (pos, ch) in norm.char_indices() {
        if ch == '/' && pos > 0 && exclude_set.is_match(&norm[..pos]) {
            return true;
        }
    }
    false
}

pub fn discover_repo_root(start_dir: &Path) -> Result<PathBuf, ConfigError> {
    let start = start_dir.canonicalize().map_err(|source| ConfigError::Io {
        path: start_dir.to_path_buf(),
        source,
    })?;
    if !start.is_dir() {
        return Err(ConfigError::InvalidValue {
            field: "--repo".to_string(),
            message: format!("path is not a directory: {}", start.display()),
        });
    }
    let mut cur: Option<&Path> = Some(start.as_path());
    while let Some(dir) = cur {
        if dir.join(".git").exists() {
            return Ok(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    let mut cur2: Option<&Path> = Some(start.as_path());
    while let Some(dir) = cur2 {
        if dir.join("kcli.toml").is_file() {
            return Ok(dir.to_path_buf());
        }
        cur2 = dir.parent();
    }
    Err(ConfigError::RepoNotFound(start))
}

/// Resolve the actual `.git` directory for a normal checkout, linked worktree (`git worktree add`),
/// or submodule where `.git` is a file containing `gitdir: <path>`.
pub fn resolve_git_dir(repo_root: &Path) -> Option<PathBuf> {
    let dot_git = repo_root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    if dot_git.is_file() {
        let raw = fs::read_to_string(&dot_git).ok()?;
        let cleaned = raw.trim_start_matches('\u{feff}');
        for line in cleaned.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("gitdir:") {
                let target = rest.trim();
                if target.is_empty() || target.contains('\0') {
                    return None;
                }
                let target_path = Path::new(target);
                let joined = if target_path.is_absolute() {
                    target_path.to_path_buf()
                } else {
                    repo_root.join(target_path)
                };
                let resolved = joined.canonicalize().unwrap_or(joined);
                if resolved.is_dir() {
                    return Some(resolved);
                }
                return None;
            }
        }
    }
    None
}

/// Sanitize and lexically normalize a repository-relative path.
/// Returns `None` if the path escapes the repository root via `..`, contains null bytes,
/// or uses a filesystem prefix/root escape.
pub fn sanitize_repo_rel_path(path: &str) -> Option<String> {
    if path.contains('\0') {
        return None;
    }
    let replaced = path.replace('\\', "/");
    if replaced.starts_with('/') {
        return None;
    }
    // Reject Windows drive prefixes (e.g. "C:/...") or UNC-style prefixes
    let bytes = replaced.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return None;
    }

    let mut stack: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            stack.pop()?;
            continue;
        }
        stack.push(seg);
    }
    Some(stack.join("/"))
}

pub fn normalize_rel_path(path: &str) -> String {
    sanitize_repo_rel_path(path).unwrap_or_default()
}

fn resolve_rel_or_abs(root: &Path, path_str: &str) -> PathBuf {
    let p = Path::new(path_str);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    }
}

fn build_globset(patterns: &[String], field: &str) -> Result<GlobSet, ConfigError> {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        let trimmed = pat.trim();
        if trimmed.is_empty() {
            continue;
        }
        let glob = Glob::new(trimmed).map_err(|source| ConfigError::InvalidGlob {
            field: field.to_string(),
            pattern: pat.clone(),
            source,
        })?;
        builder.add(glob);
    }
    builder.build().map_err(|source| ConfigError::InvalidGlob {
        field: field.to_string(),
        pattern: "<globset>".to_string(),
        source,
    })
}

fn build_exclude_globset(patterns: &[String]) -> Result<GlobSet, ConfigError> {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        let trimmed = pat.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut norm = trimmed.replace('\\', "/");
        while let Some(rest) = norm.strip_prefix("./") {
            norm = rest.to_string();
        }
        norm = norm.trim_start_matches('/').to_string();
        if norm.is_empty() {
            continue;
        }
        let glob = Glob::new(&norm).map_err(|source| ConfigError::InvalidGlob {
            field: "paths.exclude".to_string(),
            pattern: pat.clone(),
            source,
        })?;
        builder.add(glob);
        if norm.ends_with('/') {
            let sub = format!("{norm}**");
            let sub_glob = Glob::new(&sub).map_err(|source| ConfigError::InvalidGlob {
                field: "paths.exclude".to_string(),
                pattern: sub,
                source,
            })?;
            builder.add(sub_glob);
        }
    }
    builder.build().map_err(|source| ConfigError::InvalidGlob {
        field: "paths.exclude".to_string(),
        pattern: "<exclude>".to_string(),
        source,
    })
}
