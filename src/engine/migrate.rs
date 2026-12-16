use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use chrono::NaiveDate;
use walkdir::WalkDir;

use crate::code_intel::sha256_16hex;
use crate::config::{normalize_rel_path, sanitize_repo_rel_path, CompiledConfig};
use crate::format::MigrateLegacyReportDto;
use crate::okf::{
    self, inspect_frontmatter_header, write_migrated_concept, MigrateWriteOutcome,
    MigratedConceptRequest,
};
use crate::store::{acquire_sync_lock, LockOutcome, Store, DEFAULT_LOCK_WAIT_MS};

use super::{sync_incremental_locked, sync_okf_after_mutation, EngineError};

#[derive(Debug, Clone)]
struct GlossaryEntry {
    canonical: String,
    aliases: Vec<String>,
    description: Option<String>,
    sources: Vec<String>,
}

#[derive(Debug, Clone)]
struct LegacyFeatureNote {
    rel_source: String,
    stem: String,
    title: String,
    verified_at_rfc: Option<String>,
    search_terms: Vec<String>,
    ref_branch: Option<String>,
    body: String,
}

#[derive(Debug, Clone)]
struct CandidateFile {
    abs_path: PathBuf,
    display_rel: String,
}

pub fn sync_migrate_legacy(
    start_dir: &Path,
    from_dir: Option<&Path>,
) -> Result<MigrateLegacyReportDto, EngineError> {
    let cfg = CompiledConfig::load_from_dir(start_dir)?;
    let repo_root = cfg
        .repo_root
        .canonicalize()
        .unwrap_or_else(|_| cfg.repo_root.clone());
    let bundle_rel = normalize_rel_path(&cfg.raw.project.okf_bundle);

    let mut warnings = Vec::new();
    let mut skipped_files = Vec::new();

    let explicit_from = match from_dir {
        Some(dir) => Some(validate_explicit_from_dir(
            start_dir,
            &cfg.repo_root,
            &repo_root,
            dir,
        )?),
        None => None,
    };

    let mut synonym_files: Vec<CandidateFile> = Vec::new();
    let mut glossary_files: Vec<CandidateFile> = Vec::new();
    let mut note_files: Vec<CandidateFile> = Vec::new();
    let mut seen_abs: HashSet<PathBuf> = HashSet::new();

    // 1. Explicitly configured paths in `[legacy]`
    for raw in &cfg.raw.legacy.synonyms_paths {
        if let Some(cf) = resolve_repo_legacy_file(
            &cfg,
            &repo_root,
            &bundle_rel,
            raw,
            &mut warnings,
            &mut skipped_files,
        ) {
            if seen_abs.insert(cf.abs_path.clone()) {
                synonym_files.push(cf);
            }
        }
    }
    for raw in &cfg.raw.legacy.glossary_paths {
        if let Some(cf) = resolve_repo_legacy_file(
            &cfg,
            &repo_root,
            &bundle_rel,
            raw,
            &mut warnings,
            &mut skipped_files,
        ) {
            if seen_abs.insert(cf.abs_path.clone()) {
                glossary_files.push(cf);
            }
        }
    }

    // 2. Auto-discovery under `--from <dir>` or conventional legacy directories
    // Run glossary & synonym discovery BEFORE `[legacy].notes_globs` so globs like
    // `docs/legacy/*.md` never hijack glossary Markdown tables as feature notes.
    let mut deferred_legacy_dir_notes: Vec<CandidateFile> = Vec::new();
    if let Some(ref custom_root) = explicit_from {
        let all = walk_custom_tree(
            &cfg,
            &repo_root,
            custom_root,
            &bundle_rel,
            6,
            &mut warnings,
            &mut skipped_files,
        );
        for cf in all {
            if seen_abs.contains(&cf.abs_path) {
                continue;
            }
            if is_synonym_filename(&cf.abs_path) {
                seen_abs.insert(cf.abs_path.clone());
                synonym_files.push(cf);
            } else if is_glossary_filename(&cf.abs_path) {
                seen_abs.insert(cf.abs_path.clone());
                glossary_files.push(cf);
            } else if is_markdown_path(&cf.abs_path) {
                seen_abs.insert(cf.abs_path.clone());
                note_files.push(cf);
            }
        }
    } else {
        for shallow_dir in ["", "docs"] {
            let dir_path = if shallow_dir.is_empty() {
                repo_root.clone()
            } else {
                repo_root.join(shallow_dir)
            };
            if dir_path.is_dir() && !has_symlink_escape(&repo_root, &dir_path) {
                for cf in walk_repo_tree(
                    &cfg,
                    &repo_root,
                    &dir_path,
                    &bundle_rel,
                    1,
                    &mut warnings,
                    &mut skipped_files,
                ) {
                    if seen_abs.contains(&cf.abs_path) {
                        continue;
                    }
                    if is_synonym_filename(&cf.abs_path) {
                        seen_abs.insert(cf.abs_path.clone());
                        synonym_files.push(cf);
                    } else if is_glossary_filename(&cf.abs_path) {
                        seen_abs.insert(cf.abs_path.clone());
                        glossary_files.push(cf);
                    }
                }
            }
        }
        for legacy_dir in [
            ".kcli-legacy",
            "legacy",
            "docs/legacy",
            "docs/notes",
            "notes",
            "docs/features",
        ] {
            let dir_path = repo_root.join(legacy_dir);
            if dir_path.is_dir() && !has_symlink_escape(&repo_root, &dir_path) {
                for cf in walk_repo_tree(
                    &cfg,
                    &repo_root,
                    &dir_path,
                    &bundle_rel,
                    4,
                    &mut warnings,
                    &mut skipped_files,
                ) {
                    if seen_abs.contains(&cf.abs_path) {
                        continue;
                    }
                    if is_synonym_filename(&cf.abs_path) {
                        seen_abs.insert(cf.abs_path.clone());
                        synonym_files.push(cf);
                    } else if is_glossary_filename(&cf.abs_path) {
                        seen_abs.insert(cf.abs_path.clone());
                        glossary_files.push(cf);
                    } else if is_markdown_path(&cf.abs_path) {
                        deferred_legacy_dir_notes.push(cf);
                    }
                }
            }
        }
    }

    if let Some(ref notes_set) = cfg.legacy_notes_set {
        let matched = walk_repo_tree(
            &cfg,
            &repo_root,
            &repo_root,
            &bundle_rel,
            8,
            &mut warnings,
            &mut skipped_files,
        );
        for cf in matched {
            if is_synonym_filename(&cf.abs_path) || is_glossary_filename(&cf.abs_path) {
                continue;
            }
            if notes_set.is_match(&cf.display_rel) && seen_abs.insert(cf.abs_path.clone()) {
                note_files.push(cf);
            }
        }
    }
    for cf in deferred_legacy_dir_notes {
        if seen_abs.insert(cf.abs_path.clone()) {
            note_files.push(cf);
        }
    }

    synonym_files.sort_by(|a, b| a.display_rel.cmp(&b.display_rel));
    glossary_files.sort_by(|a, b| a.display_rel.cmp(&b.display_rel));
    note_files.sort_by(|a, b| a.display_rel.cmp(&b.display_rel));

    // 3. Parse glossary tables + synonym groups (strictly read-only against legacy inputs)
    let mut entries: Vec<GlossaryEntry> = Vec::new();
    for gf in &glossary_files {
        let Ok(raw) = fs::read_to_string(&gf.abs_path) else {
            warnings.push(format!("failed to read glossary `{}`", gf.display_rel));
            continue;
        };
        if let Some(hdr) = inspect_frontmatter_header(&raw) {
            if hdr.concept_type.is_some() && hdr.migrated_from.is_none() {
                skipped_files.push(gf.display_rel.clone());
                continue;
            }
        }
        let parsed = parse_glossary_markdown(&raw, &gf.display_rel);
        if parsed.is_empty() {
            warnings.push(format!(
                "no glossary Markdown table rows found in `{}`",
                gf.display_rel
            ));
        }
        for row in parsed {
            merge_glossary_entry(&mut entries, row);
        }
    }

    for sf in &synonym_files {
        let Ok(raw) = fs::read_to_string(&sf.abs_path) else {
            warnings.push(format!("failed to read synonyms `{}`", sf.display_rel));
            continue;
        };
        match parse_synonym_file(&sf.abs_path, &raw) {
            Ok(groups) => {
                for (canon, aliases) in groups {
                    let mut all_aliases = Vec::new();
                    push_unique_term(&mut all_aliases, &canon);
                    for a in aliases {
                        push_unique_term(&mut all_aliases, &a);
                    }
                    merge_glossary_entry(
                        &mut entries,
                        GlossaryEntry {
                            canonical: canon,
                            aliases: all_aliases,
                            description: None,
                            sources: vec![sf.display_rel.clone()],
                        },
                    );
                }
            }
            Err(msg) => warnings.push(format!("synonym parse `{}`: {msg}", sf.display_rel)),
        }
    }

    // 4. Parse legacy feature notes (requiring explicit 3-line header unless matched by legacy.notes_globs)
    let mut feature_notes: Vec<LegacyFeatureNote> = Vec::new();
    for nf in &note_files {
        let Ok(raw) = fs::read_to_string(&nf.abs_path) else {
            warnings.push(format!("failed to read note `{}`", nf.display_rel));
            continue;
        };
        if let Some(hdr) = inspect_frontmatter_header(&raw) {
            if hdr.concept_type.is_some() {
                skipped_files.push(nf.display_rel.clone());
                continue;
            }
        }
        let explicitly_selected = cfg
            .legacy_notes_set
            .as_ref()
            .is_some_and(|gs| gs.is_match(&nf.display_rel));
        let stem = nf
            .abs_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("feature-note")
            .to_string();
        match parse_legacy_feature_note(&raw, &nf.display_rel, &stem, explicitly_selected) {
            Some(note) => feature_notes.push(note),
            None => skipped_files.push(nf.display_rel.clone()),
        }
    }

    // 5. Acquire exclusive flock, ensure SQLite index is synced, write OKF concepts & anchor sources
    match acquire_sync_lock(
        &cfg.lock_path(),
        Duration::from_millis(DEFAULT_LOCK_WAIT_MS),
    )? {
        LockOutcome::SyncInProgress => Err(EngineError::Runtime(
            "another kcli sync holds the index lock; retry --migrate-legacy once sync finishes"
                .to_string(),
        )),
        LockOutcome::Acquired(_guard) => {
            let store = Store::open_rw(&cfg.index_path())?;
            sync_incremental_locked(&cfg, &store)?;

            let mut glossary_created = 0usize;
            let mut glossary_updated = 0usize;
            let mut features_created = 0usize;
            let mut features_updated = 0usize;
            let mut concept_ids = Vec::new();

            let bundle_dir = cfg.okf_bundle_dir();
            let existing_glossary = scan_existing_migrated_concepts(&bundle_dir.join("glossary"));
            let mut used_glossary_slugs = existing_glossary.migrated_slugs;
            let mut written_glossary_slugs: HashSet<String> = HashSet::new();

            let existing_features = scan_existing_migrated_concepts(&bundle_dir.join("features"));
            let mut used_feature_slugs = existing_features.migrated_slugs;
            let mut written_feature_slugs: HashSet<String> = HashSet::new();

            for entry in entries {
                let canon_key = entry.canonical.trim().to_ascii_lowercase();
                let slug = if let Some(existing_slug) = existing_glossary
                    .by_title_lower
                    .get(&canon_key)
                    .filter(|s| !written_glossary_slugs.contains(*s))
                {
                    let s = existing_slug.clone();
                    used_glossary_slugs.insert(s.clone());
                    written_glossary_slugs.insert(s.clone());
                    s
                } else {
                    let base = choose_glossary_base_slug(&entry);
                    allocate_non_clobbering_slug(
                        &base,
                        &mut used_glossary_slugs,
                        &mut written_glossary_slugs,
                        &existing_glossary.all_existing_slugs,
                    )
                };
                let cid = format!("glossary/{slug}");
                let desc = entry.description.clone().unwrap_or_else(|| {
                    format!("Domain term and synonyms for `{}`.", entry.canonical)
                });
                let mut body = format!("# {}\n\n", entry.canonical);
                if let Some(ref d) = entry.description {
                    body.push_str(d);
                    body.push_str("\n\n");
                }
                if !entry.aliases.is_empty() {
                    body.push_str(&format!("- **Aliases**: {}\n", entry.aliases.join(", ")));
                }
                body.push_str(&format!(
                    "- **Migrated from**: {}\n",
                    entry.sources.join(", ")
                ));

                let mut aliases = Vec::new();
                push_unique_term(&mut aliases, &entry.canonical);
                for a in &entry.aliases {
                    push_unique_term(&mut aliases, a);
                }

                match write_migrated_concept(
                    &cfg,
                    MigratedConceptRequest {
                        concept_id: cid.clone(),
                        concept_type: "Domain Term".to_string(),
                        title: entry.canonical.clone(),
                        desc: Some(desc),
                        tags: Vec::new(),
                        aliases,
                        verified_at_rfc: None,
                        legacy_branch: None,
                        migrated_from: entry.sources.join(", "),
                        body,
                    },
                ) {
                    Ok(MigrateWriteOutcome::Created) => {
                        glossary_created += 1;
                        concept_ids.push(cid);
                    }
                    Ok(MigrateWriteOutcome::Updated) => {
                        glossary_updated += 1;
                        concept_ids.push(cid);
                    }
                    Ok(MigrateWriteOutcome::SkippedExistingNative) => {
                        skipped_files.push(cid);
                    }
                    Err(e) => {
                        warnings.push(format!("glossary `{cid}` skipped: {e}"));
                    }
                }
            }

            let mut feature_targets: Vec<(String, Option<String>)> = Vec::new();
            for note in feature_notes {
                let slug = if let Some(existing_slug) = existing_features
                    .by_migrated_from
                    .get(note.rel_source.trim())
                    .filter(|s| !written_feature_slugs.contains(*s))
                {
                    let s = existing_slug.clone();
                    used_feature_slugs.insert(s.clone());
                    written_feature_slugs.insert(s.clone());
                    s
                } else {
                    let base = choose_feature_base_slug(&note.stem, &note.title);
                    allocate_non_clobbering_slug(
                        &base,
                        &mut used_feature_slugs,
                        &mut written_feature_slugs,
                        &existing_features.all_existing_slugs,
                    )
                };
                let cid = format!("features/{slug}");
                let mut aliases = Vec::new();
                for t in &note.search_terms {
                    push_unique_term(&mut aliases, t);
                }

                let baseline_ref = note.verified_at_rfc.as_deref().and_then(|v_rfc| {
                    resolve_legacy_baseline_commit(&cfg, &store, note.ref_branch.as_deref(), v_rfc)
                });

                match write_migrated_concept(
                    &cfg,
                    MigratedConceptRequest {
                        concept_id: cid.clone(),
                        concept_type: "Feature".to_string(),
                        title: note.title.clone(),
                        desc: None,
                        tags: note.search_terms.clone(),
                        aliases,
                        verified_at_rfc: note.verified_at_rfc.clone(),
                        legacy_branch: note.ref_branch.clone(),
                        migrated_from: note.rel_source.clone(),
                        body: note.body.clone(),
                    },
                ) {
                    Ok(MigrateWriteOutcome::Created) => {
                        features_created += 1;
                        concept_ids.push(cid.clone());
                        feature_targets.push((cid, baseline_ref));
                    }
                    Ok(MigrateWriteOutcome::Updated) => {
                        features_updated += 1;
                        concept_ids.push(cid.clone());
                        feature_targets.push((cid, baseline_ref));
                    }
                    Ok(MigrateWriteOutcome::SkippedExistingNative) => {
                        skipped_files.push(cid);
                    }
                    Err(e) => {
                        warnings.push(format!("feature `{cid}` skipped: {e}"));
                    }
                }
            }

            let sources_discovered = if !feature_targets.is_empty() {
                okf::anchor_migrated_concepts(&cfg, &store, &feature_targets)?.discovered_count
            } else {
                0
            };

            let _ = okf::sync_index_md(&cfg)?;
            let _ = okf::append_log_md(
                &cfg,
                "sync --migrate-legacy",
                &format!(
                    "glossary:+{glossary_created}/~{glossary_updated}, features:+{features_created}/~{features_updated}, sources:{sources_discovered}"
                ),
            )?;
            sync_okf_after_mutation(&cfg, &store)?;

            Ok(MigrateLegacyReportDto {
                okf_bundle: bundle_rel,
                glossary_created,
                glossary_updated,
                features_created,
                features_updated,
                sources_discovered,
                concept_ids,
                skipped_files,
                warnings,
            })
        }
    }
}

