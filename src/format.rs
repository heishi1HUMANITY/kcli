use serde::Serialize;

use crate::config::CompiledConfig;

#[derive(Debug, Clone, Serialize)]
pub struct OverviewDto {
    pub repo_name: Option<String>,
    pub config_source: Option<String>,
    pub okf_concepts: usize,
    pub index_exists: bool,
    pub indexed_commits: usize,
    pub indexed_tickets: usize,
    pub last_sync_at: Option<String>,
    pub sync_in_progress: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncStatusDto {
    pub project_name: String,
    pub index_path: String,
    pub okf_bundle: String,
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
    pub sync_in_progress: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncReportDto {
    pub project_name: String,
    pub mode: String, // "incremental" | "full"
    pub skipped: bool,
    pub sync_in_progress: bool,
    pub elapsed_ms: u64,
    pub git_new_commits: usize,
    pub git_unreachable_marked: usize,
    pub worktree_files_indexed: usize,
    pub db_status: String,
    pub db_tables: usize,
    pub ddl_events: usize,
    pub doc_sections: usize,
    pub pmi_pairs: usize,
    pub warnings: Vec<String>,
}

/// Render the compact <=25-line no-args command & state summary per docs/SPEC.md §5.3(1).
pub fn render_overview(state: &OverviewDto) -> String {
    let repo_label = state
        .repo_name
        .as_deref()
        .unwrap_or("(no git repository detected)");
    let index_label = if !state.index_exists {
        "uninitialized (run `kcli sync`)".to_string()
    } else if state.sync_in_progress {
        format!(
            "syncing ({} commits, {} tickets) [info: index sync in progress]",
            state.indexed_commits, state.indexed_tickets
        )
    } else {
        let ts = state.last_sync_at.as_deref().unwrap_or("unknown");
        format!(
            "ready ({} commits, {} tickets, synced: {})",
            state.indexed_commits, state.indexed_tickets, ts
        )
    };

    let lines = [
        format!("kcli — Agent Codebase Intelligence & OKF v0.3 CLI [repo: {repo_label}]"),
        format!(
            "Index: {index_label} | OKF concepts: {}",
            state.okf_concepts
        ),
        "Commands:".to_string(),
        "  kcli brief <terms...> [--exact] [--ref REV] [--limit N] [--json]".to_string(),
        "  kcli inspect <target...> [--ref REV] [--full] [--grep Q] [--why]".to_string(),
        "  kcli find <terms...> [--in tickets|refs|symbols|db|docs|okf] [--agg]".to_string(),
        "  kcli kb <check|write|anchor|alias|verify|deprecate|pack|import> ...".to_string(),
        "  kcli sync [--full | --status | --migrate-legacy]".to_string(),
        "Query DSL: `A B` (AND), `'A|B'` (OR), `=word` (boundary), `Q1 // Q2` (multi)".to_string(),
    ];
    debug_assert!(lines.len() <= 25);
    lines.join("\n")
}

pub fn render_sync_status(status: &SyncStatusDto) -> String {
    let mut out = String::new();
    if status.sync_in_progress {
        out.push_str("[info: index sync in progress]\n");
    }
    out.push_str(&format!(
        "Project: {}\nIndex: {}\nOKF bundle: {}\nCommits: {} (reachable: {}) | Tickets: {}\nBlobs: {} | DB tables: {} (DDL events: {}) | Doc sections: {} | OKF concepts: {} | PMI pairs: {}\nDB status: {}",
        status.project_name,
        status.index_path,
        status.okf_bundle,
        status.commits,
        status.reachable_commits,
        status.tickets,
        status.cached_blobs,
        status.db_tables,
        status.ddl_events,
        status.doc_sections,
        status.okf_concepts,
        status.pmi_pairs,
        status.db_status,
    ));
    if let Some(ts) = &status.last_sync_at {
        out.push_str(&format!(" | Last sync: {ts}"));
    }
    if let Some(ms) = status.last_sync_ms {
        out.push_str(&format!(" ({ms}ms)"));
    }
    out
}

pub fn render_sync_report(report: &SyncReportDto) -> String {
    let mut out = String::new();
    if report.sync_in_progress {
        out.push_str("[info: index sync in progress; using WAL snapshot]\n");
    }
    for w in &report.warnings {
        out.push_str(&format!("[warn] {w}\n"));
    }
    out.push_str(&format!(
        "Sync ({}, skipped: {}): {} new commits, {} unreachable | {} worktree files | {} DB tables ({} DDL events, {}) | {} doc sections | {} PMI pairs ({}ms)",
        report.mode,
        report.skipped,
        report.git_new_commits,
        report.git_unreachable_marked,
        report.worktree_files_indexed,
        report.db_tables,
        report.ddl_events,
        report.db_status,
        report.doc_sections,
        report.pmi_pairs,
        report.elapsed_ms,
    ));
    out
}

pub fn shorten_path(cfg: &CompiledConfig, rel_path: &str) -> String {
    cfg.strip_display_prefix(rel_path)
}

#[derive(Debug, Clone, Serialize)]
pub struct KbIssueDto {
    pub concept_id: String,
    pub file_path: String,
    pub layer: u8,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct KbCheckReportDto {
    pub checked_files: usize,
    pub clean_files: usize,
    pub issues: Vec<KbIssueDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct KbActionReportDto {
    pub action: String,
    pub concept_ids: Vec<String>,
    pub summary: String,
    pub discovered_count: usize,
    pub refreshed_count: usize,
}

pub fn render_kb_check(report: &KbCheckReportDto, quiet_ok: bool) -> String {
    if report.issues.is_empty() {
        if quiet_ok {
            return String::new();
        }
        return format!(
            "OKF check OK: {}/{} files clean",
            report.clean_files, report.checked_files
        );
    }

    let mut out = format!(
        "OKF check found {} issue(s) ({}/{} files clean):\n",
        report.issues.len(),
        report.clean_files,
        report.checked_files
    );
    for issue in &report.issues {
        out.push_str(&format!(
            "- [L{} {}] {} ({}): {}\n",
            issue.layer, issue.code, issue.concept_id, issue.file_path, issue.message
        ));
    }
    out.trim_end().to_string()
}

pub fn render_kb_action(report: &KbActionReportDto) -> String {
    if report.concept_ids.is_empty() {
        report.summary.clone()
    } else {
        format!(
            "{}: {} [{}]",
            report.action,
            report.summary,
            report.concept_ids.join(", ")
        )
    }
}
