use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use crate::code_intel::{
    self, is_source_code_for_diff, list_git_tree_blobs, resolve_git_blob_by_sha_ro,
    validate_git_rev, BlobRef, BlobSymbol, SymbolKind,
};
use crate::config::CompiledConfig;
use crate::format::{
    BriefCodeHitDto, BriefHistoryHitDto, BriefOkfHitDto, BriefReportDto, BriefSchemaHitDto,
};
use crate::okf;
use crate::store::Store;

use super::query::{
    build_fts_match, build_fts_match_with_pmi, collect_pmi_lookup_keys_for_clause, expand_query,
    parse_multi_query, passes_word_and_not_filters, qualifier_matches_symbol, ExpandedQuery,
    FTS_BM25_SCORE_EXPR,
};
use super::{open_ro_for_query, EngineError};

#[derive(Debug, Clone)]
pub struct BriefRequest {
    pub terms: Vec<String>,
    pub exact: bool,
    pub git_ref: Option<String>,
    pub limit: Option<usize>,
}

pub fn run_brief(start_dir: &Path, req: BriefRequest) -> Result<BriefReportDto, EngineError> {
    if req.limit == Some(0) {
        return Err(EngineError::Runtime(
            "--limit must be a positive integer (>= 1)".to_string(),
        ));
    }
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
    if queries.len() > 1 {
        return Err(EngineError::Runtime(
            "`//` multi-query is only supported by `kcli find`, not `kcli brief`".to_string(),
        ));
    }
    let Some(primary) = queries.first() else {
        return Err(EngineError::Runtime(
            "search query cannot be empty".to_string(),
        ));
    };

    let (store, sync_in_progress) = open_ro_for_query(&cfg)?;
    let expanded = expand_query(&store, primary, req.exact, true);

    let factor = req.limit.unwrap_or(1).clamp(1, 20);
    let okf_cap = 4 * factor;
    let entry_cap = 2 * factor;
    let core_cap = 4 * factor;
    let schema_cap = 5 * factor;
    let core_hist_cap = 3 * factor;
    let recent_hist_cap = 3 * factor;

    // 1. [OKF Knowledge]
    let (okf_total_hits, okf_hits) =
        collect_okf_hits(&cfg, &store, &expanded, req.git_ref.as_deref(), okf_cap)?;

    // 2. [Key History] (needed to weight symbols & DDL tables)
    let matched_tickets = collect_matched_tickets(&store, &expanded)?;
    let (
        history_hits,
        history_core_count,
        history_recent_count,
        remaining_count,
        remaining_ids,
        remaining_truncated,
    ) = select_history_slots(
        &cfg,
        &store,
        &matched_tickets,
        core_hist_cap,
        recent_hist_cap,
        cfg.raw.limits.tail_ids_limit,
    )?;

    // 3. [Entrypoints & Core Code]
    let (code_total_hits, code_hits) = collect_code_hits(
        &cfg,
        &store,
        &expanded,
        req.exact,
        &matched_tickets,
        req.git_ref.as_deref(),
        entry_cap,
        core_cap,
    )?;

    // 4. [Data Schema]
    let db_status = store
        .get_meta("db_status")?
        .unwrap_or_else(|| "not_configured".to_string());
    let db_offline_warning =
        db_status.starts_with("ddl_fallback") || db_status.starts_with("partial_live");
    let schema_hits = collect_schema_hits(&cfg, &store, &expanded, &matched_tickets, schema_cap)?;

    // 5. Next affordance
    let mut inspect_args: Vec<String> = Vec::new();
    if let Some(top_okf) = okf_hits.first() {
        inspect_args.push(top_okf.concept_id.clone());
    }
    if let Some(top_code) = code_hits.first() {
        inspect_args.push(format!(
            "{}::{}",
            top_code.display_path, top_code.symbol_qname
        ));
    }
    if let Some(top_tbl) = schema_hits.first() {
        inspect_args.push(top_tbl.table_name.clone());
    }
    if inspect_args.is_empty() {
        if let Some(top_hist) = history_hits.first() {
            inspect_args.push(top_hist.ticket_id.clone());
        }
    }

    let next_command = if !inspect_args.is_empty() {
        format!("kcli inspect {}", inspect_args.join(" "))
    } else if req.exact {
        format!(
            "kcli brief \"{}\" (retry without --exact for alias/PMI expansion)",
            expanded.raw_display
        )
    } else {
        format!("kcli find --in refs --part \"{}\"", expanded.raw_display)
    };

    Ok(BriefReportDto {
        sync_in_progress,
        query: expanded.raw_display,
        exact: req.exact,
        git_ref: req.git_ref,
        expanded_aliases: expanded.expanded_aliases,
        expanded_pmi: expanded.pmi_identifiers,
        okf_total_hits,
        okf_hits,
        code_total_hits,
        code_hits,
        db_offline_warning,
        schema_hits,
        history_core_count,
        history_recent_count,
        history_hits,
        remaining_ticket_count: remaining_count,
        remaining_ticket_ids: remaining_ids,
        remaining_truncated,
        next_command,
    })
}

