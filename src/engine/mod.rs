pub mod brief;
pub mod find;
pub mod inspect;
pub mod migrate;
pub mod query;

pub use brief::{run_brief, BriefRequest};
pub use find::{run_find, FindAxisKind, FindRequest, FindSortKind};
pub use inspect::{run_inspect, InspectRequest};
pub use migrate::sync_migrate_legacy;

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::code_intel;
use crate::config::{discover_repo_root, CompiledConfig, ConfigError};
use crate::cooccur;
use crate::doc_ingest;
use crate::format::{
    render_kb_action, render_kb_check, KbActionReportDto, KbCheckReportDto, KbIssueDto,
    OverviewDto, SyncReportDto, SyncStatusDto,
};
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

impl From<rusqlite::Error> for EngineError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Store(StoreError::Sqlite(e))
    }
}

impl From<code_intel::CodeIntelError> for EngineError {
    fn from(e: code_intel::CodeIntelError) -> Self {
        Self::Runtime(e.to_string())
    }
}

impl From<git_ingest::GitIngestError> for EngineError {
    fn from(e: git_ingest::GitIngestError) -> Self {
        Self::Runtime(e.to_string())
    }
}

impl From<schema_ingest::SchemaIngestError> for EngineError {
    fn from(e: schema_ingest::SchemaIngestError) -> Self {
        Self::Runtime(e.to_string())
    }
}

impl From<doc_ingest::DocIngestError> for EngineError {
    fn from(e: doc_ingest::DocIngestError) -> Self {
        Self::Runtime(e.to_string())
    }
}

impl From<cooccur::CooccurError> for EngineError {
    fn from(e: cooccur::CooccurError) -> Self {
        Self::Runtime(e.to_string())
    }
}

impl From<okf::OkfError> for EngineError {
    fn from(e: okf::OkfError) -> Self {
        match e {
            okf::OkfError::Config(c) => Self::Config(c),
            okf::OkfError::Store(s) => Self::Store(s),
            other => Self::Runtime(other.to_string()),
        }
    }
}

struct SyncSignatures {
    git: String,
    code: String,
    schema: String,
    docs: String,
    okf: String,
}

fn compute_signatures(
    cfg: &CompiledConfig,
) -> Result<(SyncSignatures, Vec<code_intel::WorktreeEntry>), EngineError> {
    let refs = git_ingest::current_git_refs(&cfg.repo_root)?;
    let refs_text = refs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n");
    let git = code_intel::sha256_16hex(refs_text.as_bytes());

    let worktree_entries = code_intel::walk_worktree_entries(cfg).unwrap_or_default();
    let mut code_entries = Vec::new();
    for entry in &worktree_entries {
        if !code_intel::is_source_code_for_diff(cfg, &entry.rel_path) {
            continue;
        }
        code_entries.push(format!(
            "{}:{}:{}",
            entry.rel_path, entry.mtime_ns, entry.byte_size
        ));
    }
    code_entries.push(format!("parser_ver:{}", code_intel::PARSER_VER));
    let code = code_intel::sha256_16hex(code_entries.join("\n").as_bytes());
    let schema = schema_ingest::compute_migrations_signature(cfg);
    let docs = doc_ingest::compute_docs_signature_from_entries(cfg, &worktree_entries);
    let okf = okf::compute_bundle_signature(cfg);

    Ok((
        SyncSignatures {
            git,
            code,
            schema,
            docs,
            okf,
        },
        worktree_entries,
    ))
}

fn signatures_match(store: &Store, sigs: &SyncSignatures) -> Result<bool, StoreError> {
    if !store.is_initialized()? {
        return Ok(false);
    }
    Ok(
        store.get_meta("sig_git")?.as_deref() == Some(sigs.git.as_str())
            && store.get_meta("sig_code")?.as_deref() == Some(sigs.code.as_str())
            && store.get_meta("sig_schema")?.as_deref() == Some(sigs.schema.as_str())
            && store.get_meta("sig_docs")?.as_deref() == Some(sigs.docs.as_str())
            && store.get_meta("sig_okf")?.as_deref() == Some(sigs.okf.as_str()),
    )
}

