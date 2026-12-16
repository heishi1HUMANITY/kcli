use std::path::Path;

use walkdir::WalkDir;

use crate::code_intel;
use crate::config::CompiledConfig;
use crate::doc_ingest;
use crate::git_ingest;
use crate::schema_ingest;
use crate::store::Store;

/// Count concept Markdown files under the OKF bundle (excluding reserved index.md and log.md).
pub fn count_bundle_concepts(bundle_dir: &Path) -> usize {
    if !bundle_dir.is_dir() {
        return 0;
    }
    let mut count = 0usize;
    for entry in WalkDir::new(bundle_dir)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let rel = path.strip_prefix(bundle_dir).unwrap_or(path);
        if rel.components().count() == 1 {
            if let Some(name) = rel.file_name().and_then(|n| n.to_str()) {
                if name == "index.md" || name == "log.md" {
                    continue;
                }
            }
        }
        count += 1;
    }
    count
}

pub fn compute_bundle_signature(bundle_dir: &Path) -> String {
    if !bundle_dir.is_dir() {
        return "none".to_string();
    }
    let mut entries = Vec::new();
    for entry in WalkDir::new(bundle_dir)
        .follow_links(false)
        .into_iter()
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
            .strip_prefix(bundle_dir)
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
        code_intel::sha256_16hex(entries.join("\n").as_bytes())
    }
}

pub fn adapters_ready(cfg: &CompiledConfig, store: &Store) -> bool {
    code_intel::is_ready(cfg, store)
        && git_ingest::is_ready(cfg, store)
        && schema_ingest::is_ready(cfg, store)
        && doc_ingest::is_ready(cfg, store)
}