pub(crate) fn fts_query_entity_scores(
    store: &Store,
    kind_filter_sql: &str,
    expanded: &ExpandedQuery,
    cols: Option<&[&str]>,
    limit: Option<usize>,
) -> Result<HashMap<String, f64>, EngineError> {
    let mut scores: HashMap<String, f64> = HashMap::new();
    let run_query = |match_expr: &str| -> Result<Vec<(String, f64)>, EngineError> {
        if let Some(lim) = limit {
            let sql = format!(
                "SELECT entity_id, {FTS_BM25_SCORE_EXPR} AS score
                 FROM fts_all
                 WHERE {kind_filter_sql} AND fts_all MATCH ?1
                 ORDER BY score DESC
                 LIMIT ?2"
            );
            let mut stmt = store.conn().prepare(&sql)?;
            let rows = stmt
                .query_map(rusqlite::params![match_expr, lim as i64], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        } else {
            let sql = format!(
                "SELECT entity_id, {FTS_BM25_SCORE_EXPR} AS score
                 FROM fts_all
                 WHERE {kind_filter_sql} AND fts_all MATCH ?1
                 ORDER BY score DESC"
            );
            let mut stmt = store.conn().prepare(&sql)?;
            let rows = stmt
                .query_map(rusqlite::params![match_expr], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        }
    };

    if let Some(match_expr) = build_fts_match(&expanded.clauses, cols) {
        for (eid, s) in run_query(&match_expr)? {
            let pos = s.max(0.01);
            let e = scores.entry(eid).or_insert(0.0);
            if pos > *e {
                *e = pos;
            }
        }
    }

    if let Some(pmi_and_expr) =
        build_fts_match_with_pmi(&expanded.clauses, &expanded.clause_pmi, cols)
    {
        for (eid, s) in run_query(&pmi_and_expr)? {
            let weighted = 0.4 * s.max(0.01);
            scores
                .entry(eid)
                .and_modify(|e| {
                    if weighted > *e {
                        *e = weighted;
                    }
                })
                .or_insert(weighted);
        }
    }

    Ok(scores)
}

fn collect_okf_hits(
    cfg: &CompiledConfig,
    store: &Store,
    expanded: &ExpandedQuery,
    git_ref: Option<&str>,
    cap: usize,
) -> Result<(usize, Vec<BriefOkfHitDto>), EngineError> {
    let scores = fts_query_entity_scores(store, "entity_kind = 'okf'", expanded, None, Some(50))?;
    if scores.is_empty() {
        return Ok((0, Vec::new()));
    }
    let mut ranked: Vec<(String, f64)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut filtered = Vec::new();
    for (cid, _) in ranked {
        let row = store.conn().query_row(
            "SELECT file_path, title, description, trust_tier, tags_text, aliases_text, body_text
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
                ))
            },
        );
        let Ok((fpath, title, desc, tier, tags, aliases, body)) = row else {
            continue;
        };
        if cfg.is_excluded(&fpath) {
            continue;
        }
        let raw_text = format!("{cid}\n{title}\n{desc}\n{tags}\n{aliases}\n{body}");
        if !passes_word_and_not_filters(&raw_text, expanded, &[]) {
            continue;
        }
        filtered.push((cid, title, desc, tier));
    }

    let total = filtered.len();
    let mut hits = Vec::new();
    for (cid, title, desc, tier) in filtered.into_iter().take(cap) {
        let badge = match okf::check_bundle(cfg, store, std::slice::from_ref(&cid), git_ref) {
            Ok(rep) if rep.issues.is_empty() => format!("FRESH|{tier}"),
            Ok(rep) => {
                let first = rep
                    .issues
                    .iter()
                    .min_by_key(|iss| match iss.code.as_str() {
                        "STALE-ANCHOR" | "STALE" => 0,
                        "UPSTREAM-CHANGED" => 1,
                        c if c.starts_with("MISSING-") => 2,
                        "UNHASHED-ANCHOR" => 3,
                        "STALE-AFTER" => 4,
                        "INVALID-OKF" | "INVALID-URI" | "STRUCTURE" => 5,
                        _ => 6,
                    })
                    .unwrap_or(&rep.issues[0]);
                summarize_okf_issue(&first.code, &first.message, &tier)
            }
            Err(_) => format!("UNKNOWN|{tier}"),
        };
        hits.push(BriefOkfHitDto {
            concept_id: cid,
            title,
            description: desc,
            freshness_badge: badge,
            trust_tier: tier,
        });
    }
    Ok((total, hits))
}

fn extract_source_tag(msg: &str) -> Option<&str> {
    if let Some(pos) = msg.find("[^") {
        let rest = &msg[pos + 2..];
        if let Some((sid, _)) = rest.split_once(']') {
            if !sid.is_empty() {
                return Some(sid);
            }
        }
    }
    if let Some(pos) = msg.find("source `[") {
        let rest = &msg[pos + "source `[".len()..];
        if let Some((sid, _)) = rest.split_once(']') {
            if !sid.is_empty() {
                return Some(sid);
            }
        }
    }
    None
}