fn persist_signatures(store: &Store, sigs: &SyncSignatures) -> Result<(), StoreError> {
    store.set_meta("sig_git", &sigs.git)?;
    store.set_meta("sig_code", &sigs.code)?;
    store.set_meta("sig_schema", &sigs.schema)?;
    store.set_meta("sig_docs", &sigs.docs)?;
    store.set_meta("sig_okf", &sigs.okf)?;
    Ok(())
}

/// Pre-query lightweight incremental sync hook.
/// Returns `Ok(true)` if an active writer held the lock past timeout (caller safely reads WAL snapshot).
pub fn ensure_index_fresh(cfg: &CompiledConfig) -> Result<bool, EngineError> {
    let idx_path = cfg.index_path();
    let (sigs, entries) = compute_signatures(cfg)?;

    if idx_path.is_file() {
        if let Ok(ro) = Store::open_ro(&idx_path) {
            if matches!(signatures_match(&ro, &sigs), Ok(true)) {
                return Ok(false);
            }
        }
    }

    match acquire_sync_lock(
        &cfg.lock_path(),
        Duration::from_millis(DEFAULT_LOCK_WAIT_MS),
    )? {
        LockOutcome::SyncInProgress => Ok(true),
        LockOutcome::Acquired(_guard) => {
            let started = Instant::now();
            let store = Store::open_rw(&idx_path)?;
            if signatures_match(&store, &sigs)? {
                return Ok(false);
            }

            let git_dirty = store.get_meta("sig_git")?.as_deref() != Some(sigs.git.as_str());
            let code_dirty = store.get_meta("sig_code")?.as_deref() != Some(sigs.code.as_str());
            let schema_dirty =
                store.get_meta("sig_schema")?.as_deref() != Some(sigs.schema.as_str());
            let docs_dirty = store.get_meta("sig_docs")?.as_deref() != Some(sigs.docs.as_str());
            let okf_dirty = store.get_meta("sig_okf")?.as_deref() != Some(sigs.okf.as_str());
            let pmi_missing = store.get_meta("pmi_built")?.is_none();

            let mut git_touched_tickets = 0usize;
            if git_dirty {
                git_touched_tickets = git_ingest::sync_git_history(cfg, &store)?.touched_tickets;
            }
            if code_dirty {
                code_intel::sync_worktree_code_entries(cfg, &store, &entries)?;
            }
            if git_dirty || code_dirty || schema_dirty {
                let allow_live = schema_dirty || store.get_meta("db_status")?.is_none();
                schema_ingest::sync_schemas(cfg, &store, allow_live)?;
            }
            if docs_dirty {
                doc_ingest::sync_docs(cfg, &store)?;
            }
            if okf_dirty {
                okf::sync_okf(cfg, &store)?;
            }
            if git_touched_tickets > 0 || schema_dirty || pmi_missing {
                cooccur::rebuild_pmi(cfg, &store)?;
                store.set_meta("pmi_built", "1")?;
            }

            persist_signatures(&store, &sigs)?;
            let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            store.touch_sync_timestamp(elapsed_ms)?;
            Ok(false)
        }
    }
}

pub(crate) fn sync_incremental_locked(
    cfg: &CompiledConfig,
    store: &Store,
) -> Result<(), EngineError> {
    let started = Instant::now();
    let (sigs, entries) = compute_signatures(cfg)?;
    let git_stats = git_ingest::sync_git_history(cfg, store)?;
    let _worktree_files_indexed = code_intel::sync_worktree_code_entries(cfg, store, &entries)?;
    let _schema_stats = schema_ingest::sync_schemas(cfg, store, true)?;

    let docs_dirty = store.get_meta("sig_docs")?.as_deref() != Some(sigs.docs.as_str());
    if docs_dirty {
        doc_ingest::sync_docs(cfg, store)?;
    }
    let okf_dirty = store.get_meta("sig_okf")?.as_deref() != Some(sigs.okf.as_str());
    if okf_dirty {
        okf::sync_okf(cfg, store)?;
    }

    let pmi_missing = store.get_meta("pmi_built")?.is_none();
    let schema_dirty = store.get_meta("sig_schema")?.as_deref() != Some(sigs.schema.as_str());
    if git_stats.touched_tickets > 0 || schema_dirty || pmi_missing {
        cooccur::rebuild_pmi(cfg, store)?;
        store.set_meta("pmi_built", "1")?;
    }

    persist_signatures(store, &sigs)?;
    let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    store.touch_sync_timestamp(elapsed_ms)?;
    Ok(())
}

