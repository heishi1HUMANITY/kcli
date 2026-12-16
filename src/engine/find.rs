use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use crate::code_intel::{
    self, list_git_tree_blobs, read_file_text_at_ref, read_git_blob_bytes_by_sha,
    resolve_git_blob_by_sha_ro, resolve_parsed_at_ref_ro, validate_git_rev, walk_worktree_entries,
    BlobSymbol, SymbolKind,
};
use crate::config::CompiledConfig;
use crate::format::{
    FindAggItemDto, FindAggPairDto, FindAxisResultDto, FindCrossAxisDto, FindCrossSectionDto,
    FindDbDto, FindDbRowDto, FindDocRowDto, FindDocsDto, FindOkfDto, FindOkfRowDto,
    FindRefFileGroupDto, FindRefFuncLocsDto, FindRefLineDto, FindRefsDto, FindReportDto,
    FindSubQueryDto, FindSymbolRowDto, FindSymbolsDto, FindTicketRowDto, FindTicketsAggDto,
    FindTicketsDto,
};
use crate::store::Store;

use super::brief::fts_query_entity_scores;
use super::query::{
    alt_matches_text, build_fts_match, collect_all_query_terms, expand_query, matches_all_clauses,
    matches_any_not, matches_clauses_fts_like, parse_multi_query, parse_not_queries,
    parse_ymd_strict, passes_word_and_not_filters, AndClause, ExpandedQuery, FTS_BM25_SCORE_EXPR,
};
use super::{open_ro_for_query, EngineError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindAxisKind {
    Tickets,
    Refs,
    Symbols,
    Db,
    Docs,
    Okf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindSortKind {
    Relevance,
    Recent,
}

#[derive(Debug, Clone)]
pub struct FindRequest {
    pub terms: Vec<String>,
    pub axis: Option<FindAxisKind>,
    pub agg: bool,
    pub limit: Option<usize>,
    pub all: bool,
    pub since: Option<String>,
    pub not_terms: Vec<String>,
    pub no_files: bool,
    pub funcs: bool,
    pub part: bool,
    pub lines: bool,
    pub ignore_case: bool,
    pub sort: FindSortKind,
    pub git_ref: Option<String>,
    pub exact: bool,
    pub full: bool,
}

fn compute_zero_hit_next(req: &FindRequest, raw_q: &str, extra_funcs: usize) -> Option<String> {
    if extra_funcs > 0 {
        return Some(format!("kcli find --in tickets --funcs \"{raw_q}\""));
    }
    if req.exact {
        return Some(format!(
            "kcli find \"{raw_q}\" (retry without --exact for OKF alias expansion)"
        ));
    }
    match req.axis {
        Some(FindAxisKind::Refs) if !req.part || !req.ignore_case => {
            Some(format!("kcli find --in refs --part -i \"{raw_q}\""))
        }
        Some(FindAxisKind::Symbols) if !req.part || !req.ignore_case => {
            Some(format!("kcli find --in symbols --part -i \"{raw_q}\""))
        }
        Some(FindAxisKind::Db) if !req.part => {
            Some(format!("kcli find --in db --part \"{raw_q}\""))
        }
        Some(FindAxisKind::Tickets) if req.no_files => Some(format!(
            "kcli find --in tickets --funcs \"{raw_q}\" (or omit --no-files)"
        )),
        Some(FindAxisKind::Tickets) if !req.funcs => Some(format!(
            "kcli find --in refs --part -i \"{raw_q}\" (or `kcli brief \"{raw_q}\"`)"
        )),
        _ if !req.part => Some(format!(
            "kcli find --in refs --part -i \"{raw_q}\" (or `kcli brief \"{raw_q}\"`)"
        )),
        _ => Some(format!("kcli brief \"{raw_q}\"")),
    }
}

pub fn run_find(start_dir: &Path, req: FindRequest) -> Result<FindReportDto, EngineError> {
    if req.limit == Some(0) {
        return Err(EngineError::Runtime(
            "-n/--limit must be a positive integer (>= 1)".to_string(),
        ));
    }
    if req.agg && req.axis.is_some_and(|a| a != FindAxisKind::Tickets) {
        return Err(EngineError::Runtime(
            "--agg can only be used with --in tickets".to_string(),
        ));
    }
    let since_ymd = match req.since {
        Some(ref s) => Some(parse_ymd_strict(s).map_err(EngineError::Runtime)?),
        None => None,
    };

    let cfg = CompiledConfig::load_from_dir(start_dir)?;
    if let Some(ref rev) = req.git_ref {
        let clean = validate_git_rev(rev)?;
        if !code_intel::git_rev_exists(&cfg.repo_root, &clean) {
            return Err(EngineError::Runtime(format!(
                "unknown git revision `{rev}` for --ref"
            )));
        }
    }

    let queries = parse_multi_query(&req.terms);
    if queries.is_empty() {
        return Err(EngineError::Runtime(
            "search query cannot be empty".to_string(),
        ));
    }

    let (store, sync_in_progress) = open_ro_for_query(&cfg)?;
    let raw_not = parse_not_queries(&req.not_terms);
    let expanded_nots: Vec<ExpandedQuery> = raw_not
        .iter()
        .map(|nq| expand_query(&store, nq, req.exact, false))
        .collect();

    let effective_axis = if req.agg && req.axis.is_none() {
        Some(FindAxisKind::Tickets)
    } else {
        req.axis
    };

    let mut seen_by_axis: HashMap<&'static str, HashSet<String>> = HashMap::new();
    let mut sub_queries = Vec::with_capacity(queries.len());

    for pq in &queries {
        let exp = expand_query(&store, pq, req.exact, false);
        let mut already_shown = Vec::new();
        let (axis_label, result, next_hint) = match effective_axis {
            None => {
                let ca = run_cross_axis(
                    &cfg,
                    &store,
                    sync_in_progress,
                    &exp,
                    &expanded_nots,
                    &req,
                    since_ymd.as_deref(),
                    &mut seen_by_axis,
                    &mut already_shown,
                )?;
                let all_zero = match &ca {
                    FindAxisResultDto::CrossAxis(c) => c.sections.iter().all(|s| s.total_hits == 0),
                    _ => false,
                };
                let nh = if all_zero {
                    compute_zero_hit_next(&req, &pq.raw_display, 0)
                } else {
                    None
                };
                ("all".to_string(), ca, nh)
            }
            Some(FindAxisKind::Tickets) if req.agg => {
                let agg = run_tickets_agg(
                    &cfg,
                    &store,
                    &exp,
                    &expanded_nots,
                    &req,
                    since_ymd.as_deref(),
                )?;
                let nh = if agg.total_tickets == 0 {
                    compute_zero_hit_next(&req, &pq.raw_display, 0)
                } else {
                    None
                };
                (
                    "tickets --agg".to_string(),
                    FindAxisResultDto::TicketsAgg(agg),
                    nh,
                )
            }
            Some(FindAxisKind::Tickets) => {
                let res = run_tickets_axis(
                    &cfg,
                    &store,
                    &exp,
                    &expanded_nots,
                    &req,
                    since_ymd.as_deref(),
                    seen_by_axis.entry("tickets").or_default(),
                    &mut already_shown,
                )?;
                let nh = if res.total_hits == 0 {
                    compute_zero_hit_next(&req, &pq.raw_display, res.extra_hits_with_funcs)
                } else {
                    None
                };
                ("tickets".to_string(), FindAxisResultDto::Tickets(res), nh)
            }
            Some(FindAxisKind::Refs) => {
                let res = run_refs_axis(
                    &cfg,
                    &store,
                    sync_in_progress,
                    &exp,
                    &expanded_nots,
                    &req,
                    seen_by_axis.entry("refs").or_default(),
                    &mut already_shown,
                )?;
                let nh = if res.total_hits == 0 {
                    compute_zero_hit_next(&req, &pq.raw_display, 0)
                } else {
                    None
                };
                ("refs".to_string(), FindAxisResultDto::Refs(res), nh)
            }
            Some(FindAxisKind::Symbols) => {
                let res = run_symbols_axis(
                    &cfg,
                    &store,
                    &exp,
                    &expanded_nots,
                    &req,
                    seen_by_axis.entry("symbols").or_default(),
                    &mut already_shown,
                )?;
                let nh = if res.total_hits == 0 {
                    compute_zero_hit_next(&req, &pq.raw_display, 0)
                } else {
                    None
                };
                ("symbols".to_string(), FindAxisResultDto::Symbols(res), nh)
            }
            Some(FindAxisKind::Db) => {
                let res = run_db_axis(
                    &cfg,
                    &store,
                    &exp,
                    &expanded_nots,
                    &req,
                    seen_by_axis.entry("db").or_default(),
                    &mut already_shown,
                )?;
                let nh = if res.total_hits == 0 {
                    compute_zero_hit_next(&req, &pq.raw_display, 0)
                } else {
                    None
                };
                ("db".to_string(), FindAxisResultDto::Db(res), nh)
            }
            Some(FindAxisKind::Docs) => {
                let res = run_docs_axis(
                    &cfg,
                    &store,
                    &exp,
                    &expanded_nots,
                    &req,
                    seen_by_axis.entry("docs").or_default(),
                    &mut already_shown,
                )?;
                let nh = if res.total_hits == 0 {
                    compute_zero_hit_next(&req, &pq.raw_display, 0)
                } else {
                    None
                };
                ("docs".to_string(), FindAxisResultDto::Docs(res), nh)
            }
            Some(FindAxisKind::Okf) => {
                let res = run_okf_axis(
                    &cfg,
                    &store,
                    &exp,
                    &expanded_nots,
                    &req,
                    seen_by_axis.entry("okf").or_default(),
                    &mut already_shown,
                )?;
                let nh = if res.total_hits == 0 {
                    compute_zero_hit_next(&req, &pq.raw_display, 0)
                } else {
                    None
                };
                ("okf".to_string(), FindAxisResultDto::Okf(res), nh)
            }
        };
        sub_queries.push(FindSubQueryDto {
            query: pq.raw_display.clone(),
            axis: axis_label,
            already_shown_ids: already_shown,
            result,
            next_hint,
        });
    }

    Ok(FindReportDto {
        sync_in_progress,
        git_ref: req.git_ref,
        sub_queries,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_cross_axis(
    cfg: &CompiledConfig,
    store: &Store,
    sync_in_progress: bool,
    exp: &ExpandedQuery,
    nots: &[ExpandedQuery],
    req: &FindRequest,
    since_ymd: Option<&str>,
    seen_by_axis: &mut HashMap<&'static str, HashSet<String>>,
    already_shown: &mut Vec<String>,
) -> Result<FindAxisResultDto, EngineError> {
    let mut preview_req = req.clone();
    preview_req.limit = Some(3);
    preview_req.all = false;
    preview_req.agg = false;

    let mut sections = Vec::new();

    let t = run_tickets_axis(
        cfg,
        store,
        exp,
        nots,
        &preview_req,
        since_ymd,
        seen_by_axis.entry("tickets").or_default(),
        already_shown,
    )?;
    sections.push(FindCrossSectionDto {
        axis: "tickets".to_string(),
        total_hits: t.total_hits,
        items: t
            .shown
            .into_iter()
            .map(|r| format!("{} ({}) {}", r.ticket_id, r.last_date, r.title))
            .collect(),
    });

    let r = run_refs_axis(
        cfg,
        store,
        sync_in_progress,
        exp,
        nots,
        &preview_req,
        seen_by_axis.entry("refs").or_default(),
        already_shown,
    )?;
    let ref_items: Vec<String> = if r.stage == "lines" {
        r.line_hits
            .into_iter()
            .take(3)
            .map(|h| format!("{}:{} {}", h.display_path, h.line_no, h.line_text))
            .collect()
    } else {
        r.file_groups
            .into_iter()
            .take(3)
            .map(|fg| {
                let funcs = fg
                    .func_entries
                    .into_iter()
                    .map(|f| format!("{}({})", f.func, f.count))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{}: {funcs}", fg.display_path)
            })
            .collect()
    };
    sections.push(FindCrossSectionDto {
        axis: "refs".to_string(),
        total_hits: r.total_hits,
        items: ref_items,
    });

    let s = run_symbols_axis(
        cfg,
        store,
        exp,
        nots,
        &preview_req,
        seen_by_axis.entry("symbols").or_default(),
        already_shown,
    )?;
    sections.push(FindCrossSectionDto {
        axis: "symbols".to_string(),
        total_hits: s.total_hits,
        items: s
            .shown
            .into_iter()
            .map(|row| {
                format!(
                    "{}:{}-{} :: {}",
                    row.display_path, row.start_line, row.end_line, row.symbol_qname
                )
            })
            .collect(),
    });

    let d = run_db_axis(
        cfg,
        store,
        exp,
        nots,
        &preview_req,
        seen_by_axis.entry("db").or_default(),
        already_shown,
    )?;
    sections.push(FindCrossSectionDto {
        axis: "db".to_string(),
        total_hits: d.total_hits,
        items: d
            .shown
            .into_iter()
            .map(|row| {
                let role = if row.role_label.is_empty() {
                    "table"
                } else {
                    row.role_label.as_str()
                };
                format!("[{role}] {} (refs: {})", row.table_name, row.ref_file_count)
            })
            .collect(),
    });

    let docs = run_docs_axis(
        cfg,
        store,
        exp,
        nots,
        &preview_req,
        seen_by_axis.entry("docs").or_default(),
        already_shown,
    )?;
    sections.push(FindCrossSectionDto {
        axis: "docs".to_string(),
        total_hits: docs.total_hits,
        items: docs
            .shown
            .into_iter()
            .map(|row| format!("{} ({})", row.section_id, row.heading_path))
            .collect(),
    });

    let okf = run_okf_axis(
        cfg,
        store,
        exp,
        nots,
        &preview_req,
        seen_by_axis.entry("okf").or_default(),
        already_shown,
    )?;
    sections.push(FindCrossSectionDto {
        axis: "okf".to_string(),
        total_hits: okf.total_hits,
        items: okf
            .shown
            .into_iter()
            .map(|row| format!("{} — {}", row.concept_id, row.title))
            .collect(),
    });

    Ok(FindAxisResultDto::CrossAxis(FindCrossAxisDto { sections }))
}

#[derive(Debug, Clone)]
struct TicketCand {
    ticket_id: String,
    last_date: String,
    title: String,
    summary: String,
    score: f64,
}

#[allow(clippy::too_many_arguments)]
fn query_matching_tickets(
    cfg: &CompiledConfig,
    store: &Store,
    exp: &ExpandedQuery,
    nots: &[ExpandedQuery],
    since_ymd: Option<&str>,
    no_files: bool,
    with_funcs: bool,
    sort_kind: FindSortKind,
) -> Result<Vec<TicketCand>, EngineError> {
    let cols_default = ["title_tok", "alias_tok", "summary_tok", "body_tok"];
    let cols_opt = if with_funcs {
        None
    } else {
        Some(cols_default.as_slice())
    };
    let mut fts_scores: HashMap<String, f64> = HashMap::new();
    if let Some(s_date) = since_ymd {
        if let Some(match_expr) = build_fts_match(&exp.clauses, cols_opt) {
            let sql = format!(
                "SELECT fts_all.entity_id, {FTS_BM25_SCORE_EXPR} AS score
                 FROM fts_all
                 JOIN tickets t ON t.ticket_id = fts_all.entity_id
                 WHERE fts_all.entity_kind = 'ticket'
                   AND fts_all MATCH ?1
                   AND substr(t.last_date, 1, 10) >= ?2
                 ORDER BY score DESC"
            );
            let mut stmt = store.conn().prepare(&sql)?;
            for (eid, s) in stmt
                .query_map(rusqlite::params![match_expr, s_date], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
                })?
                .flatten()
            {
                let pos = s.max(0.01);
                let e = fts_scores.entry(eid).or_insert(0.0);
                if pos > *e {
                    *e = pos;
                }
            }
        }
    } else {
        fts_scores = fts_query_entity_scores(store, "entity_kind = 'ticket'", exp, cols_opt, None)?;
    }
    let mut sha_injected: HashSet<String> = HashSet::new();

    // With --funcs, also match commit SHA prefix in commits table
    if with_funcs {
        let sha_terms = collect_all_query_terms(exp);
        for term in sha_terms {
            let trimmed = term.trim();
            if (6..=40).contains(&trimmed.len()) && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
                let pat = format!("{}%", trimmed.to_ascii_lowercase());
                let mut stmt = store.conn().prepare(
                    "SELECT DISTINCT ticket_id FROM commits WHERE is_reachable = 1 AND LOWER(commit_sha) LIKE ?1",
                )?;
                for tid in stmt.query_map([&pat], |r| r.get::<_, String>(0))?.flatten() {
                    if let std::collections::hash_map::Entry::Vacant(v) =
                        fts_scores.entry(tid.clone())
                    {
                        v.insert(5.0);
                        sha_injected.insert(tid);
                    } else if let Some(s) = fts_scores.get_mut(&tid) {
                        if *s < 5.0 {
                            *s = 5.0;
                        }
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    for (tid, score) in fts_scores {
        let row = store.conn().query_row(
            "SELECT title, summary, search_body, last_date, COALESCE(parent_ticket_id, ''), release_targets, pr_numbers
             FROM tickets WHERE ticket_id = ?1",
            [&tid],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                ))
            },
        );
        let Ok((title, summary, search_body, last_date, parent_tid, release_targets, pr_numbers)) =
            row
        else {
            continue;
        };
        if let Some(s_date) = since_ymd {
            let date_prefix = last_date.chars().take(10).collect::<String>();
            if date_prefix.as_str() < s_date {
                continue;
            }
        }

        let mut raw_text = if no_files {
            // Build text from ticket metadata + commit subjects/bodies + release notes WITHOUT file paths.
            let mut buf =
                format!("{tid}\n{title}\n{summary}\n{parent_tid}\n{release_targets}\n{pr_numbers}");
            let mut c_stmt = store.conn().prepare(
                "SELECT commit_sha, subject, body FROM commits WHERE ticket_id = ?1 AND is_reachable = 1",
            )?;
            for (sha, subj, body) in c_stmt
                .query_map([&tid], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?
                .flatten()
            {
                buf.push('\n');
                buf.push_str(&subj);
                buf.push('\n');
                buf.push_str(&body);
                if with_funcs {
                    buf.push('\n');
                    buf.push_str(&sha);
                }
                if let Some(ref rel_set) = cfg.release_notes_set {
                    let mut rf_stmt = store.conn().prepare(
                        "SELECT file_path FROM commit_files
                         WHERE commit_sha = ?1 AND change_type != 'D'",
                    )?;
                    for fpath in rf_stmt
                        .query_map([&sha], |r| r.get::<_, String>(0))?
                        .flatten()
                    {
                        if !cfg.is_excluded(&fpath) && rel_set.is_match(&fpath) {
                            if let Ok(Some(rel_text)) =
                                read_file_text_at_ref(cfg, store, &fpath, Some(&sha))
                            {
                                buf.push('\n');
                                for ch in rel_text.chars().take(2000) {
                                    buf.push(ch);
                                }
                            }
                        }
                    }
                }
            }
            buf
        } else {
            let mut buf = format!(
                "{tid}\n{title}\n{summary}\n{parent_tid}\n{release_targets}\n{pr_numbers}\n{search_body}"
            );
            if with_funcs {
                let mut c_stmt = store.conn().prepare(
                    "SELECT commit_sha FROM commits WHERE ticket_id = ?1 AND is_reachable = 1",
                )?;
                for sha in c_stmt
                    .query_map([&tid], |r| r.get::<_, String>(0))?
                    .flatten()
                {
                    buf.push(' ');
                    buf.push_str(&sha);
                }
            }
            buf
        };

        if with_funcs {
            let mut s_stmt = store.conn().prepare(
                "SELECT DISTINCT cs.file_path, cs.symbol_qname, cs.symbol_name
                 FROM commit_symbols cs JOIN commits c ON c.commit_sha = cs.commit_sha
                 WHERE c.ticket_id = ?1 AND c.is_reachable = 1",
            )?;
            for (fp, q, n) in s_stmt
                .query_map([&tid], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?
                .flatten()
            {
                if !cfg.is_excluded(&fp) {
                    raw_text.push('\n');
                    raw_text.push_str(&q);
                    raw_text.push(' ');
                    raw_text.push_str(&n);
                }
            }
        }

        if no_files || sha_injected.contains(&tid) {
            // Re-verify all clauses match (strips file paths for --no-files, and verifies remaining AND clauses for SHA hits).
            if !matches_clauses_fts_like(&raw_text, &exp.clauses, sha_injected.contains(&tid)) {
                continue;
            }
        }

        if !passes_word_and_not_filters(&raw_text, exp, nots) {
            continue;
        }

        out.push(TicketCand {
            ticket_id: tid,
            last_date,
            title,
            summary,
            score,
        });
    }

    match sort_kind {
        FindSortKind::Recent => out.sort_by(|a, b| {
            b.last_date
                .cmp(&a.last_date)
                .then_with(|| {
                    b.score
                        .partial_cmp(&a.score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.ticket_id.cmp(&b.ticket_id))
        }),
        FindSortKind::Relevance => out.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.last_date.cmp(&a.last_date))
                .then_with(|| a.ticket_id.cmp(&b.ticket_id))
        }),
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn run_tickets_axis(
    cfg: &CompiledConfig,
    store: &Store,
    exp: &ExpandedQuery,
    nots: &[ExpandedQuery],
    req: &FindRequest,
    since_ymd: Option<&str>,
    seen_ids: &mut HashSet<String>,
    already_shown: &mut Vec<String>,
) -> Result<FindTicketsDto, EngineError> {
    let matched = query_matching_tickets(
        cfg,
        store,
        exp,
        nots,
        since_ymd,
        req.no_files,
        req.funcs,
        req.sort,
    )?;

    let extra_hits_with_funcs = if !req.funcs {
        let with_f = query_matching_tickets(
            cfg,
            store,
            exp,
            nots,
            since_ymd,
            req.no_files,
            true,
            req.sort,
        )?;
        let cur_set: HashSet<&str> = matched.iter().map(|t| t.ticket_id.as_str()).collect();
        with_f
            .iter()
            .filter(|t| !cur_set.contains(t.ticket_id.as_str()))
            .count()
    } else {
        0
    };

    let total_hits = matched.len();
    let list_limit = req.limit.unwrap_or(cfg.raw.limits.default_list_limit);
    let q_terms = collect_all_query_terms(exp);

    let mut shown = Vec::new();
    let mut rem_all = Vec::new();

    for cand in matched {
        if seen_ids.contains(&cand.ticket_id) {
            already_shown.push(cand.ticket_id);
            continue;
        }
        if shown.len() < list_limit {
            seen_ids.insert(cand.ticket_id.clone());
            let title_trim = cand.title.trim();
            let sum_trim = cand.summary.trim();
            let summary_opt = if sum_trim.is_empty()
                || sum_trim == title_trim
                || title_trim.contains(sum_trim)
                || sum_trim.contains(title_trim)
            {
                None
            } else {
                let single = sum_trim.split_whitespace().collect::<Vec<_>>().join(" ");
                let capped = if req.full {
                    single
                } else {
                    single.chars().take(80).collect()
                };
                Some(capped)
            };
            let highlights = pick_ticket_highlights(cfg, store, &cand.ticket_id, &q_terms)?;
            shown.push(FindTicketRowDto {
                ticket_id: cand.ticket_id,
                last_date: cand.last_date,
                title: cand.title,
                summary_opt,
                highlights,
            });
        } else {
            rem_all.push(cand.ticket_id);
        }
    }

    let remaining_count = rem_all.len();
    let tail_cap = if req.all {
        usize::MAX
    } else {
        cfg.raw.limits.tail_ids_limit
    };
    let remaining_truncated = remaining_count > tail_cap;
    let remaining_ids = rem_all.into_iter().take(tail_cap).collect();

    Ok(FindTicketsDto {
        total_hits,
        shown,
        remaining_count,
        remaining_ids,
        remaining_truncated,
        extra_hits_with_funcs,
    })
}

fn pick_ticket_highlights(
    cfg: &CompiledConfig,
    store: &Store,
    ticket_id: &str,
    q_terms: &[String],
) -> Result<Vec<String>, EngineError> {
    let mut stmt = store.conn().prepare(
        "SELECT cs.file_path, cs.symbol_qname, SUM(cs.added_lines + cs.deleted_lines) AS loc
         FROM commit_symbols cs
         JOIN commits c ON c.commit_sha = cs.commit_sha
         WHERE c.ticket_id = ?1 AND c.is_reachable = 1
         GROUP BY cs.file_path, cs.symbol_qname
         ORDER BY loc DESC, cs.symbol_qname ASC",
    )?;
    let sym_rows: Vec<(String, String, i64)> = stmt
        .query_map([ticket_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<Vec<_>, _>>()?;

    let mut ranked: Vec<(u8, i64, String)> = Vec::new();
    for (fp, qname, loc) in sym_rows {
        if cfg.is_excluded(&fp) {
            continue;
        }
        let is_test = super::classify_role(cfg, &fp).as_deref() == Some("test");
        let q_low = qname.to_ascii_lowercase();
        let term_hit = q_terms
            .iter()
            .any(|t| !t.is_empty() && q_low.contains(&t.to_ascii_lowercase()));
        let prio = if !is_test && term_hit {
            0u8
        } else if !is_test {
            1u8
        } else if term_hit {
            2u8
        } else {
            3u8
        };
        ranked.push((prio, loc, qname));
    }
    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    let mut highlights: Vec<String> = Vec::new();
    for (_, _, q) in ranked {
        if !highlights.contains(&q) {
            highlights.push(q);
            if highlights.len() >= 2 {
                break;
            }
        }
    }

    if highlights.is_empty() {
        let mut f_stmt = store.conn().prepare(
            "SELECT DISTINCT cf.file_path
             FROM commit_files cf
             JOIN commits c ON c.commit_sha = cf.commit_sha
             WHERE c.ticket_id = ?1 AND c.is_reachable = 1
             ORDER BY cf.file_path ASC",
        )?;
        for fp in f_stmt
            .query_map([ticket_id], |r| r.get::<_, String>(0))?
            .flatten()
        {
            if !cfg.is_excluded(&fp) {
                highlights.push(cfg.strip_display_prefix(&fp));
                if highlights.len() >= 3 {
                    break;
                }
            }
        }
    }
    Ok(highlights)
}

fn run_tickets_agg(
    cfg: &CompiledConfig,
    store: &Store,
    exp: &ExpandedQuery,
    nots: &[ExpandedQuery],
    req: &FindRequest,
    since_ymd: Option<&str>,
) -> Result<FindTicketsAggDto, EngineError> {
    let matched = query_matching_tickets(
        cfg,
        store,
        exp,
        nots,
        since_ymd,
        req.no_files,
        req.funcs,
        req.sort,
    )?;
    let total_tickets = matched.len();
    if matched.is_empty() {
        return Ok(FindTicketsAggDto {
            total_tickets: 0,
            top_files: Vec::new(),
            top_funcs: Vec::new(),
            top_tables: Vec::new(),
            co_file_pairs: Vec::new(),
        });
    }

    let tids: Vec<&str> = matched.iter().map(|t| t.ticket_id.as_str()).collect();
    let mut file_tickets: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut ticket_files: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut func_tickets: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut table_tickets: HashMap<String, BTreeSet<String>> = HashMap::new();

    for chunk in tids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");

        let f_sql = format!(
            "SELECT c.ticket_id, cf.file_path
             FROM commit_files cf
             JOIN commits c ON c.commit_sha = cf.commit_sha
             WHERE c.is_reachable = 1 AND c.ticket_id IN ({placeholders})"
        );
        let mut f_stmt = store.conn().prepare(&f_sql)?;
        for (tid, fp) in f_stmt
            .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .flatten()
        {
            if !cfg.is_excluded(&fp) {
                let disp = cfg.strip_display_prefix(&fp);
                file_tickets
                    .entry(disp.clone())
                    .or_default()
                    .insert(tid.clone());
                ticket_files.entry(tid).or_default().insert(disp);
            }
        }

        let s_sql = format!(
            "SELECT c.ticket_id, cs.file_path, cs.symbol_qname
             FROM commit_symbols cs
             JOIN commits c ON c.commit_sha = cs.commit_sha
             WHERE c.is_reachable = 1 AND c.ticket_id IN ({placeholders})"
        );
        let mut s_stmt = store.conn().prepare(&s_sql)?;
        for (tid, fp, qname) in s_stmt
            .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .flatten()
        {
            if !cfg.is_excluded(&fp) {
                func_tickets.entry(qname).or_default().insert(tid);
            }
        }

        let d_sql = format!(
            "SELECT ticket_id, table_name, source_path
             FROM ddl_events
             WHERE ticket_id IN ({placeholders})"
        );
        let mut d_stmt = store.conn().prepare(&d_sql)?;
        for (tid, tname, sp) in d_stmt
            .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .flatten()
        {
            if !cfg.is_excluded(&sp) {
                table_tickets.entry(tname).or_default().insert(tid);
            }
        }
    }

    let mut pair_tickets: HashMap<(String, String), BTreeSet<String>> = HashMap::new();
    for (tid, files) in ticket_files {
        let sorted: Vec<String> = files.into_iter().take(25).collect();
        for i in 0..sorted.len() {
            for j in (i + 1)..sorted.len() {
                pair_tickets
                    .entry((sorted[i].clone(), sorted[j].clone()))
                    .or_default()
                    .insert(tid.clone());
            }
        }
    }

    Ok(FindTicketsAggDto {
        total_tickets,
        top_files: rank_agg_map(file_tickets, 10),
        top_funcs: rank_agg_map(func_tickets, 10),
        top_tables: rank_agg_map(table_tickets, 10),
        co_file_pairs: rank_agg_pairs(pair_tickets, 5),
    })
}

fn rank_agg_map(map: HashMap<String, BTreeSet<String>>, limit: usize) -> Vec<FindAggItemDto> {
    let mut items: Vec<(String, usize, Vec<String>)> = map
        .into_iter()
        .map(|(k, tids)| {
            let cnt = tids.len();
            let sample: Vec<String> = tids.into_iter().take(3).collect();
            (k, cnt, sample)
        })
        .collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    items
        .into_iter()
        .take(limit)
        .map(|(name, ticket_count, sample_tickets)| FindAggItemDto {
            name,
            ticket_count,
            sample_tickets,
        })
        .collect()
}

fn rank_agg_pairs(
    map: HashMap<(String, String), BTreeSet<String>>,
    limit: usize,
) -> Vec<FindAggPairDto> {
    let mut items: Vec<(String, String, usize, Vec<String>)> = map
        .into_iter()
        .map(|((fa, fb), tids)| {
            let cnt = tids.len();
            let sample: Vec<String> = tids.into_iter().take(3).collect();
            (fa, fb, cnt, sample)
        })
        .collect();
    items.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    items
        .into_iter()
        .take(limit)
        .map(
            |(file_a, file_b, co_tickets, sample_tickets)| FindAggPairDto {
                file_a,
                file_b,
                co_tickets,
                sample_tickets,
            },
        )
        .collect()
}

fn enclosing_symbol_for_line(syms: &[BlobSymbol], line_no: i64) -> String {
    syms.iter()
        .filter(|s| {
            matches!(s.kind, SymbolKind::Callable | SymbolKind::Container)
                && s.start_line <= line_no
                && line_no <= s.end_line
        })
        .min_by_key(|s| {
            let kind_prio = if s.kind == SymbolKind::Callable {
                0u8
            } else {
                1u8
            };
            (s.end_line - s.start_line, kind_prio)
        })
        .map(|s| s.symbol_qname.clone())
        .unwrap_or_else(|| "top-level".to_string())
}

fn build_remaining(
    rem_all: Vec<String>,
    req: &FindRequest,
    cfg: &CompiledConfig,
) -> (usize, Vec<String>, bool) {
    let remaining_count = rem_all.len();
    let tail_cap = if req.all {
        usize::MAX
    } else {
        cfg.raw.limits.tail_ids_limit
    };
    let remaining_truncated = remaining_count > tail_cap;
    let remaining_ids = rem_all.into_iter().take(tail_cap).collect();
    (remaining_count, remaining_ids, remaining_truncated)
}

fn is_indexable_ident(term: &str) -> bool {
    let mut chars = term.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && code_intel::is_significant_ident(term)
}

fn clause_is_indexable(cl: &AndClause) -> bool {
    !cl.alts.is_empty() && cl.alts.iter().all(|a| is_indexable_ident(&a.term))
}

fn line_matches_refs_query(
    line: &str,
    path_ctx: &str,
    enclosing_sym: &str,
    clauses: &[AndClause],
    nots: &[ExpandedQuery],
    case_sensitive: bool,
    force_wb: bool,
) -> bool {
    if clauses.is_empty() {
        return false;
    }
    let enclosing_ctx = if enclosing_sym == "top-level" {
        ""
    } else {
        enclosing_sym
    };
    let multi_clause = clauses.len() > 1;
    let mut any_on_line = false;
    for cl in clauses {
        let on_line = cl
            .alts
            .iter()
            .any(|alt| alt_matches_text(line, alt, case_sensitive, force_wb));
        if on_line {
            any_on_line = true;
            continue;
        }
        if !multi_clause {
            return false;
        }
        let on_path = cl
            .alts
            .iter()
            .any(|alt| alt_matches_text(path_ctx, alt, case_sensitive, force_wb));
        let on_enc = !enclosing_ctx.is_empty()
            && cl
                .alts
                .iter()
                .any(|alt| alt_matches_text(enclosing_ctx, alt, case_sensitive, force_wb));
        if !on_path && !on_enc {
            return false;
        }
    }
    if !any_on_line {
        return false;
    }
    if !nots.is_empty() {
        let combined = format!("{path_ctx} {enclosing_ctx} {line}");
        if matches_any_not(&combined, nots, case_sensitive) {
            return false;
        }
    }
    true
}

fn candidate_files_for_indexable_clause(
    cfg: &CompiledConfig,
    store: &Store,
    cl: &AndClause,
    multi_clause: bool,
    case_sensitive: bool,
    force_wb: bool,
    worktree_cache: Option<&Vec<(String, String)>>,
) -> Result<HashMap<String, String>, EngineError> {
    let mut files: HashMap<String, String> = HashMap::new();
    let mut stmt_exact = store.conn().prepare_cached(
        "SELECT DISTINCT w.file_path, w.blob_sha
         FROM blob_refs r
         JOIN worktree_stat_cache w ON w.blob_sha = r.blob_sha
         WHERE r.target_name = ?1",
    )?;
    let mut stmt_lower = store.conn().prepare_cached(
        "SELECT DISTINCT w.file_path, w.blob_sha
         FROM blob_refs r
         JOIN worktree_stat_cache w ON w.blob_sha = r.blob_sha
         WHERE r.target_lower = ?1",
    )?;

    for alt in &cl.alts {
        let eff_cs = case_sensitive && !alt.is_alias;
        let rows = if eff_cs {
            stmt_exact
                .query_map([&alt.term], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .flatten()
                .collect::<Vec<_>>()
        } else {
            let low = alt.term.to_ascii_lowercase();
            stmt_lower
                .query_map([&low], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .flatten()
                .collect::<Vec<_>>()
        };
        for (fp, sha) in rows {
            if !cfg.is_excluded(&fp) {
                files.entry(fp).or_insert(sha);
            }
        }
    }

    if multi_clause {
        if let Some(wc) = worktree_cache {
            for (fp, sha) in wc {
                if cfg.is_excluded(fp) || files.contains_key(fp) {
                    continue;
                }
                let disp = cfg.strip_display_prefix(fp);
                let matched = cl.alts.iter().any(|alt| {
                    alt_matches_text(fp, alt, case_sensitive, force_wb)
                        || alt_matches_text(&disp, alt, case_sensitive, force_wb)
                });
                if matched {
                    files.insert(fp.clone(), sha.clone());
                }
            }
        }
        let mut stmt_sym = store.conn().prepare_cached(
            "SELECT w.file_path, w.blob_sha, bs.symbol_qname, bs.symbol_name
             FROM blob_symbols bs
             JOIN worktree_stat_cache w ON w.blob_sha = bs.blob_sha
             WHERE LOWER(bs.symbol_qname) LIKE ?1 OR LOWER(bs.symbol_name) LIKE ?1",
        )?;
        for alt in &cl.alts {
            let pat = format!("%{}%", alt.term.to_ascii_lowercase());
            for (fp, sha, sqn, sn) in stmt_sym
                .query_map([&pat], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?
                .flatten()
            {
                if cfg.is_excluded(&fp) || files.contains_key(&fp) {
                    continue;
                }
                if alt_matches_text(&sqn, alt, case_sensitive, force_wb)
                    || alt_matches_text(&sn, alt, case_sensitive, force_wb)
                {
                    files.insert(fp, sha);
                }
            }
        }
    }

    Ok(files)
}

#[allow(clippy::too_many_arguments)]
fn run_refs_axis(
    cfg: &CompiledConfig,
    store: &Store,
    sync_in_progress: bool,
    exp: &ExpandedQuery,
    nots: &[ExpandedQuery],
    req: &FindRequest,
    seen_ids: &mut HashSet<String>,
    already_shown: &mut Vec<String>,
) -> Result<FindRefsDto, EngineError> {
    let force_wb = !req.part;
    let case_sensitive = !req.ignore_case;

    #[derive(Clone)]
    struct RawRefHit {
        display_path: String,
        line_no: i64,
        enclosing: String,
        line_text: String,
    }

    let mut raw_hits: Vec<RawRefHit> = Vec::new();
    let has_indexable_clause = exp.clauses.iter().any(clause_is_indexable);
    let can_use_fast_a = req.git_ref.is_none()
        && !req.part
        && !sync_in_progress
        && exp.clauses.len() == 1
        && clause_is_indexable(&exp.clauses[0])
        && nots.is_empty()
        && !req.lines;
    let can_use_fast_b = req.git_ref.is_none()
        && !req.part
        && !sync_in_progress
        && !can_use_fast_a
        && has_indexable_clause;

    if let Some(ref rev) = req.git_ref {
        for (rel, blob_sha) in list_git_tree_blobs(cfg, rev)? {
            if cfg.is_excluded(&rel) {
                continue;
            }
            let Ok(bytes) = read_git_blob_bytes_by_sha(cfg, store, &rel, &blob_sha) else {
                continue;
            };
            if code_intel::is_probably_binary(&bytes) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let mut cand_lines: Vec<(i64, String)> = Vec::new();
            for (idx, line) in text.lines().enumerate() {
                let any_line = exp.clauses.iter().any(|cl| {
                    cl.alts
                        .iter()
                        .any(|alt| alt_matches_text(line, alt, case_sensitive, force_wb))
                });
                if any_line {
                    cand_lines.push((idx as i64 + 1, line.to_string()));
                }
            }
            if cand_lines.is_empty() {
                continue;
            }
            let symbols = resolve_git_blob_by_sha_ro(cfg, store, &rel, &blob_sha)
                .map(|p| p.symbols)
                .unwrap_or_default();
            let disp = cfg.strip_display_prefix(&rel);
            let path_ctx = format!("{rel} {disp}");
            for (line_no, raw_line) in cand_lines {
                let enc = enclosing_symbol_for_line(&symbols, line_no);
                if line_matches_refs_query(
                    &raw_line,
                    &path_ctx,
                    &enc,
                    &exp.clauses,
                    nots,
                    case_sensitive,
                    force_wb,
                ) {
                    raw_hits.push(RawRefHit {
                        display_path: disp.clone(),
                        line_no,
                        enclosing: enc,
                        line_text: raw_line.trim().to_string(),
                    });
                }
            }
        }
    } else if can_use_fast_a {
        #[derive(Clone)]
        struct FastAHit {
            rel_path: String,
            display_path: String,
            line_no: i64,
            enclosing: String,
        }

        let mut stmt_exact = store.conn().prepare_cached(
            "SELECT w.file_path, r.line_no, r.enclosing_qname
             FROM blob_refs r
             JOIN worktree_stat_cache w ON w.blob_sha = r.blob_sha
             WHERE r.target_name = ?1",
        )?;
        let mut stmt_lower = store.conn().prepare_cached(
            "SELECT w.file_path, r.line_no, r.enclosing_qname
             FROM blob_refs r
             JOIN worktree_stat_cache w ON w.blob_sha = r.blob_sha
             WHERE r.target_lower = ?1",
        )?;

        let mut fast_hits: Vec<FastAHit> = Vec::new();
        for alt in &exp.clauses[0].alts {
            let eff_cs = case_sensitive && !alt.is_alias;
            let rows = if eff_cs {
                stmt_exact
                    .query_map([&alt.term], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    })?
                    .flatten()
                    .collect::<Vec<_>>()
            } else {
                let low = alt.term.to_ascii_lowercase();
                stmt_lower
                    .query_map([&low], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    })?
                    .flatten()
                    .collect::<Vec<_>>()
            };
            for (rel_path, line_no, enc) in rows {
                if cfg.is_excluded(&rel_path) {
                    continue;
                }
                let display_path = cfg.strip_display_prefix(&rel_path);
                let enclosing = if enc.is_empty() {
                    "top-level".to_string()
                } else {
                    enc
                };
                fast_hits.push(FastAHit {
                    rel_path,
                    display_path,
                    line_no,
                    enclosing,
                });
            }
        }
        fast_hits.sort_by(|a, b| {
            a.display_path
                .cmp(&b.display_path)
                .then_with(|| a.line_no.cmp(&b.line_no))
                .then_with(|| a.rel_path.cmp(&b.rel_path))
        });
        fast_hits.dedup_by(|a, b| a.display_path == b.display_path && a.line_no == b.line_no);

        if fast_hits.len() <= 15 {
            let mut file_lines_cache: HashMap<String, Vec<String>> = HashMap::new();
            for fh in &fast_hits {
                if !file_lines_cache.contains_key(&fh.rel_path) {
                    let lines_vec = match code_intel::safe_resolve_worktree_path(cfg, &fh.rel_path)
                        .and_then(|(_, abs)| std::fs::read(&abs).ok())
                    {
                        Some(bytes) if !code_intel::is_probably_binary(&bytes) => {
                            String::from_utf8_lossy(&bytes)
                                .lines()
                                .map(|l| l.trim().to_string())
                                .collect()
                        }
                        _ => Vec::new(),
                    };
                    file_lines_cache.insert(fh.rel_path.clone(), lines_vec);
                }
            }
            for fh in fast_hits {
                let line_text = file_lines_cache
                    .get(&fh.rel_path)
                    .and_then(|ls| {
                        let idx = usize::try_from(fh.line_no.saturating_sub(1)).ok()?;
                        ls.get(idx).cloned()
                    })
                    .unwrap_or_default();
                raw_hits.push(RawRefHit {
                    display_path: fh.display_path,
                    line_no: fh.line_no,
                    enclosing: fh.enclosing,
                    line_text,
                });
            }
        } else {
            for fh in fast_hits {
                raw_hits.push(RawRefHit {
                    display_path: fh.display_path,
                    line_no: fh.line_no,
                    enclosing: fh.enclosing,
                    line_text: String::new(),
                });
            }
        }
    } else if can_use_fast_b {
        let multi_clause = exp.clauses.len() > 1;
        let worktree_cache: Option<Vec<(String, String)>> = if multi_clause {
            let mut stmt = store
                .conn()
                .prepare("SELECT file_path, blob_sha FROM worktree_stat_cache")?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .flatten()
                .collect::<Vec<_>>();
            Some(rows)
        } else {
            None
        };

        let mut intersected: Option<HashMap<String, String>> = None;
        for cl in &exp.clauses {
            if !clause_is_indexable(cl) {
                continue;
            }
            let cand = candidate_files_for_indexable_clause(
                cfg,
                store,
                cl,
                multi_clause,
                case_sensitive,
                force_wb,
                worktree_cache.as_ref(),
            )?;
            intersected = Some(match intersected {
                None => cand,
                Some(mut prev) => {
                    prev.retain(|fp, _| cand.contains_key(fp));
                    prev
                }
            });
        }

        let mut cand_list: Vec<(String, String)> =
            intersected.unwrap_or_default().into_iter().collect();
        cand_list.sort_by(|a, b| a.0.cmp(&b.0));

        let mut stmt_syms = store.conn().prepare_cached(
            "SELECT symbol_qname, symbol_name, kind, start_line, doc_start_line, end_line,
                    signature, norm_ast_hash
             FROM blob_symbols
             WHERE blob_sha = ?1
             ORDER BY start_line ASC",
        )?;

        for (rel_path, blob_sha) in cand_list {
            if cfg.is_excluded(&rel_path) {
                continue;
            }
            let Some((_, abs)) = code_intel::safe_resolve_worktree_path(cfg, &rel_path) else {
                continue;
            };
            let Ok(bytes) = std::fs::read(&abs) else {
                continue;
            };
            if code_intel::is_probably_binary(&bytes) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let mut cand_lines: Vec<(i64, String)> = Vec::new();
            for (idx, line) in text.lines().enumerate() {
                let any_line = exp.clauses.iter().any(|cl| {
                    cl.alts
                        .iter()
                        .any(|alt| alt_matches_text(line, alt, case_sensitive, force_wb))
                });
                if any_line {
                    cand_lines.push((idx as i64 + 1, line.to_string()));
                }
            }
            if cand_lines.is_empty() {
                continue;
            }
            let symbols: Vec<BlobSymbol> = stmt_syms
                .query_map([&blob_sha], |r| {
                    Ok(BlobSymbol {
                        symbol_qname: r.get(0)?,
                        symbol_name: r.get(1)?,
                        kind: SymbolKind::from_db(&r.get::<_, String>(2)?),
                        start_line: r.get(3)?,
                        doc_start_line: r.get(4)?,
                        end_line: r.get(5)?,
                        signature: r.get(6)?,
                        norm_ast_hash: r.get(7)?,
                    })
                })?
                .flatten()
                .collect();
            let disp = cfg.strip_display_prefix(&rel_path);
            let path_ctx = format!("{rel_path} {disp}");
            for (line_no, raw_line) in cand_lines {
                let enc = enclosing_symbol_for_line(&symbols, line_no);
                if line_matches_refs_query(
                    &raw_line,
                    &path_ctx,
                    &enc,
                    &exp.clauses,
                    nots,
                    case_sensitive,
                    force_wb,
                ) {
                    raw_hits.push(RawRefHit {
                        display_path: disp.clone(),
                        line_no,
                        enclosing: enc,
                        line_text: raw_line.trim().to_string(),
                    });
                }
            }
        }
    } else {
        for entry in walk_worktree_entries(cfg)? {
            if cfg.is_excluded(&entry.rel_path) {
                continue;
            }
            let Ok(bytes) = std::fs::read(&entry.abs_path) else {
                continue;
            };
            if code_intel::is_probably_binary(&bytes) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let mut cand_lines: Vec<(i64, String)> = Vec::new();
            for (idx, line) in text.lines().enumerate() {
                let any_line = exp.clauses.iter().any(|cl| {
                    cl.alts
                        .iter()
                        .any(|alt| alt_matches_text(line, alt, case_sensitive, force_wb))
                });
                if any_line {
                    cand_lines.push((idx as i64 + 1, line.to_string()));
                }
            }
            if cand_lines.is_empty() {
                continue;
            }
            let symbols = resolve_parsed_at_ref_ro(cfg, store, &entry.rel_path, None)
                .ok()
                .flatten()
                .map(|p| p.symbols)
                .unwrap_or_default();
            let disp = cfg.strip_display_prefix(&entry.rel_path);
            let path_ctx = format!("{} {disp}", entry.rel_path);
            for (line_no, raw_line) in cand_lines {
                let enc = enclosing_symbol_for_line(&symbols, line_no);
                if line_matches_refs_query(
                    &raw_line,
                    &path_ctx,
                    &enc,
                    &exp.clauses,
                    nots,
                    case_sensitive,
                    force_wb,
                ) {
                    raw_hits.push(RawRefHit {
                        display_path: disp.clone(),
                        line_no,
                        enclosing: enc,
                        line_text: raw_line.trim().to_string(),
                    });
                }
            }
        }
    }

    raw_hits.sort_by(|a, b| {
        a.display_path
            .cmp(&b.display_path)
            .then_with(|| a.line_no.cmp(&b.line_no))
    });
    raw_hits.dedup_by(|a, b| a.display_path == b.display_path && a.line_no == b.line_no);

    let total_hits = raw_hits.len();
    let stage = if total_hits <= 15 || req.lines {
        "lines"
    } else if total_hits <= 150 {
        "locs"
    } else {
        "counts"
    };

    if stage == "lines" {
        let cap = req.limit.unwrap_or(if req.all || total_hits <= 15 {
            usize::MAX
        } else {
            cfg.raw.limits.default_list_limit
        });
        let mut line_hits = Vec::new();
        let mut rem_all = Vec::new();
        for h in raw_hits {
            let id_key = format!("{}:{}", h.display_path, h.line_no);
            if seen_ids.contains(&id_key) {
                already_shown.push(id_key);
                continue;
            }
            if line_hits.len() < cap {
                seen_ids.insert(id_key);
                line_hits.push(FindRefLineDto {
                    display_path: h.display_path,
                    line_no: h.line_no,
                    enclosing_symbol: h.enclosing,
                    line_text: h.line_text,
                });
            } else {
                rem_all.push(id_key);
            }
        }
        let (remaining_count, remaining_ids, remaining_truncated) =
            build_remaining(rem_all, req, cfg);
        return Ok(FindRefsDto {
            total_hits,
            stage: stage.to_string(),
            line_hits,
            file_groups: Vec::new(),
            remaining_count,
            remaining_ids,
            remaining_truncated,
        });
    }

    let mut dup_by_file: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_file: BTreeMap<String, BTreeMap<String, Vec<i64>>> = BTreeMap::new();
    for h in raw_hits {
        let id_key = format!("{}:{}", h.display_path, h.line_no);
        if seen_ids.contains(&id_key) {
            *dup_by_file.entry(h.display_path).or_default() += 1;
            continue;
        }
        by_file
            .entry(h.display_path)
            .or_default()
            .entry(h.enclosing)
            .or_default()
            .push(h.line_no);
    }
    for (dp, cnt) in dup_by_file {
        already_shown.push(format!("{dp}({cnt})"));
    }

    let all_groups: Vec<FindRefFileGroupDto> = by_file
        .into_iter()
        .map(|(display_path, funcs)| {
            let mut entries: Vec<FindRefFuncLocsDto> = funcs
                .into_iter()
                .map(|(func, mut lines)| {
                    lines.sort();
                    lines.dedup();
                    let count = lines.len();
                    FindRefFuncLocsDto { func, lines, count }
                })
                .collect();
            if stage == "counts" {
                entries.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.func.cmp(&b.func)));
            }
            FindRefFileGroupDto {
                display_path,
                func_entries: entries,
            }
        })
        .collect();

    let file_cap = req.limit.unwrap_or(if req.all { usize::MAX } else { 100 });
    let mut file_groups = Vec::new();
    let mut rem_all = Vec::new();
    for (idx, mut fg) in all_groups.into_iter().enumerate() {
        if idx < file_cap {
            for fe in &mut fg.func_entries {
                for ln in &fe.lines {
                    seen_ids.insert(format!("{}:{ln}", fg.display_path));
                }
                if stage == "counts" {
                    fe.lines.clear();
                }
            }
            file_groups.push(fg);
        } else {
            rem_all.push(fg.display_path);
        }
    }
    let (remaining_count, remaining_ids, remaining_truncated) = build_remaining(rem_all, req, cfg);

    Ok(FindRefsDto {
        total_hits,
        stage: stage.to_string(),
        line_hits: Vec::new(),
        file_groups,
        remaining_count,
        remaining_ids,
        remaining_truncated,
    })
}

fn run_symbols_axis(
    cfg: &CompiledConfig,
    store: &Store,
    exp: &ExpandedQuery,
    nots: &[ExpandedQuery],
    req: &FindRequest,
    seen_ids: &mut HashSet<String>,
    already_shown: &mut Vec<String>,
) -> Result<FindSymbolsDto, EngineError> {
    let mut syms: Vec<(String, BlobSymbol)> = Vec::new();
    if let Some(ref rev) = req.git_ref {
        for (rel, blob_sha) in list_git_tree_blobs(cfg, rev)? {
            if !code_intel::is_source_code_for_diff(cfg, &rel) || cfg.is_excluded(&rel) {
                continue;
            }
            if let Ok(parsed) = resolve_git_blob_by_sha_ro(cfg, store, &rel, &blob_sha) {
                for s in parsed.symbols {
                    syms.push((rel.clone(), s));
                }
            }
        }
    } else {
        let mut stmt = store.conn().prepare(
            "SELECT w.file_path, bs.symbol_qname, bs.symbol_name, bs.kind, bs.start_line,
                    bs.doc_start_line, bs.end_line, bs.signature, bs.norm_ast_hash
             FROM worktree_stat_cache w
             JOIN blob_symbols bs ON bs.blob_sha = w.blob_sha
             ORDER BY w.file_path ASC, bs.start_line ASC",
        )?;
        for (fp, s) in stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    BlobSymbol {
                        symbol_qname: r.get(1)?,
                        symbol_name: r.get(2)?,
                        kind: SymbolKind::from_db(&r.get::<_, String>(3)?),
                        start_line: r.get(4)?,
                        doc_start_line: r.get(5)?,
                        end_line: r.get(6)?,
                        signature: r.get(7)?,
                        norm_ast_hash: r.get(8)?,
                    },
                ))
            })?
            .flatten()
        {
            if !cfg.is_excluded(&fp) {
                syms.push((fp, s));
            }
        }
    }

    let case_sensitive = !req.ignore_case;
    let force_wb = !req.part;
    let mut matched = Vec::new();
    for (fp, s) in syms {
        let hay = format!("{fp} {} {} {}", s.symbol_qname, s.symbol_name, s.signature);
        if matches_all_clauses(&hay, &exp.clauses, case_sensitive, force_wb)
            && !matches_any_not(&hay, nots, case_sensitive)
        {
            let disp = cfg.strip_display_prefix(&fp);
            let role_badge = super::classify_role(cfg, &fp).unwrap_or_else(|| "core".to_string());
            matched.push(FindSymbolRowDto {
                role_badge,
                kind: s.kind.as_str().to_string(),
                display_path: disp,
                start_line: s.start_line,
                end_line: s.end_line,
                symbol_qname: s.symbol_qname,
                signature: s.signature,
            });
        }
    }

    let total_hits = matched.len();
    let cap = req.limit.unwrap_or(if req.all {
        usize::MAX
    } else {
        cfg.raw.limits.default_list_limit
    });
    let mut shown = Vec::new();
    let mut rem_all = Vec::new();
    for row in matched {
        let id_key = format!("{}::{}", row.display_path, row.symbol_qname);
        if seen_ids.contains(&id_key) {
            already_shown.push(id_key);
            continue;
        }
        if shown.len() < cap {
            seen_ids.insert(id_key);
            shown.push(row);
        } else {
            rem_all.push(id_key);
        }
    }
    let (remaining_count, remaining_ids, remaining_truncated) = build_remaining(rem_all, req, cfg);

    Ok(FindSymbolsDto {
        total_hits,
        shown,
        remaining_count,
        remaining_ids,
        remaining_truncated,
    })
}

fn run_db_axis(
    cfg: &CompiledConfig,
    store: &Store,
    exp: &ExpandedQuery,
    nots: &[ExpandedQuery],
    req: &FindRequest,
    seen_ids: &mut HashSet<String>,
    already_shown: &mut Vec<String>,
) -> Result<FindDbDto, EngineError> {
    let db_status = store
        .get_meta("db_status")?
        .unwrap_or_else(|| "not_configured".to_string());
    let db_offline_warning =
        db_status.starts_with("ddl_fallback") || db_status.starts_with("partial_live");

    let mut tbl_scores: HashMap<String, f64> = HashMap::new();
    let mut matched_cols_by_tbl: HashMap<String, BTreeSet<String>> = HashMap::new();

    for (eid, s) in fts_query_entity_scores(store, "entity_kind = 'db_table'", exp, None, None)? {
        *tbl_scores.entry(eid).or_insert(0.0) += s;
    }
    for (eid, s) in fts_query_entity_scores(store, "entity_kind = 'db_col'", exp, None, None)? {
        if let Some((t, c)) = eid.split_once('.') {
            *tbl_scores.entry(t.to_string()).or_insert(0.0) += s;
            matched_cols_by_tbl
                .entry(t.to_string())
                .or_default()
                .insert(c.to_string());
        }
    }

    // If `--part`, also check raw substring match across all db_tables/db_columns
    if req.part {
        let mut t_stmt = store
            .conn()
            .prepare("SELECT table_name, table_comment FROM db_tables")?;
        for (tname, cmt) in t_stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .flatten()
        {
            let mut col_stmt = store.conn().prepare(
                "SELECT column_name, column_comment FROM db_columns WHERE table_name = ?1",
            )?;
            let mut raw = format!("{tname}\n{cmt}");
            for (cname, ccmt) in col_stmt
                .query_map([&tname], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .flatten()
            {
                raw.push('\n');
                raw.push_str(&cname);
                raw.push(' ');
                raw.push_str(&ccmt);
                if matches_all_clauses(&cname, &exp.clauses, false, false) {
                    matched_cols_by_tbl
                        .entry(tname.clone())
                        .or_default()
                        .insert(cname);
                }
            }
            if matches_all_clauses(&raw, &exp.clauses, false, false) {
                tbl_scores.entry(tname).or_insert(0.5);
            }
        }
    }

    let mut ranked: Vec<(String, f64)> = tbl_scores.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut rows = Vec::new();
    for (tname, _) in ranked {
        let Ok((role_label, source_state, comment, ref_file_count)) = store.conn().query_row(
            "SELECT role_label, source_state, table_comment, ref_file_count FROM db_tables WHERE table_name = ?1",
            [&tname],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?)),
        ) else {
            continue;
        };
        let mut c_stmt = store.conn().prepare(
            "SELECT column_name, column_comment FROM db_columns WHERE table_name = ?1 ORDER BY ordinal_pos ASC",
        )?;
        let mut raw = format!("{tname}\n{comment}");
        for (cn, cc) in c_stmt
            .query_map([&tname], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .flatten()
        {
            raw.push('\n');
            raw.push_str(&cn);
            raw.push(' ');
            raw.push_str(&cc);
        }
        if !passes_word_and_not_filters(&raw, exp, nots) {
            continue;
        }
        let matched_cols = matched_cols_by_tbl
            .remove(&tname)
            .map(|s| s.into_iter().collect())
            .unwrap_or_default();
        rows.push(FindDbRowDto {
            table_name: tname,
            role_label,
            source_state,
            matched_cols,
            ref_file_count,
        });
    }

    let total_hits = rows.len();
    let cap = req.limit.unwrap_or(if req.all {
        usize::MAX
    } else {
        cfg.raw.limits.default_list_limit
    });
    let mut shown = Vec::new();
    let mut rem_all = Vec::new();
    for row in rows {
        if seen_ids.contains(&row.table_name) {
            already_shown.push(row.table_name);
            continue;
        }
        if shown.len() < cap {
            seen_ids.insert(row.table_name.clone());
            shown.push(row);
        } else {
            rem_all.push(row.table_name);
        }
    }
    let (remaining_count, remaining_ids, remaining_truncated) = build_remaining(rem_all, req, cfg);
    Ok(FindDbDto {
        total_hits,
        db_offline_warning,
        shown,
        remaining_count,
        remaining_ids,
        remaining_truncated,
    })
}

fn run_docs_axis(
    cfg: &CompiledConfig,
    store: &Store,
    exp: &ExpandedQuery,
    nots: &[ExpandedQuery],
    req: &FindRequest,
    seen_ids: &mut HashSet<String>,
    already_shown: &mut Vec<String>,
) -> Result<FindDocsDto, EngineError> {
    let mut candidate_rows: Vec<(String, String, String, String, i64, i64, String)> = Vec::new();
    if let Some(ref rev) = req.git_ref {
        let mut secs = super::load_doc_sections_at_ref(cfg, store, rev)?;
        secs.sort_by(|a, b| {
            a.file_path
                .cmp(&b.file_path)
                .then_with(|| a.start_line.cmp(&b.start_line))
                .then_with(|| a.section_id.cmp(&b.section_id))
        });
        for sec in secs {
            candidate_rows.push((
                sec.section_id,
                sec.doc_name,
                sec.file_path,
                sec.heading_path,
                sec.start_line,
                sec.end_line,
                sec.body_text,
            ));
        }
    } else {
        let scores = fts_query_entity_scores(store, "entity_kind = 'doc'", exp, None, None)?;
        let mut ranked: Vec<(String, f64)> = scores.into_iter().collect();
        ranked.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });

        for (sid, _) in ranked {
            let Ok((doc_name, file_path, heading_path, start_line, end_line, body_text)) =
                store.conn().query_row(
                    "SELECT doc_name, file_path, heading_path, start_line, end_line, body_text
                     FROM doc_sections WHERE section_id = ?1",
                    [&sid],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, String>(5)?,
                        ))
                    },
                )
            else {
                continue;
            };
            candidate_rows.push((
                sid,
                doc_name,
                file_path,
                heading_path,
                start_line,
                end_line,
                body_text,
            ));
        }
    }

    let is_ref_mode = req.git_ref.is_some();
    let mut rows = Vec::new();
    for (sid, doc_name, file_path, heading_path, start_line, end_line, body_text) in candidate_rows
    {
        if cfg.is_excluded(&file_path) {
            continue;
        }
        let raw = format!("{sid}\n{doc_name}\n{heading_path}\n{body_text}");
        if is_ref_mode && !matches_clauses_fts_like(&raw, &exp.clauses, false) {
            continue;
        }
        if !passes_word_and_not_filters(&raw, exp, nots) {
            continue;
        }
        let single = body_text.split_whitespace().collect::<Vec<_>>().join(" ");
        let snippet = if req.full {
            single
        } else {
            single.chars().take(120).collect()
        };
        rows.push(FindDocRowDto {
            section_id: sid,
            doc_name,
            display_path: cfg.strip_display_prefix(&file_path),
            heading_path,
            start_line,
            end_line,
            snippet,
        });
    }

    let total_hits = rows.len();
    let cap = req.limit.unwrap_or(if req.all {
        usize::MAX
    } else {
        cfg.raw.limits.default_list_limit
    });
    let mut shown = Vec::new();
    let mut rem_all = Vec::new();
    for row in rows {
        if seen_ids.contains(&row.section_id) {
            already_shown.push(row.section_id);
            continue;
        }
        if shown.len() < cap {
            seen_ids.insert(row.section_id.clone());
            shown.push(row);
        } else {
            rem_all.push(row.section_id);
        }
    }
    let (remaining_count, remaining_ids, remaining_truncated) = build_remaining(rem_all, req, cfg);
    Ok(FindDocsDto {
        total_hits,
        shown,
        remaining_count,
        remaining_ids,
        remaining_truncated,
    })
}