fn resolve_legacy_baseline_commit(
    cfg: &CompiledConfig,
    store: &Store,
    ref_branch: Option<&str>,
    verified_at_rfc: &str,
) -> Option<String> {
    let cutoff = if let Some(date_prefix) = verified_at_rfc.strip_suffix("T00:00:00Z") {
        format!("{date_prefix}T23:59:59Z")
    } else {
        verified_at_rfc.to_string()
    };

    let target_rev = ref_branch
        .map(str::trim)
        .filter(|b| !b.is_empty() && crate::code_intel::validate_git_rev(b).is_ok())
        .unwrap_or("HEAD");

    let before_arg = format!("--before={cutoff}");
    if let Ok(out) = std::process::Command::new("git")
        .arg("-C")
        .arg(&cfg.repo_root)
        .args(["rev-list", "-n", "1", &before_arg, target_rev, "--"])
        .output()
    {
        if out.status.success() {
            let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !sha.is_empty() {
                return Some(sha);
            }
        }
    }

    store
        .conn()
        .query_row(
            "SELECT commit_sha
             FROM commits
             WHERE is_reachable = 1 AND author_date <= ?1
             ORDER BY author_date DESC, commit_sha ASC
             LIMIT 1",
            [&cutoff],
            |r| r.get::<_, String>(0),
        )
        .ok()
}