pub fn sync_incremental(start_dir: &Path) -> Result<SyncReportDto, EngineError> {
    let cfg = CompiledConfig::load_from_dir(start_dir)?;
    let idx_path = cfg.index_path();
    let project_name = cfg.project_name();

    match acquire_sync_lock(
        &cfg.lock_path(),
        Duration::from_millis(DEFAULT_LOCK_WAIT_MS),
    )? {
        LockOutcome::SyncInProgress => Ok(snapshot_sync_report(&cfg, "incremental")),
        LockOutcome::Acquired(_guard) => {
            let started = Instant::now();
            let (sigs, entries) = compute_signatures(&cfg)?;
            let store = Store::open_rw(&idx_path)?;

            let git_stats = git_ingest::sync_git_history(&cfg, &store)?;
            let code_dirty = store.get_meta("sig_code")?.as_deref() != Some(sigs.code.as_str());
            let worktree_files_indexed =
                code_intel::sync_worktree_code_entries(&cfg, &store, &entries)?;
            let schema_stats = schema_ingest::sync_schemas(&cfg, &store, true)?;

            let docs_dirty = store.get_meta("sig_docs")?.as_deref() != Some(sigs.docs.as_str());
            if docs_dirty {
                doc_ingest::sync_docs(&cfg, &store)?;
            }
            let okf_dirty = store.get_meta("sig_okf")?.as_deref() != Some(sigs.okf.as_str());
            if okf_dirty {
                okf::sync_okf(&cfg, &store)?;
            }

            let pmi_missing = store.get_meta("pmi_built")?.is_none();
            let schema_dirty =
                store.get_meta("sig_schema")?.as_deref() != Some(sigs.schema.as_str());
            if git_stats.touched_tickets > 0 || schema_dirty || pmi_missing {
                cooccur::rebuild_pmi(&cfg, &store)?;
                store.set_meta("pmi_built", "1")?;
            }

            persist_signatures(&store, &sigs)?;
            let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            store.touch_sync_timestamp(elapsed_ms)?;
            let final_stats = store.stats()?;

            Ok(SyncReportDto {
                project_name,
                mode: "incremental".to_string(),
                skipped: git_stats.skipped
                    && !code_dirty
                    && !docs_dirty
                    && !schema_dirty
                    && !okf_dirty,
                sync_in_progress: false,
                elapsed_ms,
                git_new_commits: git_stats.new_commits,
                git_unreachable_marked: git_stats.unreachable_marked,
                worktree_files_indexed,
                db_status: schema_stats.db_status,
                db_tables: final_stats.db_tables,
                ddl_events: final_stats.ddl_events,
                doc_sections: final_stats.doc_sections,
                pmi_pairs: final_stats.pmi_pairs,
                warnings: schema_stats.warnings,
            })
        }
    }
}

pub fn sync_full(start_dir: &Path) -> Result<SyncReportDto, EngineError> {
    let cfg = CompiledConfig::load_from_dir(start_dir)?;
    let idx_path = cfg.index_path();
    let project_name = cfg.project_name();

    match acquire_sync_lock(
        &cfg.lock_path(),
        Duration::from_millis(DEFAULT_LOCK_WAIT_MS),
    )? {
        LockOutcome::SyncInProgress => Ok(snapshot_sync_report(&cfg, "full")),
        LockOutcome::Acquired(_guard) => {
            let started = Instant::now();

            // Discard existing SQLite index and WAL/SHM sidecars cleanly under exclusive flock.
            for sidecar in [
                idx_path.clone(),
                Path::new(&format!("{}-wal", idx_path.display())).to_path_buf(),
                Path::new(&format!("{}-shm", idx_path.display())).to_path_buf(),
            ] {
                if sidecar.exists() {
                    fs::remove_file(&sidecar).map_err(|source| StoreError::Io {
                        path: sidecar.display().to_string(),
                        source,
                    })?;
                }
            }

            let (sigs, entries) = compute_signatures(&cfg)?;
            let store = Store::open_rw(&idx_path)?;

            let git_stats = git_ingest::sync_git_history(&cfg, &store)?;
            let worktree_files_indexed =
                code_intel::sync_worktree_code_entries(&cfg, &store, &entries)?;
            let schema_stats = schema_ingest::sync_schemas(&cfg, &store, true)?;
            doc_ingest::sync_docs(&cfg, &store)?;
            okf::sync_okf(&cfg, &store)?;
            cooccur::rebuild_pmi(&cfg, &store)?;
            store.set_meta("pmi_built", "1")?;

            persist_signatures(&store, &sigs)?;
            let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            store.touch_sync_timestamp(elapsed_ms)?;
            let final_stats = store.stats()?;

            Ok(SyncReportDto {
                project_name,
                mode: "full".to_string(),
                skipped: false,
                sync_in_progress: false,
                elapsed_ms,
                git_new_commits: git_stats.new_commits,
                git_unreachable_marked: git_stats.unreachable_marked,
                worktree_files_indexed,
                db_status: schema_stats.db_status,
                db_tables: final_stats.db_tables,
                ddl_events: final_stats.ddl_events,
                doc_sections: final_stats.doc_sections,
                pmi_pairs: final_stats.pmi_pairs,
                warnings: schema_stats.warnings,
            })
        }
    }
}