fn run_okf_axis(
    cfg: &CompiledConfig,
    store: &Store,
    exp: &ExpandedQuery,
    nots: &[ExpandedQuery],
    req: &FindRequest,
    seen_ids: &mut HashSet<String>,
    already_shown: &mut Vec<String>,
) -> Result<FindOkfDto, EngineError> {
    let scores = fts_query_entity_scores(store, "entity_kind = 'okf'", exp, None, None)?;
    let mut ranked: Vec<(String, f64)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut rows = Vec::new();
    for (cid, _) in ranked {
        let Ok((fpath, ctype, title, desc, status, tier, tags, aliases, body)) =
            store.conn().query_row(
                "SELECT file_path, concept_type, title, description, status, trust_tier,
                        tags_text, aliases_text, body_text
                 FROM okf_concepts WHERE concept_id = ?1",
                [&cid],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?,
                    ))
                },
            )
        else {
            continue;
        };
        if cfg.is_excluded(&fpath) {
            continue;
        }
        let raw = format!("{cid}\n{title}\n{desc}\n{tags}\n{aliases}\n{body}");
        if !passes_word_and_not_filters(&raw, exp, nots) {
            continue;
        }
        rows.push(FindOkfRowDto {
            concept_id: cid,
            concept_type: ctype,
            trust_tier: tier,
            status,
            title,
            description: desc,
        });
    }

    let total_hits = rows.len();
    let cap = req.limit.unwrap_or(if req.all {
        usize::MAX
    } else {
        cfg.raw.limits.default_list_limit
    });
    let mut shown = Vec::new();
    let mut rem_all = Vec::new();
    for row in rows {
        if seen_ids.contains(&row.concept_id) {
            already_shown.push(row.concept_id);
            continue;
        }
        if shown.len() < cap {
            seen_ids.insert(row.concept_id.clone());
            shown.push(row);
        } else {
            rem_all.push(row.concept_id);
        }
    }
    let (remaining_count, remaining_ids, remaining_truncated) = build_remaining(rem_all, req, cfg);
    Ok(FindOkfDto {
        total_hits,
        shown,
        remaining_count,
        remaining_ids,
        remaining_truncated,
    })
}