fn validate_explicit_from_dir(
    start_dir: &Path,
    raw_repo_root: &Path,
    canon_repo_root: &Path,
    dir: &Path,
) -> Result<PathBuf, EngineError> {
    if dir.as_os_str().is_empty() {
        return Err(EngineError::Runtime(
            "`--from` directory cannot be empty".to_string(),
        ));
    }
    let canon_start = start_dir.canonicalize().or_else(|_| {
        std::env::current_dir()
            .map(|cwd| cwd.join(start_dir))
            .map_err(|e| EngineError::Runtime(format!("invalid working directory: {e}")))
    })?;

    let abs_raw = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        canon_start.join(dir)
    };

    let mut clean_abs = PathBuf::new();
    for comp in abs_raw.components() {
        match comp {
            Component::Prefix(pfx) => clean_abs.push(pfx.as_os_str()),
            Component::RootDir => clean_abs.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::Normal(seg) => clean_abs.push(seg),
            Component::ParentDir => {
                if !clean_abs.pop() {
                    return Err(EngineError::Runtime(format!(
                        "invalid `--from` directory `{}`",
                        dir.display()
                    )));
                }
            }
        }
    }

    if clean_abs.as_os_str().is_empty() {
        return Err(EngineError::Runtime(format!(
            "invalid `--from` directory `{}`",
            dir.display()
        )));
    }
    if let Ok(meta) = fs::symlink_metadata(&clean_abs) {
        if meta.file_type().is_symlink() {
            return Err(EngineError::Runtime(format!(
                "refusing symlinked `--from` directory `{}`",
                dir.display()
            )));
        }
    }
    let repo_alias_escape = clean_abs.ancestors().skip(1).any(|anc| {
        anc.canonicalize().ok().as_deref() == Some(canon_repo_root)
            && has_symlink_escape(anc, &clean_abs)
    });
    if has_symlink_escape(raw_repo_root, &clean_abs)
        || has_symlink_escape(canon_repo_root, &clean_abs)
        || repo_alias_escape
    {
        return Err(EngineError::Runtime(format!(
            "refusing symlinked `--from` directory `{}`",
            dir.display()
        )));
    }

    let canon = clean_abs.canonicalize().map_err(|e| {
        EngineError::Runtime(format!(
            "invalid `--from` directory `{}`: {e}",
            dir.display()
        ))
    })?;
    if !canon.is_dir() {
        return Err(EngineError::Runtime(format!(
            "`--from` path `{}` is not a directory",
            dir.display()
        )));
    }
    Ok(canon)
}