fn snapshot_sync_report(cfg: &CompiledConfig, mode: &str) -> SyncReportDto {
    let idx_path = cfg.index_path();
    let stats = if idx_path.is_file() {
        Store::open_ro(&idx_path)
            .ok()
            .and_then(|ro| {
                if ro.is_initialized().ok()? {
                    ro.stats().ok()
                } else {
                    None
                }
            })
            .unwrap_or_else(|| StoreStats {
                db_status: "sync_in_progress_uninitialized".to_string(),
                ..StoreStats::default()
            })
    } else {
        StoreStats {
            db_status: "sync_in_progress_uninitialized".to_string(),
            ..StoreStats::default()
        }
    };

    SyncReportDto {
        project_name: cfg.project_name(),
        mode: mode.to_string(),
        skipped: true,
        sync_in_progress: true,
        elapsed_ms: 0,
        git_new_commits: 0,
        git_unreachable_marked: 0,
        worktree_files_indexed: 0,
        db_status: stats.db_status,
        db_tables: stats.db_tables,
        ddl_events: stats.ddl_events,
        doc_sections: stats.doc_sections,
        pmi_pairs: stats.pmi_pairs,
        warnings: vec!["another sync process holds the write lock; using WAL snapshot".to_string()],
    }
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
    let disk_concepts = okf::count_bundle_concepts(&cfg);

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
    let disk_concepts = okf::count_bundle_concepts(&cfg);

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
        db_tables: stats.db_tables,
        ddl_events: stats.ddl_events,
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

pub(crate) fn open_ro_for_query(cfg: &CompiledConfig) -> Result<(Store, bool), EngineError> {
    let sync_in_progress = ensure_index_fresh(cfg)?;
    let idx_path = cfg.index_path();
    if idx_path.is_file() {
        let store = Store::open_ro(&idx_path)?;
        if store.is_initialized()? {
            return Ok((store, sync_in_progress));
        }
    }
    Ok((Store::open_in_memory()?, sync_in_progress))
}

fn open_ro_for_kb(cfg: &CompiledConfig) -> Result<Store, EngineError> {
    let (store, _) = open_ro_for_query(cfg)?;
    Ok(store)
}

pub(crate) fn classify_role(cfg: &CompiledConfig, file_path: &str) -> Option<String> {
    cfg.classify_code_role(file_path)
        .or_else(|| cfg.classify_code_role(&cfg.strip_display_prefix(file_path)))
        .map(ToString::to_string)
}

pub(crate) fn load_doc_sections_at_ref(
    cfg: &CompiledConfig,
    store: &Store,
    rev: &str,
) -> Result<Vec<crate::doc_ingest::ParsedDocSection>, EngineError> {
    if cfg.docs.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for rel in code_intel::list_files_at_ref(cfg, Some(rev))? {
        if cfg.is_excluded(&rel) {
            continue;
        }
        let Some(doc_cfg) = cfg.docs.iter().find(|d| d.glob.is_match(&rel)) else {
            continue;
        };
        let Ok(Some(text)) = code_intel::read_file_text_at_ref(cfg, store, &rel, Some(rev)) else {
            continue;
        };
        if code_intel::is_probably_binary(text.as_bytes()) {
            continue;
        }
        let low = rel.to_ascii_lowercase();
        let mut secs = if low.ends_with(".html") || low.ends_with(".htm") {
            crate::doc_ingest::section_html(doc_cfg, &rel, &text)
        } else {
            crate::doc_ingest::section_markdown(doc_cfg, &rel, &text)
        };
        out.append(&mut secs);
    }
    Ok(out)
}

fn sync_okf_after_mutation(cfg: &CompiledConfig, store: &Store) -> Result<(), EngineError> {
    okf::sync_okf(cfg, store)?;
    let okf_sig = okf::compute_bundle_signature(cfg);
    store.set_meta("sig_okf", &okf_sig)?;
    Ok(())
}

fn to_check_dto(report: okf::CheckReport) -> KbCheckReportDto {
    KbCheckReportDto {
        checked_files: report.checked_files,
        clean_files: report.clean_files,
        issues: report
            .issues
            .into_iter()
            .map(|i| KbIssueDto {
                concept_id: i.concept_id,
                file_path: i.file_path,
                layer: i.layer,
                code: i.code,
                message: i.message,
            })
            .collect(),
    }
}

fn to_action_dto(out: okf::MutationOutcome) -> KbActionReportDto {
    KbActionReportDto {
        action: out.action,
        concept_ids: out.concept_ids,
        summary: out.summary,
        discovered_count: out.discovered_count,
        refreshed_count: out.refreshed_count,
    }
}

pub fn kb_check(
    start_dir: &Path,
    targets: &[String],
    git_ref: Option<&str>,
    quiet_ok: bool,
) -> Result<String, EngineError> {
    let cfg = CompiledConfig::load_from_dir(start_dir)?;
    let store = open_ro_for_kb(&cfg)?;
    let report = okf::check_bundle(&cfg, &store, targets, git_ref)?;
    let dto = to_check_dto(report);
    let rendered = render_kb_check(&dto, quiet_ok);
    if dto.issues.is_empty() {
        Ok(rendered)
    } else {
        Err(EngineError::CheckFailed(rendered))
    }
}

pub use crate::okf::WriteRequest as KbWriteRequest;

pub fn kb_write(start_dir: &Path, req: KbWriteRequest) -> Result<String, EngineError> {
    let cfg = CompiledConfig::load_from_dir(start_dir)?;
    let _ = ensure_index_fresh(&cfg)?;
    let outcome = match acquire_sync_lock(
        &cfg.lock_path(),
        Duration::from_millis(DEFAULT_LOCK_WAIT_MS),
    )? {
        LockOutcome::Acquired(_guard) => {
            let store = Store::open_rw(&cfg.index_path())?;
            let out = okf::write_concept(&cfg, &store, req)?;
            sync_okf_after_mutation(&cfg, &store)?;
            out
        }
        LockOutcome::SyncInProgress => {
            let store = open_ro_for_kb(&cfg)?;
            okf::write_concept(&cfg, &store, req)?
        }
    };
    Ok(render_kb_action(&to_action_dto(outcome)))
}

pub fn kb_anchor(
    start_dir: &Path,
    targets: &[String],
    discover: bool,
    refresh_hashes: bool,
) -> Result<String, EngineError> {
    let cfg = CompiledConfig::load_from_dir(start_dir)?;
    let _ = ensure_index_fresh(&cfg)?;
    let outcome = match acquire_sync_lock(
        &cfg.lock_path(),
        Duration::from_millis(DEFAULT_LOCK_WAIT_MS),
    )? {
        LockOutcome::Acquired(_guard) => {
            let store = Store::open_rw(&cfg.index_path())?;
            let out = okf::anchor_concepts(&cfg, &store, targets, discover, refresh_hashes)?;
            sync_okf_after_mutation(&cfg, &store)?;
            out
        }
        LockOutcome::SyncInProgress => {
            let store = open_ro_for_kb(&cfg)?;
            okf::anchor_concepts(&cfg, &store, targets, discover, refresh_hashes)?
        }
    };
    Ok(render_kb_action(&to_action_dto(outcome)))
}

pub fn kb_alias(
    start_dir: &Path,
    concept_id: &str,
    terms: &[String],
    remove: bool,
) -> Result<String, EngineError> {
    let cfg = CompiledConfig::load_from_dir(start_dir)?;
    let _ = ensure_index_fresh(&cfg)?;
    let outcome = match acquire_sync_lock(
        &cfg.lock_path(),
        Duration::from_millis(DEFAULT_LOCK_WAIT_MS),
    )? {
        LockOutcome::Acquired(_guard) => {
            let store = Store::open_rw(&cfg.index_path())?;
            let out = okf::update_aliases(&cfg, concept_id, terms, remove)?;
            sync_okf_after_mutation(&cfg, &store)?;
            out
        }
        LockOutcome::SyncInProgress => okf::update_aliases(&cfg, concept_id, terms, remove)?,
    };
    Ok(render_kb_action(&to_action_dto(outcome)))
}

pub fn kb_verify(start_dir: &Path, concept_id: &str, by: &str) -> Result<String, EngineError> {
    let cfg = CompiledConfig::load_from_dir(start_dir)?;
    let _ = ensure_index_fresh(&cfg)?;
    let outcome = match acquire_sync_lock(
        &cfg.lock_path(),
        Duration::from_millis(DEFAULT_LOCK_WAIT_MS),
    )? {
        LockOutcome::Acquired(_guard) => {
            let store = Store::open_rw(&cfg.index_path())?;
            let out = okf::verify_concept(&cfg, &store, concept_id, by)?;
            sync_okf_after_mutation(&cfg, &store)?;
            out
        }
        LockOutcome::SyncInProgress => {
            let store = open_ro_for_kb(&cfg)?;
            okf::verify_concept(&cfg, &store, concept_id, by)?
        }
    };
    Ok(render_kb_action(&to_action_dto(outcome)))
}

pub fn kb_deprecate(
    start_dir: &Path,
    concept_id: &str,
    superseded_by: Option<&str>,
) -> Result<String, EngineError> {
    let cfg = CompiledConfig::load_from_dir(start_dir)?;
    let _ = ensure_index_fresh(&cfg)?;
    let outcome = match acquire_sync_lock(
        &cfg.lock_path(),
        Duration::from_millis(DEFAULT_LOCK_WAIT_MS),
    )? {
        LockOutcome::Acquired(_guard) => {
            let store = Store::open_rw(&cfg.index_path())?;
            let out = okf::deprecate_concept(&cfg, concept_id, superseded_by)?;
            sync_okf_after_mutation(&cfg, &store)?;
            out
        }
        LockOutcome::SyncInProgress => okf::deprecate_concept(&cfg, concept_id, superseded_by)?,
    };
    Ok(render_kb_action(&to_action_dto(outcome)))
}

pub fn kb_pack(start_dir: &Path, out_archive: &Path) -> Result<String, EngineError> {
    let cfg = CompiledConfig::load_from_dir(start_dir)?;
    let outcome = okf::pack_bundle(&cfg, out_archive)?;
    Ok(render_kb_action(&to_action_dto(outcome)))
}

pub fn kb_import(start_dir: &Path, src: &Path, check: bool) -> Result<String, EngineError> {
    let cfg = CompiledConfig::load_from_dir(start_dir)?;
    let _ = ensure_index_fresh(&cfg)?;
    let outcome = match acquire_sync_lock(
        &cfg.lock_path(),
        Duration::from_millis(DEFAULT_LOCK_WAIT_MS),
    )? {
        LockOutcome::Acquired(_guard) => {
            let store = Store::open_rw(&cfg.index_path())?;
            let out = okf::import_bundle(&cfg, src)?;
            sync_okf_after_mutation(&cfg, &store)?;
            out
        }
        LockOutcome::SyncInProgress => okf::import_bundle(&cfg, src)?,
    };

    let action_line = render_kb_action(&to_action_dto(outcome.clone()));
    if !check {
        return Ok(action_line);
    }

    if outcome.concept_ids.is_empty() {
        return Ok(format!(
            "{action_line}\nOKF check OK: 0/0 imported concepts to check"
        ));
    }

    let ro_store = open_ro_for_kb(&cfg)?;
    let report = okf::check_bundle(&cfg, &ro_store, &outcome.concept_ids, None)?;
    let dto = to_check_dto(report);
    let check_text = render_kb_check(&dto, false);
    let combined = format!("{action_line}\n{check_text}");
    if dto.issues.is_empty() {
        Ok(combined)
    } else {
        Err(EngineError::CheckFailed(combined))
    }
}