fn summarize_okf_issue(code: &str, msg: &str, tier: &str) -> String {
    let src_tag = extract_source_tag(msg)
        .map(|s| format!("[^{s}] "))
        .unwrap_or_default();
    let before_cite = msg.split(" — ").next().unwrap_or(msg);
    match code {
        "STALE-ANCHOR" | "STALE" => {
            let detail = if let Some(idx) = before_cite.find("modified by ") {
                let raw = before_cite[idx..].trim();
                raw.strip_suffix(')').unwrap_or(raw).trim()
            } else if before_cite.contains("UNCOMMITTED") {
                "UNCOMMITTED worktree changes"
            } else {
                "hash changed"
            };
            format!("STALE: {src_tag}{detail} ({tier})")
        }
        "UPSTREAM-CHANGED" => {
            if let Some(pos) = before_cite.find("[UPSTREAM-CHANGED in ") {
                let rest = &before_cite[pos + "[UPSTREAM-CHANGED in ".len()..];
                if let Some((branch, _)) = rest.split_once(']') {
                    return format!("UPSTREAM-CHANGED({branch}): {src_tag}({tier})");
                }
            }
            format!("STALE: UPSTREAM-CHANGED {src_tag}({tier})")
        }
        "UNHASHED-ANCHOR" => format!("UNHASHED: {src_tag}missing x-kcli-hash ({tier})"),
        _ => format!("STALE: {code} {src_tag}({tier})"),
    }
}

#[derive(Debug, Clone)]
struct MatchedTicket {
    ticket_id: String,
    title: String,
    last_date: String,
    total_effective_loc: i64,
    bm25_score: f64,
    core_score: f64,
}

fn collect_matched_tickets(
    store: &Store,
    expanded: &ExpandedQuery,
) -> Result<Vec<MatchedTicket>, EngineError> {
    let scores = fts_query_entity_scores(store, "entity_kind = 'ticket'", expanded, None, None)?;
    if scores.is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    for (tid, bm25_s) in scores {
        let row = store.conn().query_row(
            "SELECT title, summary, search_body, last_date, total_effective_loc
             FROM tickets WHERE ticket_id = ?1",
            [&tid],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            },
        );
        let Ok((title, summary, search_body, last_date, eff_loc)) = row else {
            continue;
        };
        let needs_word_check = expanded
            .clauses
            .iter()
            .any(|cl| cl.alts.iter().any(|a| a.word_boundary));
        if needs_word_check {
            let mut raw = format!("{tid}\n{title}\n{summary}\n{search_body}");
            if let Ok(mut stmt) = store.conn().prepare(
                "SELECT DISTINCT cs.symbol_qname, cs.symbol_name
                 FROM commit_symbols cs JOIN commits c ON c.commit_sha = cs.commit_sha
                 WHERE c.ticket_id = ?1 AND c.is_reachable = 1",
            ) {
                if let Ok(rows) = stmt.query_map([&tid], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                }) {
                    for (q, s) in rows.flatten() {
                        raw.push('\n');
                        raw.push_str(&q);
                        raw.push(' ');
                        raw.push_str(&s);
                    }
                }
            }
            if !passes_word_and_not_filters(&raw, expanded, &[]) {
                continue;
            }
        }
        let core_score = bm25_s * ((2 + eff_loc.max(0)) as f64).ln();
        out.push(MatchedTicket {
            ticket_id: tid,
            title,
            last_date,
            total_effective_loc: eff_loc,
            bm25_score: bm25_s,
            core_score,
        });
    }
    Ok(out)
}

type HistorySlotsResult = (
    Vec<BriefHistoryHitDto>,
    usize,
    usize,
    usize,
    Vec<String>,
    bool,
);