fn has_symlink_escape(root: &Path, target: &Path) -> bool {
    let trimmed_target: PathBuf = target.components().collect();
    if let Ok(rel) = trimmed_target.strip_prefix(root) {
        let mut cur = root.to_path_buf();
        let mut depth = 0usize;
        for comp in rel.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(seg) => {
                    cur.push(seg);
                    depth += 1;
                    if let Ok(meta) = fs::symlink_metadata(&cur) {
                        if meta.file_type().is_symlink() {
                            return true;
                        }
                    }
                }
                Component::ParentDir => {
                    if depth == 0 {
                        return true;
                    }
                    cur.pop();
                    depth -= 1;
                }
                Component::RootDir | Component::Prefix(_) => return true,
            }
        }
    }
    false
}

fn resolve_repo_legacy_file(
    cfg: &CompiledConfig,
    repo_root: &Path,
    bundle_rel: &str,
    raw: &str,
    warnings: &mut Vec<String>,
    skipped: &mut Vec<String>,
) -> Option<CandidateFile> {
    let Some(rel) = sanitize_repo_rel_path(raw) else {
        warnings.push(format!("unsafe legacy path `{raw}` skipped"));
        return None;
    };
    if cfg.is_excluded(&rel) {
        skipped.push(rel);
        return None;
    }
    if rel == format!("{bundle_rel}/index.md") || rel == format!("{bundle_rel}/log.md") {
        skipped.push(rel);
        return None;
    }
    let abs = repo_root.join(&rel);
    if has_symlink_escape(repo_root, &abs) {
        warnings.push(format!("symlink path `{rel}` skipped"));
        skipped.push(rel);
        return None;
    }
    if !abs.is_file() {
        warnings.push(format!("configured legacy file `{rel}` not found"));
        return None;
    }
    Some(CandidateFile {
        abs_path: abs,
        display_rel: rel,
    })
}

