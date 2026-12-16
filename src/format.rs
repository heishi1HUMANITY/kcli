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

#[derive(Debug, Clone, Serialize)]
pub struct BriefOkfHitDto {
    pub concept_id: String,
    pub title: String,
    pub description: String,
    pub freshness_badge: String,
    pub trust_tier: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BriefCodeHitDto {
    pub role_badge: String,
    pub display_path: String,
    pub start_line: i64,
    pub end_line: i64,
    pub symbol_qname: String,
    pub note: String,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BriefSchemaHitDto {
    pub role_label: String,
    pub table_name: String,
    pub cols_summary: String,
    pub ref_file_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BriefHistoryHitDto {
    pub slot: String,
    pub ticket_id: String,
    pub date: String,
    pub title: String,
    pub highlights: Vec<String>,
    pub effective_loc: i64,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BriefReportDto {
    pub sync_in_progress: bool,
    pub query: String,
    pub exact: bool,
    pub git_ref: Option<String>,
    pub expanded_aliases: Vec<String>,
    pub expanded_pmi: Vec<String>,
    pub okf_total_hits: usize,
    pub okf_hits: Vec<BriefOkfHitDto>,
    pub code_total_hits: usize,
    pub code_hits: Vec<BriefCodeHitDto>,
    pub db_offline_warning: bool,
    pub schema_hits: Vec<BriefSchemaHitDto>,
    pub history_core_count: usize,
    pub history_recent_count: usize,
    pub history_hits: Vec<BriefHistoryHitDto>,
    pub remaining_ticket_count: usize,
    pub remaining_ticket_ids: Vec<String>,
    pub remaining_truncated: bool,
    pub next_command: String,
}

fn trim_single_line(s: &str, max_chars: usize) -> String {
    let single = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}

pub fn render_brief(report: &BriefReportDto) -> String {
    let mut lines: Vec<String> = Vec::new();
    if report.sync_in_progress {
        lines.push("[info: index sync in progress; using WAL snapshot]".to_string());
    }

    let mut exp_all = Vec::new();
    for a in &report.expanded_aliases {
        if !exp_all.contains(a) {
            exp_all.push(a.clone());
        }
    }
    for p in &report.expanded_pmi {
        if !exp_all.contains(p) {
            exp_all.push(p.clone());
        }
    }
    let exp_note = if report.exact {
        " (exact)".to_string()
    } else if !exp_all.is_empty() {
        let preview: Vec<String> = exp_all.iter().take(6).cloned().collect();
        let more = if exp_all.len() > 6 { ", ..." } else { "" };
        format!(
            " (expanded: {}{more} | --exact to disable)",
            preview.join(", ")
        )
    } else {
        String::new()
    };
    let ref_note = match &report.git_ref {
        Some(r) => format!(" @ {r}"),
        None => String::new(),
    };
    lines.push(format!(
        "=== BRIEF: \"{}\"{}{} ===",
        report.query, exp_note, ref_note
    ));
    lines.push(String::new());

    // [OKF Knowledge]
    lines.push(format!("[OKF Knowledge] ({} hits)", report.okf_total_hits));
    if report.okf_hits.is_empty() {
        lines.push("  (no OKF concepts matched)".to_string());
    } else {
        for hit in &report.okf_hits {
            lines.push(format!(
                "* [{}] {} — {}",
                hit.freshness_badge, hit.concept_id, hit.title
            ));
            if !hit.description.is_empty() {
                lines.push(format!(
                    "  Summary: {}",
                    trim_single_line(&hit.description, 120)
                ));
            }
        }
    }
    lines.push(String::new());

    // [Entrypoints & Core Code]
    lines.push(format!(
        "[Entrypoints & Core Code] (top {} of {} symbols)",
        report.code_hits.len(),
        report.code_total_hits
    ));
    if report.code_hits.is_empty() {
        lines.push("  (no matching code symbols)".to_string());
    } else {
        for hit in &report.code_hits {
            let note_part = if hit.note.is_empty() {
                String::new()
            } else {
                format!(" ({})", hit.note)
            };
            lines.push(format!(
                "* [{:<10}] {}:{}-{} :: {}{}",
                hit.role_badge,
                hit.display_path,
                hit.start_line,
                hit.end_line,
                hit.symbol_qname,
                note_part
            ));
        }
    }
    lines.push(String::new());

    // [Data Schema]
    if report.schema_hits.is_empty() && !report.db_offline_warning {
        lines.push("[Data Schema] (0 hits)".to_string());
        lines.push("  (no matching database tables)".to_string());
    } else {
        let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for s in &report.schema_hits {
            let label = if s.role_label.is_empty() {
                "table"
            } else {
                s.role_label.as_str()
            };
            *counts.entry(label).or_insert(0) += 1;
        }
        let summary = if counts.is_empty() {
            "0 hits".to_string()
        } else {
            counts
                .into_iter()
                .map(|(k, v)| format!("{k}: {v}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        lines.push(format!("[Data Schema] ({summary})"));
        if report.db_offline_warning {
            lines.push("  [warn: DB offline, showing migration DDL]".to_string());
        }
        for s in &report.schema_hits {
            let label = if s.role_label.is_empty() {
                "table"
            } else {
                s.role_label.as_str()
            };
            lines.push(format!(
                "* [{:<6}] {} (cols: {}) — refs: {} files",
                label, s.table_name, s.cols_summary, s.ref_file_count
            ));
        }
    }
    lines.push(String::new());

    // [Key History]
    let more_part = if report.remaining_ticket_count > 0 {
        let mut ids_str = report.remaining_ticket_ids.join(" ");
        if report.remaining_truncated {
            ids_str.push_str(" ...");
        }
        format!(" | +{} more: {}", report.remaining_ticket_count, ids_str)
    } else {
        String::new()
    };
    lines.push(format!(
        "[Key History] (core: {}, recent: {}{})",
        report.history_core_count, report.history_recent_count, more_part
    ));
    if report.history_hits.is_empty() {
        lines.push("  (no matching tickets)".to_string());
    } else {
        for h in &report.history_hits {
            let hl = if h.highlights.is_empty() {
                String::new()
            } else {
                format!(" [{}]", h.highlights.join(", "))
            };
            lines.push(format!(
                "* [{:<6}] {} ({}) {}{}",
                h.slot,
                h.ticket_id,
                h.date,
                trim_single_line(&h.title, 90),
                hl
            ));
        }
    }
    lines.push(String::new());
    lines.push(format!("Next: `{}`", report.next_command));
    lines.join("\n")
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectOkfSourceDto {
    pub id: String,
    pub resource: String,
    pub title: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectOkfDto {
    pub concept_id: String,
    pub file_path: String,
    pub concept_type: String,
    pub trust_tier: String,
    pub status: String,
    pub superseded_by: Option<String>,
    pub title: String,
    pub description: String,
    pub tags: String,
    pub aliases: String,
    pub freshness: String,
    pub sources: Vec<InspectOkfSourceDto>,
    pub links: Vec<String>,
    pub body: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectTicketCommitDto {
    pub sha7: String,
    pub date: String,
    pub commit_kind: String,
    pub subject: String,
    pub effective_loc: i64,
    pub top_symbols: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectChildTicketDto {
    pub ticket_id: String,
    pub last_date: String,
    pub title: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectTicketDto {
    pub ticket_id: String,
    pub title: String,
    pub summary: String,
    pub is_synthetic: bool,
    pub parent_ticket_id: Option<String>,
    pub release_targets: String,
    pub pr_numbers: String,
    pub first_date: String,
    pub last_date: String,
    pub code_commit_count: i64,
    pub other_commit_count: i64,
    pub total_effective_loc: i64,
    pub compare_mode: bool,
    pub omitted_doc_only: usize,
    pub omitted_revert: usize,
    pub omitted_reapply: usize,
    pub commits_total: usize,
    pub commits: Vec<InspectTicketCommitDto>,
    pub child_tickets_total: usize,
    pub child_tickets_truncated: bool,
    pub child_tickets: Vec<InspectChildTicketDto>,
    pub changed_symbols: Vec<String>,
    pub changed_files_total: usize,
    pub changed_files: Vec<String>,
    pub body: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectCommitSymbolDto {
    pub file_path: String,
    pub symbol_qname: String,
    pub change_kind: String,
    pub added_lines: i64,
    pub deleted_lines: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectCommitDto {
    pub commit_sha: String,
    pub ticket_id: String,
    pub commit_kind: String,
    pub author_date: String,
    pub is_reachable: bool,
    pub subject: String,
    pub body: String,
    pub files: Vec<String>,
    pub symbols: Vec<InspectCommitSymbolDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectDbColumnDto {
    pub ordinal_pos: i64,
    pub column_name: String,
    pub column_type: String,
    pub is_nullable: bool,
    pub key_kind: String,
    pub default_val: Option<String>,
    pub column_comment: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectDbTableDto {
    pub table_name: String,
    pub role_label: String,
    pub source_state: String,
    pub warning: Option<String>,
    pub table_comment: String,
    pub ref_file_count: i64,
    pub columns: Vec<InspectDbColumnDto>,
    pub refs: Vec<String>,
    pub ddl_history: Vec<String>,
    pub okf_concepts: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectFileRangeDto {
    pub display_path: String,
    pub file_path: String,
    pub start_line: i64,
    pub end_line: i64,
    pub lines: Vec<(i64, String)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectRefLocDto {
    pub display_path: String,
    pub line_no: i64,
    pub enclosing_qname: String,
    pub is_definition: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectBlameEntryDto {
    pub ticket_id: String,
    pub lines: usize,
    pub uncommitted: bool,
    pub sample_sha7: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectBlameCommitDto {
    pub sha7: String,
    pub ticket_id: String,
    pub author_date: String,
    pub subject: String,
    pub lines: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectBlameTicketDto {
    pub ticket_id: String,
    pub title: String,
    pub lines: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectSymbolDto {
    pub display_path: String,
    pub file_path: String,
    pub symbol_qname: String,
    pub symbol_kind: String,
    pub start_line: i64,
    pub doc_start_line: i64,
    pub end_line: i64,
    pub signature: String,
    pub body_lines: Vec<(i64, String)>,
    pub structural_summary: Vec<String>,
    pub truncated: bool,
    pub grep_filtered: bool,
    pub callers: Vec<String>,
    pub callees: Vec<String>,
    pub members: Vec<String>,
    pub refs: Vec<InspectRefLocDto>,
    pub blame_summary: Vec<InspectBlameEntryDto>,
    pub blame_why_commits: Vec<InspectBlameCommitDto>,
    pub blame_why_tickets: Vec<InspectBlameTicketDto>,
    pub okf_concepts: Vec<String>,
    pub other_definitions: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectOutlineSymbolDto {
    pub kind: String,
    pub symbol_qname: String,
    pub start_line: i64,
    pub end_line: i64,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectFileOutlineDto {
    pub display_path: String,
    pub file_path: String,
    pub lang: String,
    pub symbols: Vec<InspectOutlineSymbolDto>,
    pub ambiguous_candidates: Vec<String>,
    pub grep_lines: Vec<(i64, String)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectDocDto {
    pub section_id: String,
    pub doc_name: String,
    pub display_path: String,
    pub heading_path: String,
    pub start_line: i64,
    pub end_line: i64,
    pub body: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectNotFoundDto {
    pub target: String,
    pub suggestions: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InspectItemDto {
    Okf(InspectOkfDto),
    Ticket(InspectTicketDto),
    Commit(InspectCommitDto),
    DbTable(InspectDbTableDto),
    FileRange(InspectFileRangeDto),
    Symbol(InspectSymbolDto),
    FileOutline(InspectFileOutlineDto),
    DocSection(InspectDocDto),
    NotFound(InspectNotFoundDto),
}

#[derive(Debug, Clone, Serialize)]
pub struct InspectReportDto {
    pub sync_in_progress: bool,
    pub git_ref: Option<String>,
    pub items: Vec<InspectItemDto>,
}

pub fn render_inspect(report: &InspectReportDto) -> String {
    let mut out = Vec::new();
    if report.sync_in_progress {
        out.push("[info: index sync in progress; using WAL snapshot]".to_string());
    }
    for (idx, item) in report.items.iter().enumerate() {
        if idx > 0 {
            out.push(String::new());
        }
        match item {
            InspectItemDto::Okf(o) => {
                out.push(format!(
                    "=== OKF: {} [{}|{}] ({}) ===",
                    o.concept_id, o.freshness, o.trust_tier, o.file_path
                ));
                out.push(format!(
                    "type: {} | status: {}{} | tags: [{}] | aliases: [{}]",
                    o.concept_type,
                    o.status,
                    o.superseded_by
                        .as_deref()
                        .map(|s| format!(" -> {s}"))
                        .unwrap_or_default(),
                    o.tags,
                    o.aliases
                ));
                out.push(format!("title: {}", o.title));
                if !o.description.is_empty() {
                    out.push(format!("description: {}", o.description));
                }
                if !o.sources.is_empty() {
                    out.push("sources:".to_string());
                    for s in &o.sources {
                        out.push(format!(
                            "  - [{}] {} ({}) {}",
                            s.id, s.resource, s.status, s.title
                        ));
                    }
                }
                if !o.links.is_empty() {
                    out.push(format!("links: {}", o.links.join(", ")));
                }
                if !o.body.is_empty() {
                    out.push("--- body ---".to_string());
                    out.push(o.body.clone());
                    if o.truncated {
                        out.push("... (truncated; pass --full to show complete body)".to_string());
                    }
                }
            }
            InspectItemDto::Ticket(t) => {
                let mode = if t.compare_mode { "COMPARE" } else { "TICKET" };
                out.push(format!(
                    "=== {}: {} ({}..{}, +loc:{}, code:{}, other:{}) ===",
                    mode,
                    t.ticket_id,
                    t.first_date,
                    t.last_date,
                    t.total_effective_loc,
                    t.code_commit_count,
                    t.other_commit_count
                ));
                out.push(format!("title: {}", t.title));
                if !t.summary.is_empty() && t.summary != t.title {
                    out.push(format!("summary: {}", t.summary));
                }
                if t.parent_ticket_id.is_some()
                    || !t.release_targets.is_empty()
                    || !t.pr_numbers.is_empty()
                {
                    out.push(format!(
                        "meta: parent={} | releases=[{}] | PRs=[{}]",
                        t.parent_ticket_id.as_deref().unwrap_or("-"),
                        t.release_targets,
                        t.pr_numbers
                    ));
                }
                if !t.child_tickets.is_empty() {
                    out.push(format!("child_tickets ({}):", t.child_tickets_total));
                    for ch in &t.child_tickets {
                        out.push(format!(
                            "  - {} ({}) {}",
                            ch.ticket_id, ch.last_date, ch.title
                        ));
                    }
                    if t.child_tickets_truncated {
                        out.push(format!(
                            "  ... (+{} more child tickets; pass --full to show all)",
                            t.child_tickets_total.saturating_sub(t.child_tickets.len())
                        ));
                    }
                }
                if t.compare_mode {
                    out.push(format!(
                        "compressed: doc_only={}, revert={}, reapply={} omitted (showing top {} code commits)",
                        t.omitted_doc_only,
                        t.omitted_revert,
                        t.omitted_reapply,
                        t.commits.len()
                    ));
                }
                if !t.commits.is_empty() {
                    out.push("commits:".to_string());
                    for c in &t.commits {
                        let syms = if c.top_symbols.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", c.top_symbols.join(", "))
                        };
                        out.push(format!(
                            "  - {} ({}, {}, loc:{}) {}{}",
                            c.sha7, c.date, c.commit_kind, c.effective_loc, c.subject, syms
                        ));
                    }
                    if !t.compare_mode && t.commits_total > t.commits.len() {
                        out.push(format!(
                            "  ... (+{} more commits; pass --full to show all)",
                            t.commits_total.saturating_sub(t.commits.len())
                        ));
                    }
                }
                if !t.changed_symbols.is_empty() {
                    out.push(format!("symbols: {}", t.changed_symbols.join(", ")));
                }
                if !t.changed_files.is_empty() {
                    if t.changed_files_total > t.changed_files.len() {
                        out.push(format!(
                            "files (showing {} of {}; pass --full): {}",
                            t.changed_files.len(),
                            t.changed_files_total,
                            t.changed_files.join(", ")
                        ));
                    } else {
                        out.push(format!("files: {}", t.changed_files.join(", ")));
                    }
                }
                if !t.compare_mode && !t.body.is_empty() {
                    out.push("--- details ---".to_string());
                    out.push(t.body.clone());
                    if t.truncated {
                        out.push("... (truncated; pass --full to show complete body)".to_string());
                    }
                }
            }
            InspectItemDto::Commit(c) => {
                out.push(format!(
                    "=== COMMIT: {} [{}] ({}, {}, reachable={}) ===",
                    c.commit_sha, c.ticket_id, c.commit_kind, c.author_date, c.is_reachable
                ));
                out.push(format!("subject: {}", c.subject));
                if !c.body.trim().is_empty() {
                    out.push(format!("body: {}", c.body.trim()));
                }
                if !c.files.is_empty() {
                    out.push("files:".to_string());
                    for f in &c.files {
                        out.push(format!("  - {f}"));
                    }
                }
                if !c.symbols.is_empty() {
                    out.push("symbols:".to_string());
                    for s in &c.symbols {
                        out.push(format!(
                            "  - {} :: {} ({}, +{}, -{})",
                            s.file_path,
                            s.symbol_qname,
                            s.change_kind,
                            s.added_lines,
                            s.deleted_lines
                        ));
                    }
                }
            }
            InspectItemDto::DbTable(d) => {
                let role = if d.role_label.is_empty() {
                    "table"
                } else {
                    d.role_label.as_str()
                };
                out.push(format!(
                    "=== DB TABLE: {} [{} | {}] (refs: {} files) ===",
                    d.table_name, role, d.source_state, d.ref_file_count
                ));
                if let Some(ref w) = d.warning {
                    out.push(format!("[warn: {w}]"));
                }
                if !d.table_comment.is_empty() {
                    out.push(format!("comment: {}", d.table_comment));
                }
                if !d.columns.is_empty() {
                    out.push("columns:".to_string());
                    for col in &d.columns {
                        let null_s = if col.is_nullable { "NULL" } else { "NOT NULL" };
                        let key_s = if col.key_kind.is_empty() {
                            String::new()
                        } else {
                            format!(" {}", col.key_kind)
                        };
                        let def_s = col
                            .default_val
                            .as_deref()
                            .map(|v| format!(" DEFAULT {v}"))
                            .unwrap_or_default();
                        let cmt_s = if col.column_comment.is_empty() {
                            String::new()
                        } else {
                            format!(" -- {}", col.column_comment)
                        };
                        out.push(format!(
                            "  - {} {} {}{}{}{}",
                            col.column_name, col.column_type, null_s, key_s, def_s, cmt_s
                        ));
                    }
                }
                if !d.refs.is_empty() {
                    out.push("references:".to_string());
                    for r in &d.refs {
                        out.push(format!("  - {r}"));
                    }
                }
                if !d.ddl_history.is_empty() {
                    out.push("ddl_history:".to_string());
                    for h in &d.ddl_history {
                        out.push(format!("  - {h}"));
                    }
                }
                if !d.okf_concepts.is_empty() {
                    out.push(format!("okf: {}", d.okf_concepts.join(", ")));
                }
            }
            InspectItemDto::FileRange(fr) => {
                out.push(format!(
                    "=== FILE RANGE: {}:{}-{} ===",
                    fr.display_path, fr.start_line, fr.end_line
                ));
                for (ln, txt) in &fr.lines {
                    out.push(format!("{ln:>5}: {txt}"));
                }
            }
            InspectItemDto::Symbol(s) => {
                out.push(format!(
                    "=== SYMBOL: {} :: {} ({}, lines {}-{}) ===",
                    s.display_path, s.symbol_qname, s.symbol_kind, s.doc_start_line, s.end_line
                ));
                if !s.other_definitions.is_empty() {
                    out.push(format!(
                        "other_definitions: {}",
                        s.other_definitions.join(", ")
                    ));
                }
                if !s.callers.is_empty() {
                    out.push(format!("callers (1-hop): {}", s.callers.join(", ")));
                }
                if !s.callees.is_empty() {
                    out.push(format!("callees (1-hop): {}", s.callees.join(", ")));
                }
                if !s.members.is_empty() {
                    out.push(format!("members: {}", s.members.join(", ")));
                }
                if !s.refs.is_empty() {
                    out.push("references:".to_string());
                    for r in &s.refs {
                        let tag = if r.is_definition { " [def]" } else { "" };
                        let enc = if r.enclosing_qname.is_empty() {
                            String::new()
                        } else {
                            format!(" in {}", r.enclosing_qname)
                        };
                        out.push(format!(
                            "  - {}:{}{}{}",
                            r.display_path, r.line_no, enc, tag
                        ));
                    }
                }
                if !s.blame_summary.is_empty() {
                    let b_str = s
                        .blame_summary
                        .iter()
                        .map(|b| {
                            if b.uncommitted {
                                format!("UNCOMMITTED ({} lines)", b.lines)
                            } else {
                                format!("{} ({}, {} lines)", b.ticket_id, b.sample_sha7, b.lines)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("; ");
                    out.push(format!("blame: {b_str}"));
                }
                if !s.blame_why_commits.is_empty() {
                    out.push("blame_why_commits:".to_string());
                    for bc in &s.blame_why_commits {
                        out.push(format!(
                            "  - {} ({}, {}, {} lines) {}",
                            bc.sha7, bc.ticket_id, bc.author_date, bc.lines, bc.subject
                        ));
                    }
                }
                if !s.blame_why_tickets.is_empty() {
                    out.push("blame_why_tickets:".to_string());
                    for bt in &s.blame_why_tickets {
                        out.push(format!(
                            "  - {} ({} lines): {}",
                            bt.ticket_id, bt.lines, bt.title
                        ));
                    }
                }
                if !s.okf_concepts.is_empty() {
                    out.push(format!("okf: {}", s.okf_concepts.join(", ")));
                }
                if !s.body_lines.is_empty() {
                    out.push("--- source ---".to_string());
                    for (ln, txt) in &s.body_lines {
                        out.push(format!("{ln:>5}: {txt}"));
                    }
                }
                if !s.structural_summary.is_empty() {
                    out.push(
                        "--- structural summary (pass --full for complete body) ---".to_string(),
                    );
                    for line in &s.structural_summary {
                        out.push(format!("  {line}"));
                    }
                }
            }
            InspectItemDto::FileOutline(f) => {
                if !f.ambiguous_candidates.is_empty() {
                    out.push(format!(
                        "=== AMBIGUOUS FILE: {} ({} matches) ===",
                        f.display_path,
                        f.ambiguous_candidates.len()
                    ));
                    for c in &f.ambiguous_candidates {
                        out.push(format!("  - {c}"));
                    }
                } else {
                    out.push(format!(
                        "=== FILE OUTLINE: {} [{}] ({} symbols) ===",
                        f.display_path,
                        f.lang,
                        f.symbols.len()
                    ));
                    for s in &f.symbols {
                        out.push(format!(
                            "  [{:<9}] {}-{:<5} :: {} ({})",
                            s.kind, s.start_line, s.end_line, s.symbol_qname, s.signature
                        ));
                    }
                    if !f.grep_lines.is_empty() {
                        out.push("--- grep matches ---".to_string());
                        for (ln, txt) in &f.grep_lines {
                            out.push(format!("{ln:>5}: {txt}"));
                        }
                    }
                }
            }
            InspectItemDto::DocSection(d) => {
                out.push(format!(
                    "=== DOC SECTION: {} ({}:{}-{}) ===",
                    d.section_id, d.display_path, d.start_line, d.end_line
                ));
                out.push(format!("doc: {} | heading: {}", d.doc_name, d.heading_path));
                out.push(d.body.clone());
                if d.truncated {
                    out.push("... (truncated; pass --full to show complete section)".to_string());
                }
            }
            InspectItemDto::NotFound(n) => {
                out.push(format!("=== NOT FOUND: {} ===", n.target));
                if n.suggestions.is_empty() {
                    out.push(
                        "  (no similar symbols, files, tables, OKF concepts, or tickets found)"
                            .to_string(),
                    );
                } else {
                    out.push(format!("  did you mean: {}", n.suggestions.join(", ")));
                }
            }
        }
    }
    out.join("\n")
}

#[derive(Debug, Clone, Serialize)]
pub struct FindCrossSectionDto {
    pub axis: String,
    pub total_hits: usize,
    pub items: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindCrossAxisDto {
    pub sections: Vec<FindCrossSectionDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindTicketRowDto {
    pub ticket_id: String,
    pub last_date: String,
    pub title: String,
    pub summary_opt: Option<String>,
    pub highlights: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindTicketsDto {
    pub total_hits: usize,
    pub shown: Vec<FindTicketRowDto>,
    pub remaining_count: usize,
    pub remaining_ids: Vec<String>,
    pub remaining_truncated: bool,
    pub extra_hits_with_funcs: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindAggItemDto {
    pub name: String,
    pub ticket_count: usize,
    pub sample_tickets: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindAggPairDto {
    pub file_a: String,
    pub file_b: String,
    pub co_tickets: usize,
    pub sample_tickets: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindTicketsAggDto {
    pub total_tickets: usize,
    pub top_files: Vec<FindAggItemDto>,
    pub top_funcs: Vec<FindAggItemDto>,
    pub top_tables: Vec<FindAggItemDto>,
    pub co_file_pairs: Vec<FindAggPairDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindRefLineDto {
    pub display_path: String,
    pub line_no: i64,
    pub enclosing_symbol: String,
    pub line_text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindRefFuncLocsDto {
    pub func: String,
    pub lines: Vec<i64>,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindRefFileGroupDto {
    pub display_path: String,
    pub func_entries: Vec<FindRefFuncLocsDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindRefsDto {
    pub total_hits: usize,
    pub stage: String, // "lines" | "locs" | "counts"
    pub line_hits: Vec<FindRefLineDto>,
    pub file_groups: Vec<FindRefFileGroupDto>,
    pub remaining_count: usize,
    pub remaining_ids: Vec<String>,
    pub remaining_truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindSymbolRowDto {
    pub role_badge: String,
    pub kind: String,
    pub display_path: String,
    pub start_line: i64,
    pub end_line: i64,
    pub symbol_qname: String,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindSymbolsDto {
    pub total_hits: usize,
    pub shown: Vec<FindSymbolRowDto>,
    pub remaining_count: usize,
    pub remaining_ids: Vec<String>,
    pub remaining_truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindDbRowDto {
    pub table_name: String,
    pub role_label: String,
    pub source_state: String,
    pub matched_cols: Vec<String>,
    pub ref_file_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindDbDto {
    pub total_hits: usize,
    pub db_offline_warning: bool,
    pub shown: Vec<FindDbRowDto>,
    pub remaining_count: usize,
    pub remaining_ids: Vec<String>,
    pub remaining_truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindDocRowDto {
    pub section_id: String,
    pub doc_name: String,
    pub display_path: String,
    pub heading_path: String,
    pub start_line: i64,
    pub end_line: i64,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindDocsDto {
    pub total_hits: usize,
    pub shown: Vec<FindDocRowDto>,
    pub remaining_count: usize,
    pub remaining_ids: Vec<String>,
    pub remaining_truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindOkfRowDto {
    pub concept_id: String,
    pub concept_type: String,
    pub trust_tier: String,
    pub status: String,
    pub title: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindOkfDto {
    pub total_hits: usize,
    pub shown: Vec<FindOkfRowDto>,
    pub remaining_count: usize,
    pub remaining_ids: Vec<String>,
    pub remaining_truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "result_kind", rename_all = "snake_case")]
pub enum FindAxisResultDto {
    CrossAxis(FindCrossAxisDto),
    Tickets(FindTicketsDto),
    TicketsAgg(FindTicketsAggDto),
    Refs(FindRefsDto),
    Symbols(FindSymbolsDto),
    Db(FindDbDto),
    Docs(FindDocsDto),
    Okf(FindOkfDto),
}

#[derive(Debug, Clone, Serialize)]
pub struct FindSubQueryDto {
    pub query: String,
    pub axis: String,
    pub already_shown_ids: Vec<String>,
    pub result: FindAxisResultDto,
    pub next_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FindReportDto {
    pub sync_in_progress: bool,
    pub git_ref: Option<String>,
    pub sub_queries: Vec<FindSubQueryDto>,
}

fn push_remaining_line(
    out: &mut Vec<String>,
    remaining_count: usize,
    remaining_ids: &[String],
    remaining_truncated: bool,
) {
    if remaining_count == 0 {
        return;
    }
    if remaining_ids.is_empty() {
        out.push(format!("Remaining ({remaining_count})"));
        return;
    }
    let mut rem_str = remaining_ids.join(" ");
    if remaining_truncated {
        rem_str.push_str(" ...");
    }
    out.push(format!("Remaining ({remaining_count}): {rem_str}"));
}

pub fn render_find(report: &FindReportDto) -> String {
    let mut out = Vec::new();
    if report.sync_in_progress {
        out.push("[info: index sync in progress; using WAL snapshot]".to_string());
    }
    for (idx, sub) in report.sub_queries.iter().enumerate() {
        if idx > 0 {
            out.push(String::new());
        }
        let ref_s = match &report.git_ref {
            Some(r) => format!(" @ {r}"),
            None => String::new(),
        };
        out.push(format!(
            "=== FIND [{}]: \"{}\"{} ===",
            sub.axis, sub.query, ref_s
        ));
        if !sub.already_shown_ids.is_empty() {
            out.push(format!(
                "Already shown: {}",
                sub.already_shown_ids.join(" ")
            ));
        }
        match &sub.result {
            FindAxisResultDto::CrossAxis(ca) => {
                for sec in &ca.sections {
                    out.push(format!("[{}] ({} hits)", sec.axis, sec.total_hits));
                    if sec.items.is_empty() {
                        out.push("  (no hits)".to_string());
                    } else {
                        for item in &sec.items {
                            out.push(format!("  - {item}"));
                        }
                    }
                }
            }
            FindAxisResultDto::Tickets(t) => {
                if t.shown.is_empty() && t.total_hits == 0 {
                    out.push("(0 hits)".to_string());
                } else {
                    for row in &t.shown {
                        let sum_part = match &row.summary_opt {
                            Some(s) if !s.is_empty() => format!(" — {s}"),
                            _ => String::new(),
                        };
                        let hl_part = if row.highlights.is_empty() {
                            String::new()
                        } else {
                            format!(" {{{}}}", row.highlights.join(", "))
                        };
                        out.push(format!(
                            "{} ({}) {}{}{}",
                            row.ticket_id, row.last_date, row.title, sum_part, hl_part
                        ));
                    }
                    push_remaining_line(
                        &mut out,
                        t.remaining_count,
                        &t.remaining_ids,
                        t.remaining_truncated,
                    );
                }
                if t.extra_hits_with_funcs > 0 {
                    out.push(format!("(+{} hits with --funcs)", t.extra_hits_with_funcs));
                }
            }
            FindAxisResultDto::TicketsAgg(a) => {
                out.push(format!(
                    "Aggregated over {} matching tickets:",
                    a.total_tickets
                ));
                out.push("Top Changed Files:".to_string());
                if a.top_files.is_empty() {
                    out.push("  (none)".to_string());
                } else {
                    for item in &a.top_files {
                        out.push(format!(
                            "  - {} ({} tickets: {})",
                            item.name,
                            item.ticket_count,
                            item.sample_tickets.join(", ")
                        ));
                    }
                }
                out.push("Top Changed Functions:".to_string());
                if a.top_funcs.is_empty() {
                    out.push("  (none)".to_string());
                } else {
                    for item in &a.top_funcs {
                        out.push(format!(
                            "  - {} ({} tickets: {})",
                            item.name,
                            item.ticket_count,
                            item.sample_tickets.join(", ")
                        ));
                    }
                }
                out.push("Related SQL/DDL Tables:".to_string());
                if a.top_tables.is_empty() {
                    out.push("  (none)".to_string());
                } else {
                    for item in &a.top_tables {
                        out.push(format!(
                            "  - {} ({} tickets: {})",
                            item.name,
                            item.ticket_count,
                            item.sample_tickets.join(", ")
                        ));
                    }
                }
                out.push("Co-changed File Pairs:".to_string());
                if a.co_file_pairs.is_empty() {
                    out.push("  (none)".to_string());
                } else {
                    for p in &a.co_file_pairs {
                        out.push(format!(
                            "  - {} <-> {} ({} tickets: {})",
                            p.file_a,
                            p.file_b,
                            p.co_tickets,
                            p.sample_tickets.join(", ")
                        ));
                    }
                }
            }
            FindAxisResultDto::Refs(r) => {
                out.push(format!("({} hits, mode={})", r.total_hits, r.stage));
                if r.stage == "lines" {
                    for h in &r.line_hits {
                        let sym = if h.enclosing_symbol.is_empty() {
                            "top-level"
                        } else {
                            h.enclosing_symbol.as_str()
                        };
                        out.push(format!(
                            "{}:{} [{}] {}",
                            h.display_path, h.line_no, sym, h.line_text
                        ));
                    }
                } else {
                    for fg in &r.file_groups {
                        let parts: Vec<String> = fg
                            .func_entries
                            .iter()
                            .map(|fe| {
                                if r.stage == "locs" {
                                    let ls = fe
                                        .lines
                                        .iter()
                                        .map(|l| l.to_string())
                                        .collect::<Vec<_>>()
                                        .join(", ");
                                    format!("{}({ls})", fe.func)
                                } else {
                                    format!("{}×{}", fe.func, fe.count)
                                }
                            })
                            .collect();
                        out.push(format!("{}: {}", fg.display_path, parts.join(", ")));
                    }
                }
                push_remaining_line(
                    &mut out,
                    r.remaining_count,
                    &r.remaining_ids,
                    r.remaining_truncated,
                );
            }
            FindAxisResultDto::Symbols(s) => {
                out.push(format!("({} hits)", s.total_hits));
                for row in &s.shown {
                    out.push(format!(
                        "* [{}|{}] {}:{}-{} :: {} ({})",
                        row.role_badge,
                        row.kind,
                        row.display_path,
                        row.start_line,
                        row.end_line,
                        row.symbol_qname,
                        row.signature
                    ));
                }
                push_remaining_line(
                    &mut out,
                    s.remaining_count,
                    &s.remaining_ids,
                    s.remaining_truncated,
                );
            }
            FindAxisResultDto::Db(d) => {
                out.push(format!("({} hits)", d.total_hits));
                if d.db_offline_warning {
                    out.push("  [warn: DB offline, showing migration DDL]".to_string());
                }
                for row in &d.shown {
                    let role = if row.role_label.is_empty() {
                        "table"
                    } else {
                        row.role_label.as_str()
                    };
                    let cols = if row.matched_cols.is_empty() {
                        String::new()
                    } else {
                        format!(" cols:[{}]", row.matched_cols.join(", "))
                    };
                    out.push(format!(
                        "* [{role}|{}] {}{} — refs: {} files",
                        row.source_state, row.table_name, cols, row.ref_file_count
                    ));
                }
                push_remaining_line(
                    &mut out,
                    d.remaining_count,
                    &d.remaining_ids,
                    d.remaining_truncated,
                );
            }
            FindAxisResultDto::Docs(d) => {
                out.push(format!("({} hits)", d.total_hits));
                for row in &d.shown {
                    out.push(format!(
                        "* {} ({}:{}-{}) {} — {}",
                        row.section_id,
                        row.display_path,
                        row.start_line,
                        row.end_line,
                        row.heading_path,
                        row.snippet
                    ));
                }
                push_remaining_line(
                    &mut out,
                    d.remaining_count,
                    &d.remaining_ids,
                    d.remaining_truncated,
                );
            }
            FindAxisResultDto::Okf(o) => {
                out.push(format!("({} hits)", o.total_hits));
                for row in &o.shown {
                    let d_part = if row.description.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", trim_single_line(&row.description, 100))
                    };
                    out.push(format!(
                        "* [{}|{}|{}] {}: {}{}",
                        row.concept_type,
                        row.trust_tier,
                        row.status,
                        row.concept_id,
                        row.title,
                        d_part
                    ));
                }
                push_remaining_line(
                    &mut out,
                    o.remaining_count,
                    &o.remaining_ids,
                    o.remaining_truncated,
                );
            }
        }
        if let Some(ref hint) = sub.next_hint {
            out.push(format!("Next: `{hint}`"));
        }
    }
    out.join("\n")
}

#[derive(Debug, Clone, Serialize)]
pub struct MigrateLegacyReportDto {
    pub okf_bundle: String,
    pub glossary_created: usize,
    pub glossary_updated: usize,
    pub features_created: usize,
    pub features_updated: usize,
    pub sources_discovered: usize,
    pub concept_ids: Vec<String>,
    pub skipped_files: Vec<String>,
    pub warnings: Vec<String>,
}

pub fn render_migrate_legacy_report(r: &MigrateLegacyReportDto) -> String {
    let mut out = vec![
        format!("Legacy Migration -> OKF bundle `{}`:", r.okf_bundle),
        format!(
            "  Glossary: {} created, {} updated",
            r.glossary_created, r.glossary_updated
        ),
        format!(
            "  Features: {} created, {} updated (sources auto-discovered: {})",
            r.features_created, r.features_updated, r.sources_discovered
        ),
    ];
    if !r.concept_ids.is_empty() {
        out.push(format!("  Concepts: {}", r.concept_ids.join(", ")));
    }
    if !r.skipped_files.is_empty() {
        out.push(format!(
            "  Skipped ({}): {}",
            r.skipped_files.len(),
            r.skipped_files.join(", ")
        ));
    }
    for w in &r.warnings {
        out.push(format!("  [warn] {w}"));
    }
    out.join("\n")
}
