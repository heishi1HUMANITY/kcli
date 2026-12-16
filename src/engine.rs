use std::path::Path;
use std::time::Duration;

use thiserror::Error;

use crate::code_intel;
use crate::config::{discover_repo_root, CompiledConfig, ConfigError};
use crate::cooccur;
use crate::doc_ingest;
use crate::format::{OverviewDto, SyncStatusDto};
use crate::git_ingest;
use crate::okf;
use crate::schema_ingest;
use crate::store::{
    acquire_sync_lock, probe_sync_in_progress, LockOutcome, Store, StoreError, StoreStats,
    DEFAULT_LOCK_WAIT_MS,
};

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("{0}")]
    Config(#[from] ConfigError),

    #[error("{0}")]
    Store(#[from] StoreError),

    #[error("{0}")]
    CheckFailed(String),

    #[error("{0}")]
    Runtime(String),
}

pub fn overview(start_dir: &Path) -> Result<OverviewDto, EngineError> {
    let repo_root = match discover_repo_root(start_dir) {
        Ok(root) => root,
        Err(ConfigError::RepoNotFound(_)) => {
            return Ok(OverviewDto {
                repo_name: None,
                config_source: None,
                okf_concepts: 0,
                index_exists: false,
                indexed_commits: 0,
                indexed_tickets: 0,
                last_sync_at: None,
                sync_in_progress: false,
            });
        }
        Err(err) => return Err(EngineError::Config(err)),
    };

    let cfg = CompiledConfig::load_for_repo_root(&repo_root)?;
    let idx_path = cfg.index_path();
    let bundle_dir = cfg.okf_bundle_dir();
    let disk_concepts = okf::count_bundle_concepts(&bundle_dir);

    let sync_in_progress = probe_sync_in_progress(&cfg.lock_path());

    let (index_exists, stats) = if idx_path.is_file() {
        let store = Store::open_ro(&idx_path)?;
        if store.is_initialized()? {
            (true, store.stats()?)
        } else {
            (false, StoreStats::default())
        }
    } else {
        (false, StoreStats::default())
    };

    Ok(OverviewDto {
        repo_name: Some(cfg.project_name()),
        config_source: cfg.config_source.as_ref().map(|p| p.display().to_string()),
        okf_concepts: stats.okf_concepts.max(disk_concepts),
        index_exists,
        indexed_commits: stats.commits,
        indexed_tickets: stats.tickets,
        last_sync_at: stats.last_sync_at,
        sync_in_progress,
    })
}

pub fn sync_status(start_dir: &Path) -> Result<SyncStatusDto, EngineError> {
    let cfg = CompiledConfig::load_from_dir(start_dir)?;
    let idx_path = cfg.index_path();
    let bundle_dir = cfg.okf_bundle_dir();
    let disk_concepts = okf::count_bundle_concepts(&bundle_dir);

    let (sync_in_progress, stats) = match acquire_sync_lock(
        &cfg.lock_path(),
        Duration::from_millis(DEFAULT_LOCK_WAIT_MS),
    )? {
        LockOutcome::Acquired(_guard) => {
            let store = Store::open_rw(&idx_path)?;
            let _ = (
                git_ingest::is_ready(&cfg, &store),
                schema_ingest::is_ready(&cfg, &store),
                doc_ingest::is_ready(&cfg, &store),
                cooccur::is_ready(&cfg, &store),
                okf::adapters_ready(&cfg, &store),
                code_intel::is_ready(&cfg, &store),
            );
            (false, store.stats()?)
        }
        LockOutcome::SyncInProgress => {
            let uninit_stats = || StoreStats {
                db_status: "sync_in_progress_uninitialized".to_string(),
                ..StoreStats::default()
            };
            if idx_path.is_file() {
                let store = Store::open_ro(&idx_path)?;
                if store.is_initialized()? {
                    (true, store.stats()?)
                } else {
                    (true, uninit_stats())
                }
            } else {
                (true, uninit_stats())
            }
        }
    };

    Ok(SyncStatusDto {
        project_name: cfg.project_name(),
        index_path: idx_path.display().to_string(),
        okf_bundle: bundle_dir.display().to_string(),
        commits: stats.commits,
        reachable_commits: stats.reachable_commits,
        tickets: stats.tickets,
        cached_blobs: stats.cached_blobs,
        doc_sections: stats.doc_sections,
        okf_concepts: stats.okf_concepts.max(disk_concepts),
        pmi_pairs: stats.pmi_pairs,
        db_status: stats.db_status,
        last_sync_at: stats.last_sync_at,
        last_sync_ms: stats.last_sync_ms,
        sync_in_progress,
    })
}

pub fn not_implemented(feature: &str) -> EngineError {
    EngineError::Runtime(format!(
        "{feature} is not implemented yet in this phase (see docs/SPEC.md roadmap)"
    ))
}