fn walk_repo_tree(
    cfg: &CompiledConfig,
    repo_root: &Path,
    start: &Path,
    bundle_rel: &str,
    max_depth: usize,
    warnings: &mut Vec<String>,
    skipped: &mut Vec<String>,
) -> Vec<CandidateFile> {
    let mut out = Vec::new();
    let mut it = WalkDir::new(start)
        .follow_links(false)
        .follow_root_links(false)
        .max_depth(max_depth)
        .into_iter();
    while let Some(entry_res) = it.next() {
        let Ok(entry) = entry_res else {
            continue;
        };
        let path = entry.path();
        if entry.file_type().is_symlink() {
            let rel = path
                .strip_prefix(repo_root)
                .map(|p| normalize_rel_path(&p.to_string_lossy()))
                .unwrap_or_else(|_| path.display().to_string());
            warnings.push(format!("symlink `{rel}` skipped"));
            skipped.push(rel);
            if entry.file_type().is_dir() {
                it.skip_current_dir();
            }
            continue;
        }
        let Ok(rel_p) = path.strip_prefix(repo_root) else {
            continue;
        };
        let rel = normalize_rel_path(&rel_p.to_string_lossy());
        if rel.is_empty() {
            continue;
        }
        if rel == ".git"
            || rel.starts_with(".git/")
            || rel == "target"
            || rel.starts_with("target/")
            || (!bundle_rel.is_empty()
                && (rel == bundle_rel || rel.starts_with(&format!("{bundle_rel}/"))))
            || cfg.is_excluded(&rel)
        {
            if entry.file_type().is_dir() {
                skipped.push(rel);
                it.skip_current_dir();
            } else {
                skipped.push(rel);
            }
            continue;
        }
        if entry.file_type().is_file() {
            out.push(CandidateFile {
                abs_path: path.to_path_buf(),
                display_rel: rel,
            });
        }
    }
    out
}

fn walk_custom_tree(
    cfg: &CompiledConfig,
    repo_root: &Path,
    custom_root: &Path,
    bundle_rel: &str,
    max_depth: usize,
    warnings: &mut Vec<String>,
    skipped: &mut Vec<String>,
) -> Vec<CandidateFile> {
    if custom_root.starts_with(repo_root) {
        return walk_repo_tree(
            cfg,
            repo_root,
            custom_root,
            bundle_rel,
            max_depth,
            warnings,
            skipped,
        );
    }
    let mut out = Vec::new();
    let custom_prefix = format!(
        "ext:{}",
        custom_root
            .to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
    );
    let mut it = WalkDir::new(custom_root)
        .follow_links(false)
        .follow_root_links(false)
        .max_depth(max_depth)
        .into_iter();
    while let Some(entry_res) = it.next() {
        let Ok(entry) = entry_res else {
            continue;
        };
        let path = entry.path();
        if entry.file_type().is_symlink() {
            let rel = path
                .strip_prefix(custom_root)
                .map(|p| normalize_rel_path(&p.to_string_lossy()))
                .unwrap_or_else(|_| path.display().to_string());
            warnings.push(format!("symlink `{rel}` skipped"));
            skipped.push(rel);
            continue;
        }
        let Ok(rel_p) = path.strip_prefix(custom_root) else {
            continue;
        };
        let disp = normalize_rel_path(&rel_p.to_string_lossy());
        if !disp.is_empty()
            && (disp == ".git"
                || disp.starts_with(".git/")
                || disp == "target"
                || disp.starts_with("target/")
                || cfg.is_excluded(&disp))
        {
            if entry.file_type().is_dir() {
                skipped.push(disp);
                it.skip_current_dir();
            } else {
                skipped.push(disp);
            }
            continue;
        }
        if entry.file_type().is_file() {
            let rel_id = if disp.is_empty() {
                custom_prefix.clone()
            } else {
                format!("{custom_prefix}/{disp}")
            };
            out.push(CandidateFile {
                abs_path: path.to_path_buf(),
                display_rel: rel_id,
            });
        }
    }
    out
}

fn is_synonym_filename(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let low = name.to_ascii_lowercase();
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let allowed_ext = matches!(
        ext.as_str(),
        "txt" | "csv" | "tsv" | "yml" | "yaml" | "json" | "toml"
    );
    allowed_ext && (low.contains("synonym") || stem == "synonyms" || stem == "aliases")
}

fn is_glossary_filename(path: &Path) -> bool {
    if !is_markdown_path(path) {
        return false;
    }
    let low = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    low.contains("glossary") || low.contains("terms") || low.contains("用語")
}

fn is_markdown_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "md" | "markdown"))
}

fn parse_synonym_file(path: &Path, raw: &str) -> Result<Vec<(String, Vec<String>)>, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "json" => {
            let val: serde_json::Value =
                serde_json::from_str(raw).map_err(|e| format!("invalid JSON: {e}"))?;
            parse_json_synonym_value(&val)
        }
        "yml" | "yaml" => {
            let val: serde_yaml_ng::Value =
                serde_yaml_ng::from_str(raw).map_err(|e| format!("invalid YAML: {e}"))?;
            let json_val: serde_json::Value =
                serde_json::to_value(val).map_err(|e| format!("failed YAML conversion: {e}"))?;
            parse_json_synonym_value(&json_val)
        }
        "toml" => {
            let val: toml::Value = toml::from_str(raw).map_err(|e| format!("invalid TOML: {e}"))?;
            let json_val: serde_json::Value =
                serde_json::to_value(val).map_err(|e| format!("failed TOML conversion: {e}"))?;
            parse_json_synonym_value(&json_val)
        }
        _ => Ok(parse_text_synonyms(raw)),
    }
}