fn select_history_slots(
    cfg: &CompiledConfig,
    store: &Store,
    matched: &[MatchedTicket],
    core_cap: usize,
    recent_cap: usize,
    tail_ids_limit: usize,
) -> Result<HistorySlotsResult, EngineError> {
    if matched.is_empty() {
        return Ok((Vec::new(), 0, 0, 0, Vec::new(), false));
    }

    let mut by_core: Vec<&MatchedTicket> = matched.iter().collect();
    by_core.sort_by(|a, b| {
        b.core_score
            .partial_cmp(&a.core_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.last_date.cmp(&a.last_date))
            .then_with(|| a.ticket_id.cmp(&b.ticket_id))
    });

    let mut chosen_ids: HashSet<String> = HashSet::new();
    let mut hits: Vec<BriefHistoryHitDto> = Vec::new();
    let mut core_count = 0usize;

    for t in by_core.into_iter().take(core_cap) {
        chosen_ids.insert(t.ticket_id.clone());
        let highlights = fetch_ticket_highlights(cfg, store, &t.ticket_id)?;
        hits.push(BriefHistoryHitDto {
            slot: "core".to_string(),
            ticket_id: t.ticket_id.clone(),
            date: t.last_date.clone(),
            title: t.title.clone(),
            highlights,
            effective_loc: t.total_effective_loc,
            score: t.core_score,
        });
        core_count += 1;
    }

    let mut remaining: Vec<&MatchedTicket> = matched
        .iter()
        .filter(|t| !chosen_ids.contains(&t.ticket_id))
        .collect();
    remaining.sort_by(|a, b| {
        b.last_date
            .cmp(&a.last_date)
            .then_with(|| {
                b.bm25_score
                    .partial_cmp(&a.bm25_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.ticket_id.cmp(&b.ticket_id))
    });

    let mut recent_count = 0usize;
    for t in remaining.iter().take(recent_cap) {
        chosen_ids.insert(t.ticket_id.clone());
        let highlights = fetch_ticket_highlights(cfg, store, &t.ticket_id)?;
        hits.push(BriefHistoryHitDto {
            slot: "recent".to_string(),
            ticket_id: t.ticket_id.clone(),
            date: t.last_date.clone(),
            title: t.title.clone(),
            highlights,
            effective_loc: t.total_effective_loc,
            score: t.bm25_score,
        });
        recent_count += 1;
    }

    let tail: Vec<String> = remaining
        .into_iter()
        .skip(recent_count)
        .map(|t| t.ticket_id.clone())
        .collect();
    let rem_total = tail.len();
    let tail_truncated = rem_total > tail_ids_limit;
    let tail_preview = tail.into_iter().take(tail_ids_limit).collect();

    Ok((
        hits,
        core_count,
        recent_count,
        rem_total,
        tail_preview,
        tail_truncated,
    ))
}

fn fetch_ticket_highlights(
    cfg: &CompiledConfig,
    store: &Store,
    ticket_id: &str,
) -> Result<Vec<String>, EngineError> {
    let mut out = Vec::new();
    let mut stmt = store.conn().prepare(
        "SELECT cs.file_path, cs.symbol_qname
         FROM commit_symbols cs
         JOIN commits c ON c.commit_sha = cs.commit_sha
         WHERE c.ticket_id = ?1 AND c.is_reachable = 1
         GROUP BY cs.file_path, cs.symbol_qname
         ORDER BY SUM(cs.added_lines + cs.deleted_lines) DESC, cs.symbol_qname ASC",
    )?;
    for (fp, sym) in stmt
        .query_map([ticket_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .flatten()
    {
        if cfg.is_excluded(&fp) {
            continue;
        }
        if !out.contains(&sym) {
            out.push(sym);
            if out.len() >= 2 {
                break;
            }
        }
    }
    if out.len() < 2 {
        let mut d_stmt = store.conn().prepare(
            "SELECT DISTINCT table_name, source_path FROM ddl_events WHERE ticket_id = ?1",
        )?;
        for (tbl, sp) in d_stmt
            .query_map([ticket_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .flatten()
        {
            if cfg.is_excluded(&sp) {
                continue;
            }
            if out.len() >= 2 {
                break;
            }
            if !out.contains(&tbl) {
                out.push(tbl);
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
struct CandidateSym {
    file_path: String,
    sym: BlobSymbol,
    role: Option<String>,
    score: f64,
    matched_tickets: usize,
}

#[allow(clippy::too_many_arguments)]
fn collect_code_hits(
    cfg: &CompiledConfig,
    store: &Store,
    expanded: &ExpandedQuery,
    exact: bool,
    matched_tickets: &[MatchedTicket],
    git_ref: Option<&str>,
    entry_cap: usize,
    core_cap: usize,
) -> Result<(usize, Vec<BriefCodeHitDto>), EngineError> {
    // Load symbols + valid source file set either from worktree DB cache or specified --ref.
    let mut all_syms: Vec<(String, BlobSymbol)> = Vec::new();
    let mut caller_refs_by_name: HashMap<String, Vec<(String, String, String)>> = HashMap::new();
    let mut n_files_set: HashSet<String> = HashSet::new();
    let mut ref_raw_refs: Vec<(String, Vec<BlobRef>)> = Vec::new();
    let mut valid_source_files: HashSet<String> = HashSet::new();

    if let Some(rev) = git_ref {
        for (rel, blob_sha) in list_git_tree_blobs(cfg, rev)? {
            if !is_source_code_for_diff(cfg, &rel) || cfg.is_excluded(&rel) {
                continue;
            }
            if let Ok(parsed) = resolve_git_blob_by_sha_ro(cfg, store, &rel, &blob_sha) {
                n_files_set.insert(rel.clone());
                if !parsed.refs.is_empty() {
                    ref_raw_refs.push((rel.clone(), parsed.refs));
                }
                for sym in parsed.symbols {
                    all_syms.push((rel.clone(), sym));
                }
            }
        }
    } else {
        {
            let mut f_stmt = store
                .conn()
                .prepare("SELECT file_path FROM worktree_stat_cache")?;
            let f_rows = f_stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            for fp in f_rows {
                if is_source_code_for_diff(cfg, &fp) && !cfg.is_excluded(&fp) {
                    valid_source_files.insert(fp);
                }
            }
        }
        {
            let mut stmt = store.conn().prepare(
                "SELECT w.file_path, bs.symbol_qname, bs.symbol_name, bs.kind, bs.start_line,
                        bs.doc_start_line, bs.end_line, bs.signature, bs.norm_ast_hash
                 FROM worktree_stat_cache w
                 JOIN blob_symbols bs ON bs.blob_sha = w.blob_sha",
            )?;
            let rows = stmt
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
                .collect::<Result<Vec<_>, _>>()?;
            for (fp, sym) in rows {
                if !valid_source_files.contains(&fp) {
                    continue;
                }
                n_files_set.insert(fp.clone());
                all_syms.push((fp, sym));
            }
        }
    }

    let n_files = n_files_set.len().max(2);

    // Map symbol changes across top matched tickets (use top 60 matched tickets ordered by score).
    let mut ranked_tickets: Vec<&MatchedTicket> = matched_tickets.iter().collect();
    ranked_tickets.sort_by(|a, b| {
        b.core_score
            .partial_cmp(&a.core_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let top_ticket_ids: Vec<String> = ranked_tickets
        .into_iter()
        .take(60)
        .map(|t| t.ticket_id.clone())
        .collect();

    let mut sym_tickets: HashMap<(String, String), HashSet<String>> = HashMap::new();
    let mut qname_tickets: HashMap<String, HashSet<String>> = HashMap::new();
    for chunk in top_ticket_ids.chunks(500) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT c.ticket_id, cs.file_path, cs.symbol_qname
             FROM commit_symbols cs
             JOIN commits c ON c.commit_sha = cs.commit_sha
             WHERE c.is_reachable = 1 AND c.ticket_id IN ({placeholders})"
        );
        let mut stmt = store.conn().prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (tid, fp, qname) in rows {
            if !cfg.is_excluded(&fp) {
                sym_tickets
                    .entry((fp, qname.clone()))
                    .or_default()
                    .insert(tid.clone());
                qname_tickets.entry(qname).or_default().insert(tid);
            }
        }
    }

    let clause_lookup_subs: Vec<Vec<String>> = expanded
        .clauses
        .iter()
        .map(|cl| {
            if exact || cl.alts.iter().any(|a| a.word_boundary) {
                Vec::new()
            } else {
                collect_pmi_lookup_keys_for_clause(cl)
                    .into_iter()
                    .filter(|k| k.len() >= 3)
                    .collect()
            }
        })
        .collect();

    let mut pre_candidates: Vec<(&String, &BlobSymbol, f64, usize)> = Vec::new();
    let mut needed_names: HashSet<String> = HashSet::new();
    let total_clauses = expanded.clauses.len().max(1);
    for (fp, sym) in &all_syms {
        let name_hay = format!("{fp} {} {}", sym.symbol_qname, sym.symbol_name);
        let name_hay_low = name_hay.to_ascii_lowercase();
        let q_low = sym.symbol_qname.to_ascii_lowercase();
        let s_low = sym.symbol_name.to_ascii_lowercase();
        let passes_word = passes_word_and_not_filters(&name_hay, expanded, &[]);

        let mut exact_clauses = 0usize;
        let mut expanded_clauses = 0usize;
        for (idx, cl) in expanded.clauses.iter().enumerate() {
            let exact_hit = cl.alts.iter().any(|alt| {
                super::query::alt_matches_text(&name_hay, alt, false, alt.word_boundary)
            });
            if exact_hit {
                exact_clauses += 1;
                expanded_clauses += 1;
                continue;
            }
            let sub_hit = clause_lookup_subs
                .get(idx)
                .is_some_and(|subs| subs.iter().any(|sub| name_hay_low.contains(sub)));
            let pmi_hit = expanded.clause_pmi.get(idx).is_some_and(|pmis| {
                pmis.iter().any(|pmi| {
                    let pl = pmi.to_ascii_lowercase();
                    q_low.contains(&pl) || s_low.contains(&pl)
                })
            });
            if sub_hit || pmi_hit {
                expanded_clauses += 1;
            }
        }

        let t_cnt = sym_tickets
            .get(&(fp.clone(), sym.symbol_qname.clone()))
            .map(|s| s.len())
            .or_else(|| qname_tickets.get(&sym.symbol_qname).map(|s| s.len()))
            .unwrap_or(0);

        let name_match = if exact_clauses == total_clauses && passes_word {
            3.0
        } else if expanded_clauses == total_clauses && passes_word {
            if exact_clauses > 0 {
                1.5 * (exact_clauses as f64) / (total_clauses as f64)
            } else {
                0.8
            }
        } else if t_cnt > 0 && exact_clauses > 0 && passes_word {
            1.5 * (exact_clauses as f64) / (total_clauses as f64)
        } else if t_cnt > 0 && expanded_clauses > 0 && passes_word {
            0.4 * (expanded_clauses as f64) / (total_clauses as f64)
        } else {
            0.0
        };

        if name_match == 0.0 && t_cnt == 0 {
            continue;
        }

        needed_names.insert(sym.symbol_name.clone());
        pre_candidates.push((fp, sym, name_match, t_cnt));
    }

    if !needed_names.is_empty() {
        if git_ref.is_some() {
            for (fp, refs) in &ref_raw_refs {
                for r in refs {
                    if !r.is_definition && needed_names.contains(&r.target_name) {
                        caller_refs_by_name
                            .entry(r.target_name.clone())
                            .or_default()
                            .push((fp.clone(), r.ref_kind.clone(), r.qualifier.clone()));
                    }
                }
            }
        } else {
            let mut r_stmt = store.conn().prepare(
                "SELECT w.file_path, r.ref_kind, r.qualifier
                 FROM blob_refs r
                 JOIN worktree_stat_cache w ON w.blob_sha = r.blob_sha
                 WHERE r.target_name = ?1 AND r.is_definition = 0",
            )?;
            for tgt in &needed_names {
                let rows = r_stmt
                    .query_map([tgt], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                for (fp, rk, qual) in rows {
                    if valid_source_files.contains(&fp) && !cfg.is_excluded(&fp) {
                        caller_refs_by_name
                            .entry(tgt.clone())
                            .or_default()
                            .push((fp, rk, qual));
                    }
                }
            }
        }
    }

    let mut scored: Vec<CandidateSym> = Vec::with_capacity(pre_candidates.len());
    for (fp, sym, name_match, t_cnt) in pre_candidates {
        let mut caller_file_set: HashSet<&str> = HashSet::new();
        if let Some(refs) = caller_refs_by_name.get(&sym.symbol_name) {
            for (cfp, ref_kind, qual) in refs {
                if cfp == fp {
                    continue;
                }
                if sym.kind == SymbolKind::Callable {
                    if ref_kind == "call"
                        && qualifier_matches_symbol(qual, fp, &sym.symbol_qname, cfp, "")
                    {
                        caller_file_set.insert(cfp.as_str());
                    }
                } else if matches!(ref_kind.as_str(), "call" | "ident") {
                    caller_file_set.insert(cfp.as_str());
                }
            }
        }
        let caller_files = caller_file_set.len();
        let idf_caller = ((n_files as f64) / (1.0 + caller_files as f64))
            .ln()
            .max(0.01);
        let score = name_match + 2.0 * ((1 + t_cnt) as f64).ln() * idf_caller;

        let role = super::classify_role(cfg, fp);
        scored.push(CandidateSym {
            file_path: fp.clone(),
            sym: sym.clone(),
            role,
            score,
            matched_tickets: t_cnt,
        });
    }

    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.file_path.cmp(&b.file_path))
            .then_with(|| a.sym.start_line.cmp(&b.sym.start_line))
    });

    let non_test_total = scored
        .iter()
        .filter(|c| c.role.as_deref() != Some("test"))
        .count();
    let total_hits = if non_test_total > 0 {
        non_test_total
    } else {
        scored.len()
    };

    let mut chosen: Vec<CandidateSym> = Vec::new();
    let mut chosen_keys: HashSet<(String, String)> = HashSet::new();

    // Entrypoints first
    for c in scored
        .iter()
        .filter(|c| c.role.as_deref() == Some("entrypoint"))
    {
        if chosen.len() >= entry_cap {
            break;
        }
        chosen_keys.insert((c.file_path.clone(), c.sym.symbol_qname.clone()));
        chosen.push(c.clone());
    }

    // Core non-test symbols
    let mut core_picked = 0usize;
    for c in scored
        .iter()
        .filter(|c| c.role.as_deref() != Some("test") && c.role.as_deref() != Some("entrypoint"))
    {
        if core_picked >= core_cap {
            break;
        }
        if chosen_keys.insert((c.file_path.clone(), c.sym.symbol_qname.clone())) {
            chosen.push(c.clone());
            core_picked += 1;
        }
    }

    // Fallback to tests ONLY if zero non-test symbols matched
    if chosen.is_empty() {
        for c in scored.iter().take(core_cap) {
            chosen_keys.insert((c.file_path.clone(), c.sym.symbol_qname.clone()));
            chosen.push(c.clone());
        }
    }

    // Check high-frequency co-change companion (`>= 50%` and `>= 3` tickets) for top core symbol
    let mut co_note_target: Option<(CandidateSym, String)> = None;
    let mut co_existing_annotation: Option<((String, String), String)> = None;
    let seed = chosen
        .iter()
        .find(|c| c.role.as_deref() != Some("entrypoint"))
        .or_else(|| chosen.first())
        .cloned();
    if let Some(seed_sym) = seed {
        if let Some((co_fp, co_qname, co_cnt, tot_t)) =
            find_top_cochanged_symbol(cfg, store, &seed_sym.file_path, &seed_sym.sym.symbol_qname)?
        {
            let co_label = format!("co-changed {co_cnt}/{tot_t}");
            if chosen_keys.contains(&(co_fp.clone(), co_qname.clone())) {
                co_existing_annotation =
                    Some(((cfg.strip_display_prefix(&co_fp), co_qname), co_label));
            } else if let Some(cand) = scored
                .iter()
                .find(|c| {
                    c.file_path == co_fp
                        && c.sym.symbol_qname == co_qname
                        && c.role.as_deref() != Some("test")
                })
                .cloned()
                .or_else(|| {
                    if git_ref.is_some() {
                        all_syms
                            .iter()
                            .find(|(fp, sym)| fp == &co_fp && sym.symbol_qname == co_qname)
                            .map(|(fp, sym)| CandidateSym {
                                file_path: fp.clone(),
                                sym: sym.clone(),
                                role: super::classify_role(cfg, fp),
                                score: 0.0,
                                matched_tickets: 0,
                            })
                    } else {
                        lookup_worktree_symbol_fallback(cfg, store, &co_fp, &co_qname)
                    }
                })
            {
                if cand.role.as_deref() != Some("test") {
                    co_note_target = Some((cand, co_label));
                }
            }
        }
    }

    let mut out = Vec::new();
    for c in chosen {
        let badge = match c.role.as_deref() {
            Some("entrypoint") => "entrypoint".to_string(),
            Some("test") => "test".to_string(),
            _ => match c.sym.kind {
                SymbolKind::Value => "value".to_string(),
                _ => "core".to_string(),
            },
        };
        let disp = cfg.strip_display_prefix(&c.file_path);
        let mut note = if c.matched_tickets > 0 {
            format!("changed in {} tickets", c.matched_tickets)
        } else if c.sym.kind == SymbolKind::Value {
            c.sym.signature.chars().take(32).collect()
        } else {
            String::new()
        };
        if let Some(((ref co_disp, ref co_qn), ref co_label)) = co_existing_annotation {
            if co_disp == &disp && co_qn == &c.sym.symbol_qname {
                if note.is_empty() {
                    note = co_label.clone();
                } else {
                    note = format!("{note}, {co_label}");
                }
            }
        }
        out.push(BriefCodeHitDto {
            role_badge: badge,
            display_path: disp,
            start_line: c.sym.start_line,
            end_line: c.sym.end_line,
            symbol_qname: c.sym.symbol_qname,
            note,
            score: c.score,
        });
    }

    if let Some((co_cand, note)) = co_note_target {
        let max_total = entry_cap + core_cap;
        if out.len() >= max_total && out.len() > 1 {
            out.pop();
        }
        out.push(BriefCodeHitDto {
            role_badge: "core".to_string(),
            display_path: cfg.strip_display_prefix(&co_cand.file_path),
            start_line: co_cand.sym.start_line,
            end_line: co_cand.sym.end_line,
            symbol_qname: co_cand.sym.symbol_qname,
            note,
            score: co_cand.score,
        });
    }

    Ok((total_hits, out))
}

fn find_top_cochanged_symbol(
    cfg: &CompiledConfig,
    store: &Store,
    file_path: &str,
    qname: &str,
) -> Result<Option<(String, String, i64, i64)>, EngineError> {
    let total_tickets: i64 = store.conn().query_row(
        "SELECT COUNT(DISTINCT c.ticket_id)
         FROM commit_symbols cs
         JOIN commits c ON c.commit_sha = cs.commit_sha
         WHERE c.is_reachable = 1 AND cs.file_path = ?1 AND cs.symbol_qname = ?2",
        [file_path, qname],
        |r| r.get(0),
    )?;
    if total_tickets < 3 {
        return Ok(None);
    }

    let mut stmt = store.conn().prepare(
        "SELECT cs2.file_path, cs2.symbol_qname, COUNT(DISTINCT c2.ticket_id) AS co_cnt
         FROM commit_symbols cs1
         JOIN commits c1 ON c1.commit_sha = cs1.commit_sha
         JOIN commits c2 ON c2.ticket_id = c1.ticket_id AND c2.is_reachable = 1
         JOIN commit_symbols cs2 ON cs2.commit_sha = c2.commit_sha
         WHERE c1.is_reachable = 1
           AND cs1.file_path = ?1 AND cs1.symbol_qname = ?2
           AND NOT (cs2.file_path = ?1 AND cs2.symbol_qname = ?2)
         GROUP BY cs2.file_path, cs2.symbol_qname
         HAVING co_cnt >= 3
         ORDER BY co_cnt DESC, cs2.file_path ASC, cs2.symbol_qname ASC",
    )?;
    let rows = stmt
        .query_map([file_path, qname], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    for (fp2, qname2, co_cnt) in rows {
        if cfg.is_excluded(&fp2) || super::classify_role(cfg, &fp2).as_deref() == Some("test") {
            continue;
        }
        if co_cnt * 2 >= total_tickets {
            return Ok(Some((fp2, qname2, co_cnt, total_tickets)));
        }
    }
    Ok(None)
}

fn lookup_worktree_symbol_fallback(
    cfg: &CompiledConfig,
    store: &Store,
    file_path: &str,
    qname: &str,
) -> Option<CandidateSym> {
    if cfg.is_excluded(file_path) {
        return None;
    }
    let sym = store
        .conn()
        .query_row(
            "SELECT bs.symbol_qname, bs.symbol_name, bs.kind, bs.start_line, bs.doc_start_line,
                    bs.end_line, bs.signature, bs.norm_ast_hash
             FROM worktree_stat_cache w
             JOIN blob_symbols bs ON bs.blob_sha = w.blob_sha
             WHERE w.file_path = ?1 AND bs.symbol_qname = ?2
             LIMIT 1",
            [file_path, qname],
            |r| {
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
            },
        )
        .ok()?;
    Some(CandidateSym {
        file_path: file_path.to_string(),
        sym,
        role: super::classify_role(cfg, file_path),
        score: 0.0,
        matched_tickets: 0,
    })
}

fn collect_schema_hits(
    cfg: &CompiledConfig,
    store: &Store,
    expanded: &ExpandedQuery,
    matched_tickets: &[MatchedTicket],
    cap: usize,
) -> Result<Vec<BriefSchemaHitDto>, EngineError> {
    let mut tbl_scores: HashMap<String, f64> = HashMap::new();
    let mut matched_cols_by_tbl: HashMap<String, BTreeSet<String>> = HashMap::new();

    for (eid, s) in
        fts_query_entity_scores(store, "entity_kind = 'db_table'", expanded, None, Some(100))?
    {
        *tbl_scores.entry(eid).or_insert(0.0) += s * 1.5;
    }
    for (eid, s) in
        fts_query_entity_scores(store, "entity_kind = 'db_col'", expanded, None, Some(150))?
    {
        if let Some((tname, cname)) = eid.split_once('.') {
            *tbl_scores.entry(tname.to_string()).or_insert(0.0) += s;
            matched_cols_by_tbl
                .entry(tname.to_string())
                .or_default()
                .insert(cname.to_string());
        }
    }

    // Add DDL events referenced by top matched tickets (pushed down via SQL WHERE IN)
    if !matched_tickets.is_empty() {
        let mut ranked_t: Vec<&MatchedTicket> = matched_tickets.iter().collect();
        ranked_t.sort_by(|a, b| {
            b.core_score
                .partial_cmp(&a.core_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.ticket_id.cmp(&b.ticket_id))
        });
        let top_tids: Vec<&str> = ranked_t
            .into_iter()
            .take(50)
            .map(|t| t.ticket_id.as_str())
            .collect();
        for chunk in top_tids.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT table_name, source_path FROM ddl_events WHERE ticket_id IN ({placeholders})"
            );
            let mut stmt = store.conn().prepare(&sql)?;
            for (tbl, sp) in stmt
                .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .flatten()
            {
                if !cfg.is_excluded(&sp) {
                    *tbl_scores.entry(tbl).or_insert(0.0) += 0.5;
                }
            }
        }
    }

    let mut ranked: Vec<(String, f64)> = tbl_scores.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });

    let needs_word_check = expanded
        .clauses
        .iter()
        .any(|cl| cl.alts.iter().any(|a| a.word_boundary));

    let mut hits = Vec::new();
    for (tbl_name, _) in ranked {
        let row = store.conn().query_row(
            "SELECT role_label, table_comment, ref_file_count FROM db_tables WHERE table_name = ?1",
            [&tbl_name],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        );
        let Ok((role_label, comment, ref_file_count)) = row else {
            continue;
        };

        let mut c_stmt = store.conn().prepare(
            "SELECT column_name, column_comment FROM db_columns WHERE table_name = ?1 ORDER BY ordinal_pos ASC",
        )?;
        let cols: Vec<(String, String)> = c_stmt
            .query_map([&tbl_name], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;

        if needs_word_check {
            let mut raw = format!("{tbl_name}\n{comment}");
            for (cname, cmt) in &cols {
                raw.push('\n');
                raw.push_str(cname);
                raw.push(' ');
                raw.push_str(cmt);
            }
            if !passes_word_and_not_filters(&raw, expanded, &[]) {
                continue;
            }
        }

        let mut shown_cols = Vec::new();
        if let Some(mcols) = matched_cols_by_tbl.get(&tbl_name) {
            for mc in mcols {
                if shown_cols.len() < 4 && !shown_cols.contains(mc) {
                    shown_cols.push(mc.clone());
                }
            }
        }
        for (cname, _) in cols {
            if shown_cols.len() >= 5 {
                break;
            }
            if !shown_cols.contains(&cname) {
                shown_cols.push(cname);
            }
        }
        hits.push(BriefSchemaHitDto {
            role_label,
            table_name: tbl_name,
            cols_summary: shown_cols.join(", "),
            ref_file_count,
        });
        if hits.len() >= cap {
            break;
        }
    }

    Ok(hits)
}