fn parse_json_synonym_value(val: &serde_json::Value) -> Result<Vec<(String, Vec<String>)>, String> {
    let mut out = Vec::new();
    match val {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::Array(groups)) = map.get("groups") {
                if map.len() == 1 {
                    for g in groups {
                        if let Some(arr) = g.as_array() {
                            let items: Vec<String> = arr
                                .iter()
                                .filter_map(|x| x.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string)
                                .collect();
                            if !items.is_empty() {
                                out.push((items[0].clone(), items[1..].to_vec()));
                            }
                        }
                    }
                    return Ok(out);
                }
            }
            for (k, v) in map {
                let canon = k.trim();
                if canon.is_empty() {
                    continue;
                }
                let mut aliases = Vec::new();
                if let Some(arr) = v.as_array() {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            push_unique_term(&mut aliases, s);
                        }
                    }
                } else if let Some(s) = v.as_str() {
                    for tok in split_term_tokens(s) {
                        push_unique_term(&mut aliases, &tok);
                    }
                }
                out.push((canon.to_string(), aliases));
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Some(inner) = item.as_array() {
                    let terms: Vec<String> = inner
                        .iter()
                        .filter_map(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .collect();
                    if !terms.is_empty() {
                        out.push((terms[0].clone(), terms[1..].to_vec()));
                    }
                }
            }
        }
        _ => return Err("expected map or array of synonym groups".to_string()),
    }
    Ok(out)
}

fn parse_text_synonyms(raw: &str) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
            continue;
        }
        let (canon, rest_terms) = if let Some((lhs, rhs)) = trimmed
            .split_once(':')
            .or_else(|| trimmed.split_once('：'))
            .or_else(|| trimmed.split_once('='))
        {
            let c = clean_cell(lhs);
            let mut rest = split_term_tokens(rhs);
            rest.retain(|x| !x.eq_ignore_ascii_case(&c));
            (c, rest)
        } else {
            let parts = split_term_tokens(trimmed);
            if parts.is_empty() {
                continue;
            }
            (parts[0].clone(), parts[1..].to_vec())
        };
        if !canon.is_empty() {
            out.push((canon, rest_terms));
        }
    }
    out
}

fn parse_glossary_markdown(raw: &str, src_rel: &str) -> Vec<GlossaryEntry> {
    let lines: Vec<&str> = raw.lines().collect();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i + 1 < lines.len() {
        let hdr_line = lines[i].trim();
        let sep_line = lines[i + 1].trim();
        if hdr_line.contains('|') && is_table_separator(sep_line) {
            let headers = split_md_row(hdr_line);
            let mut term_col: Option<usize> = None;
            let mut alias_col: Option<usize> = None;
            let mut desc_col: Option<usize> = None;

            for (idx, h) in headers.iter().enumerate() {
                let low = h.to_ascii_lowercase();
                if low.contains("alias")
                    || low.contains("synonym")
                    || low.contains("同義")
                    || low.contains("別名")
                    || low.contains("英語")
                    || low.contains("english")
                    || low == "en"
                    || low.contains("slug")
                {
                    if alias_col.is_none() {
                        alias_col = Some(idx);
                    }
                } else if low.contains("term")
                    || low.contains("用語")
                    || low.contains("単語")
                    || low == "name"
                    || low.contains("日本語")
                    || low == "ja"
                {
                    if term_col.is_none() {
                        term_col = Some(idx);
                    }
                } else if (low.contains("desc")
                    || low.contains("説明")
                    || low.contains("定義")
                    || low.contains("意味")
                    || low.contains("summary"))
                    && desc_col.is_none()
                {
                    desc_col = Some(idx);
                }
            }
            if term_col.is_none() {
                term_col = (0..headers.len())
                    .find(|idx| Some(*idx) != alias_col && Some(*idx) != desc_col);
            }
            if term_col.is_none() {
                term_col = alias_col.take();
            }
            let Some(term_col) = term_col else {
                i += 2;
                continue;
            };
            if desc_col.is_none() {
                desc_col =
                    (0..headers.len()).find(|idx| *idx != term_col && Some(*idx) != alias_col);
            }

            i += 2;
            while i < lines.len() {
                let row_line = lines[i].trim();
                if row_line.is_empty() || !row_line.contains('|') {
                    break;
                }
                let cells = split_md_row(row_line);
                if let Some(raw_canon) = cells.get(term_col) {
                    let canon = clean_cell(raw_canon);
                    if !canon.is_empty() {
                        let mut aliases = Vec::new();
                        push_unique_term(&mut aliases, &canon);
                        if let Some(ac) = alias_col {
                            if let Some(raw_a) = cells.get(ac) {
                                for tok in split_term_tokens(raw_a) {
                                    push_unique_term(&mut aliases, &tok);
                                }
                            }
                        }
                        let description = desc_col
                            .and_then(|dc| cells.get(dc))
                            .map(|d| clean_cell(d))
                            .filter(|d| !d.is_empty());
                        out.push(GlossaryEntry {
                            canonical: canon,
                            aliases,
                            description,
                            sources: vec![src_rel.to_string()],
                        });
                    }
                }
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    out
}

fn is_table_separator(line: &str) -> bool {
    if !line.contains('|') || !line.contains('-') {
        return false;
    }
    let cells = split_md_row(line);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let t = c.trim();
            !t.is_empty() && t.chars().all(|ch| ch == '-' || ch == ':') && t.contains('-')
        })
}

fn split_md_row(line: &str) -> Vec<String> {
    let mut s = line.trim();
    if let Some(stripped) = s.strip_prefix('|') {
        s = stripped;
    }
    if let Some(stripped) = s.strip_suffix('|') {
        s = stripped;
    }
    s.split('|').map(|c| c.trim().to_string()).collect()
}

fn clean_cell(raw: &str) -> String {
    let mut t = raw.trim();
    t = t.trim_matches('`').trim();
    if t.starts_with("**") && t.ends_with("**") && t.len() > 4 {
        t = t[2..t.len() - 2].trim();
    }
    t.trim_matches('`').trim().to_string()
}

fn split_term_tokens(raw: &str) -> Vec<String> {
    let cleaned = raw.trim();
    let mut out = Vec::new();
    for part in cleaned.split([',', '、', '/', '|', ';', '\t']) {
        let tok = clean_cell(part);
        if !tok.is_empty() && tok != "-" && tok != "N/A" {
            out.push(tok);
        }
    }
    out
}

fn push_unique_term(list: &mut Vec<String>, candidate: &str) {
    let cleaned = clean_cell(candidate);
    if !cleaned.is_empty() && !list.iter().any(|x| x.eq_ignore_ascii_case(&cleaned)) {
        list.push(cleaned);
    }
}

fn merge_glossary_entry(existing: &mut Vec<GlossaryEntry>, incoming: GlossaryEntry) {
    let mut candidate_keys: HashSet<String> = HashSet::new();
    candidate_keys.insert(incoming.canonical.to_ascii_lowercase());
    for a in &incoming.aliases {
        candidate_keys.insert(a.to_ascii_lowercase());
    }

    let matched_indices: Vec<usize> = existing
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            let matched = candidate_keys.contains(&entry.canonical.to_ascii_lowercase())
                || entry
                    .aliases
                    .iter()
                    .any(|a| candidate_keys.contains(&a.to_ascii_lowercase()));
            matched.then_some(idx)
        })
        .collect();

    if matched_indices.is_empty() {
        existing.push(incoming);
        return;
    }

    let primary_idx = matched_indices[0];
    let removed_rev: Vec<GlossaryEntry> = matched_indices[1..]
        .iter()
        .copied()
        .rev()
        .map(|idx| existing.remove(idx))
        .collect();

    let primary = &mut existing[primary_idx];
    let merge_into = |target: &mut GlossaryEntry, other: GlossaryEntry| {
        push_unique_term(&mut target.aliases, &other.canonical);
        for a in &other.aliases {
            push_unique_term(&mut target.aliases, a);
        }
        if let Some(d) = other.description {
            let d_t = d.trim();
            if !d_t.is_empty() {
                match target.description.as_mut() {
                    None => target.description = Some(d_t.to_string()),
                    Some(prev) => {
                        if !prev.eq_ignore_ascii_case(d_t) && !prev.contains(d_t) {
                            prev.push_str(" / ");
                            prev.push_str(d_t);
                        }
                    }
                }
            }
        }
        for s in other.sources {
            if !target.sources.contains(&s) {
                target.sources.push(s);
            }
        }
    };

    merge_into(primary, incoming);
    for other in removed_rev.into_iter().rev() {
        merge_into(primary, other);
    }
}

fn slugify_ascii(raw: &str) -> String {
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

#[derive(Debug, Default)]
struct ExistingMigratedIndex {
    migrated_slugs: HashSet<String>,
    all_existing_slugs: HashSet<String>,
    by_migrated_from: HashMap<String, String>,
    by_title_lower: HashMap<String, String>,
}

fn scan_existing_migrated_concepts(dir: &Path) -> ExistingMigratedIndex {
    let mut index = ExistingMigratedIndex::default();
    if !dir.is_dir() {
        return index;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return index;
    };
    let mut paths: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            fs::symlink_metadata(p)
                .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
                .unwrap_or(false)
                && is_markdown_path(p)
        })
        .collect();
    paths.sort();
    for path in paths {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let slug = stem.to_string();
        index.all_existing_slugs.insert(slug.clone());
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Some(hdr) = inspect_frontmatter_header(&raw) {
                if let Some(src) = hdr.migrated_from {
                    let src_t = src.trim().to_string();
                    if !src_t.is_empty() {
                        index.migrated_slugs.insert(slug.clone());
                        index
                            .by_migrated_from
                            .entry(src_t)
                            .or_insert_with(|| slug.clone());
                        if let Some(title) = hdr.title {
                            let t_key = title.trim().to_ascii_lowercase();
                            if !t_key.is_empty() {
                                index
                                    .by_title_lower
                                    .entry(t_key)
                                    .or_insert_with(|| slug.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    index
}

fn choose_glossary_base_slug(entry: &GlossaryEntry) -> String {
    let mut base = slugify_ascii(&entry.canonical);
    if base.is_empty() {
        for a in &entry.aliases {
            let cand = slugify_ascii(a);
            if !cand.is_empty() {
                base = cand;
                break;
            }
        }
    }
    if base.is_empty() {
        let h = sha256_16hex(entry.canonical.as_bytes());
        base = format!("term-{}", &h[..8.min(h.len())]);
    }
    base
}

fn choose_feature_base_slug(stem: &str, title: &str) -> String {
    let s1 = slugify_ascii(stem);
    let mut base = if !s1.is_empty() {
        s1
    } else {
        slugify_ascii(title)
    };
    if base.is_empty() {
        let h = sha256_16hex(stem.as_bytes());
        base = format!("feature-{}", &h[..8.min(h.len())]);
    }
    base
}

fn allocate_non_clobbering_slug(
    base: &str,
    used_migrated: &mut HashSet<String>,
    written_this_run: &mut HashSet<String>,
    all_existing: &HashSet<String>,
) -> String {
    if !used_migrated.contains(base) && !written_this_run.contains(base) {
        used_migrated.insert(base.to_string());
        written_this_run.insert(base.to_string());
        return base.to_string();
    }
    let mut idx = 2usize;
    loop {
        let cand = format!("{base}-{idx}");
        if !used_migrated.contains(&cand)
            && !written_this_run.contains(&cand)
            && !all_existing.contains(&cand)
        {
            used_migrated.insert(cand.clone());
            written_this_run.insert(cand.clone());
            return cand;
        }
        idx += 1;
    }
}

fn parse_legacy_feature_note(
    raw: &str,
    rel_source: &str,
    stem: &str,
    allow_without_header: bool,
) -> Option<LegacyFeatureNote> {
    let normalized = raw.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();

    let mut verified_at_rfc: Option<String> = None;
    let mut search_terms: Vec<String> = Vec::new();
    let mut ref_branch: Option<String> = None;
    let mut title: Option<String> = None;
    let mut meta_line_indices: BTreeSet<usize> = BTreeSet::new();
    let mut metadata_found = false;

    for (idx, line) in lines.iter().enumerate().take(25) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if title.is_none() {
            if let Some(h1) = trimmed.strip_prefix("# ") {
                let t = h1.trim();
                if !t.is_empty() {
                    title = Some(t.to_string());
                }
                continue;
            }
        }
        if let Some((kind, val)) = parse_legacy_meta_line(trimmed) {
            metadata_found = true;
            meta_line_indices.insert(idx);
            match kind {
                MetaKind::VerifiedDate => {
                    if verified_at_rfc.is_none() {
                        verified_at_rfc = parse_legacy_date_to_rfc3339(val);
                    }
                }
                MetaKind::SearchTerms => {
                    for tok in split_search_terms(val) {
                        push_unique_term(&mut search_terms, &tok);
                    }
                }
                MetaKind::RefBranch => {
                    let b = val.trim();
                    if !b.is_empty() && ref_branch.is_none() {
                        ref_branch = Some(b.to_string());
                    }
                }
            }
        }
    }

    if !metadata_found && !allow_without_header {
        return None;
    }

    let final_title = title.unwrap_or_else(|| stem.replace(['_', '-'], " ").trim().to_string());
    let mut body_lines: Vec<&str> = Vec::new();
    let mut past_leading_blanks = false;
    for (idx, line) in lines.iter().enumerate() {
        if meta_line_indices.contains(&idx) {
            continue;
        }
        if !past_leading_blanks && line.trim().is_empty() {
            continue;
        }
        past_leading_blanks = true;
        body_lines.push(line);
    }
    let body = body_lines.join("\n").trim_end().to_string();

    Some(LegacyFeatureNote {
        rel_source: rel_source.to_string(),
        stem: stem.to_string(),
        title: final_title,
        verified_at_rfc,
        search_terms,
        ref_branch,
        body,
    })
}

enum MetaKind {
    VerifiedDate,
    SearchTerms,
    RefBranch,
}

fn parse_legacy_meta_line(line: &str) -> Option<(MetaKind, &str)> {
    let mut s = line.trim();
    loop {
        let before = s;
        for pfx in ["> ", "- ", "* ", ">"] {
            if let Some(rest) = s.strip_prefix(pfx) {
                s = rest.trim_start();
            }
        }
        if s == before {
            break;
        }
    }
    let (raw_key, raw_val) = s.split_once(':').or_else(|| s.split_once('：'))?;
    let mut key = raw_key.trim();
    key = key.trim_matches('*').trim_matches('`').trim();
    let mut val = raw_val.trim();
    if let Some(v) = val.strip_prefix("**") {
        val = v.trim();
    }
    val = val.trim_end_matches('*').trim();

    let key_l = key.to_ascii_lowercase();
    if key == "最終確認日"
        || key == "確認日"
        || key_l == "last verified"
        || key_l == "verified"
        || key_l == "verified_at"
    {
        return Some((MetaKind::VerifiedDate, val));
    }
    if key == "検索語"
        || key == "検索キーワード"
        || key_l == "keywords"
        || key_l == "search terms"
        || key_l == "search_terms"
    {
        return Some((MetaKind::SearchTerms, val));
    }
    if key == "参照ブランチ"
        || key == "対象ブランチ"
        || key_l == "branch"
        || key_l == "ref"
        || key_l == "reference branch"
    {
        return Some((MetaKind::RefBranch, val));
    }
    None
}

fn parse_legacy_date_to_rfc3339(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('`');
    let date_part = trimmed.split(['T', ' ']).next().unwrap_or(trimmed);
    let norm = date_part.replace('/', "-");
    let d = NaiveDate::parse_from_str(&norm, "%Y-%m-%d").ok()?;
    Some(format!("{d}T00:00:00Z"))
}

fn split_search_terms(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for seg in raw.split([',', '、', '/', '|', ';', '\t', ' ']) {
        let tok = clean_cell(seg);
        if !tok.is_empty() {
            out.push(tok);
        }
    }
    out
}
