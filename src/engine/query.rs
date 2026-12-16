use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;

use crate::store::tokenizer::{
    contains_word_boundary, encode_fts_term, split_ascii_identifier, tokenize_field_for_index,
    tokens_match_fts_term,
};
use crate::store::Store;

/// FTS5 BM25 expression weighted per `SCHEMA_DDL` column order:
/// (entity_kind, entity_id, title_tok, alias_tok, summary_tok, symbol_tok, body_tok).
pub const FTS_BM25_SCORE_EXPR: &str = "(-bm25(fts_all, 0.0, 0.0, 8.0, 6.0, 4.0, 3.0, 1.0))";

#[derive(Debug, Clone)]
pub struct QueryAlt {
    pub term: String,
    pub word_boundary: bool,
    pub is_alias: bool,
}

#[derive(Debug, Clone)]
pub struct AndClause {
    pub alts: Vec<QueryAlt>,
}

#[derive(Debug, Clone)]
pub struct ParsedQuery {
    pub raw_display: String,
    pub clauses: Vec<AndClause>,
}

#[derive(Debug, Clone)]
pub struct ExpandedQuery {
    pub raw_display: String,
    pub clauses: Vec<AndClause>,
    pub pmi_identifiers: Vec<String>,
    pub clause_pmi: Vec<Vec<String>>,
    pub expanded_aliases: Vec<String>,
}

/// Split CLI query arguments into sub-queries on `//` and parse `AND` / `|` / `=word`.
pub fn parse_multi_query(terms: &[String]) -> Vec<ParsedQuery> {
    let mut raw_tokens: Vec<String> = Vec::new();
    for item in terms {
        for part in item.split_whitespace() {
            if part == "//" {
                raw_tokens.push("//".to_string());
            } else if !part.contains("://") && part.contains("//") {
                let sub_parts: Vec<&str> = part.split("//").collect();
                for (i, sp) in sub_parts.iter().enumerate() {
                    if i > 0 {
                        raw_tokens.push("//".to_string());
                    }
                    if !sp.is_empty() {
                        raw_tokens.push((*sp).to_string());
                    }
                }
            } else if !part.is_empty() {
                raw_tokens.push(part.to_string());
            }
        }
    }

    let mut groups: Vec<Vec<String>> = vec![Vec::new()];
    for tok in raw_tokens {
        if tok == "//" {
            if !groups.last().is_some_and(Vec::is_empty) {
                groups.push(Vec::new());
            }
        } else if let Some(last) = groups.last_mut() {
            last.push(tok);
        }
    }

    groups
        .into_iter()
        .filter_map(|group| parse_single_query_tokens(&group))
        .collect()
}

pub fn parse_not_queries(not_terms: &[String]) -> Vec<ParsedQuery> {
    let mut out = Vec::new();
    for raw in not_terms {
        let toks: Vec<String> = raw
            .split_whitespace()
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        if let Some(parsed) = parse_single_query_tokens(&toks) {
            out.push(parsed);
        }
    }
    out
}

fn parse_single_query_tokens(tokens: &[String]) -> Option<ParsedQuery> {
    if tokens.is_empty() {
        return None;
    }
    let mut clauses = Vec::new();
    for tok in tokens {
        let mut alts = Vec::new();
        for piece in tok.split('|') {
            let trimmed = piece.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(word) = trimmed.strip_prefix('=') {
                let w = word.trim();
                if !w.is_empty() {
                    alts.push(QueryAlt {
                        term: w.to_string(),
                        word_boundary: true,
                        is_alias: false,
                    });
                }
            } else {
                alts.push(QueryAlt {
                    term: trimmed.to_string(),
                    word_boundary: false,
                    is_alias: false,
                });
            }
        }
        if !alts.is_empty() {
            clauses.push(AndClause { alts });
        }
    }
    if clauses.is_empty() {
        None
    } else {
        Some(ParsedQuery {
            raw_display: tokens.join(" "),
            clauses,
        })
    }
}

/// Expand parsed query using OKF `alias_groups` (weight 1.0) and optionally per-clause `term_identifier_pmi` (weight 0.4).
pub fn expand_query(
    store: &Store,
    parsed: &ParsedQuery,
    exact: bool,
    include_pmi: bool,
) -> ExpandedQuery {
    let mut clauses = parsed.clauses.clone();
    let mut expanded_aliases = Vec::new();
    let mut seen_alias_lower: HashSet<String> = HashSet::new();

    for cl in &clauses {
        for alt in &cl.alts {
            seen_alias_lower.insert(alt.term.to_ascii_lowercase());
        }
    }

    if !exact {
        if let Ok(mut stmt) = store.conn().prepare(
            "SELECT DISTINCT a2.term_lower
             FROM alias_groups a1
             JOIN alias_groups a2 ON a1.group_id = a2.group_id
             WHERE a1.term_lower = LOWER(?1)",
        ) {
            for cl in &mut clauses {
                let orig_alts = cl.alts.clone();
                for alt in &orig_alts {
                    if let Ok(rows) = stmt.query_map([&alt.term], |r| r.get::<_, String>(0)) {
                        for syn in rows.flatten() {
                            let syn_l = syn.to_ascii_lowercase();
                            if syn_l.is_empty() || syn_l == alt.term.to_ascii_lowercase() {
                                continue;
                            }
                            if !cl.alts.iter().any(|a| a.term.eq_ignore_ascii_case(&syn)) {
                                cl.alts.push(QueryAlt {
                                    term: syn.clone(),
                                    word_boundary: false,
                                    is_alias: true,
                                });
                            }
                            if seen_alias_lower.insert(syn_l) {
                                expanded_aliases.push(syn);
                            }
                        }
                    }
                }
            }
        }
    }

    let mut pmi_identifiers = Vec::new();
    let mut clause_pmi: Vec<Vec<String>> = vec![Vec::new(); clauses.len()];
    if include_pmi && !exact {
        let mut clause_ranked: Vec<Vec<(String, f64, i64)>> = Vec::with_capacity(clauses.len());
        let mut global_best: HashMap<String, (f64, i64)> = HashMap::new();
        if let Ok(mut stmt) = store.conn().prepare(
            "SELECT ident_token, pmi_score, co_ticket_count
             FROM term_identifier_pmi
             WHERE nl_term = ?1 AND co_ticket_count >= 3 AND pmi_score >= 2.5
             ORDER BY pmi_score DESC, co_ticket_count DESC
             LIMIT 5",
        ) {
            for (idx, cl) in clauses.iter().enumerate() {
                let orig_cl = parsed.clauses.get(idx).unwrap_or(cl);
                if orig_cl.alts.iter().any(|a| a.word_boundary) {
                    clause_ranked.push(Vec::new());
                    continue;
                }
                let nl_keys = collect_pmi_lookup_keys_for_clause(orig_cl);
                let mut per_cl_best: HashMap<String, (f64, i64)> = HashMap::new();
                for key in nl_keys {
                    if let Ok(rows) = stmt.query_map([&key], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, f64>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    }) {
                        for (ident, score, co) in rows.flatten() {
                            let low = ident.to_ascii_lowercase();
                            if seen_alias_lower.contains(&low)
                                || cl.alts.iter().any(|a| a.term.eq_ignore_ascii_case(&ident))
                            {
                                continue;
                            }
                            let c_entry = per_cl_best.entry(ident.clone()).or_insert((score, co));
                            if score > c_entry.0 || (score == c_entry.0 && co > c_entry.1) {
                                *c_entry = (score, co);
                            }
                            let g_entry = global_best.entry(ident).or_insert((score, co));
                            if score > g_entry.0 || (score == g_entry.0 && co > g_entry.1) {
                                *g_entry = (score, co);
                            }
                        }
                    }
                }
                let mut cl_list: Vec<(String, f64, i64)> = per_cl_best
                    .into_iter()
                    .map(|(tok, (s, c))| (tok, s, c))
                    .collect();
                cl_list.sort_by(|a, b| {
                    b.1.partial_cmp(&a.1)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| b.2.cmp(&a.2))
                        .then_with(|| a.0.cmp(&b.0))
                });
                clause_ranked.push(cl_list);
            }
        }

        // Balance selected top-5 PMI tokens across clauses (round-robin) so earlier clauses don't starve later ones.
        let mut selected_set: HashSet<String> = HashSet::new();
        let max_pmi = 5usize;
        let max_len = clause_ranked.iter().map(Vec::len).max().unwrap_or(0);
        'outer: for round in 0..max_len {
            let mut round_cands: Vec<&(String, f64, i64)> =
                clause_ranked.iter().filter_map(|v| v.get(round)).collect();
            round_cands.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.2.cmp(&a.2))
                    .then_with(|| a.0.cmp(&b.0))
            });
            for (ident, _, _) in round_cands {
                if selected_set.len() >= max_pmi {
                    break 'outer;
                }
                selected_set.insert(ident.clone());
            }
        }

        let mut ranked_global: Vec<(String, f64, i64)> = selected_set
            .iter()
            .filter_map(|ident| global_best.get(ident).map(|&(s, c)| (ident.clone(), s, c)))
            .collect();
        ranked_global.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.0.cmp(&b.0))
        });
        for (ident, _, _) in ranked_global {
            pmi_identifiers.push(ident);
        }

        for (i, cl_list) in clause_ranked.into_iter().enumerate() {
            for (ident, _, _) in cl_list {
                if selected_set.contains(&ident) {
                    clause_pmi[i].push(ident);
                }
            }
        }
    }

    ExpandedQuery {
        raw_display: parsed.raw_display.clone(),
        clauses,
        pmi_identifiers,
        clause_pmi,
        expanded_aliases,
    }
}

pub fn collect_pmi_lookup_keys_for_clause(cl: &AndClause) -> Vec<String> {
    let mut keys = Vec::new();
    let mut seen = HashSet::new();
    let mut push_key = |k: String| {
        if !k.is_empty() && seen.insert(k.clone()) {
            keys.push(k);
        }
    };

    for alt in &cl.alts {
        let trimmed = alt.term.trim();
        if trimmed.is_empty() {
            continue;
        }
        push_key(trimmed.to_ascii_lowercase());
        for ascii_word in trimmed.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
            if ascii_word.len() >= 3 {
                for sub in split_ascii_identifier(ascii_word) {
                    if sub.len() >= 3 {
                        push_key(sub);
                    }
                }
            }
        }
        // CJK Kanji & Katakana extraction matching cooccur.rs
        let mut cur_kanji = String::new();
        let mut cur_kana = String::new();
        for ch in trimmed.chars() {
            let code = ch as u32;
            let is_kanji = (0x4E00..=0x9FFF).contains(&code)
                || (0x3400..=0x4DBF).contains(&code)
                || (0xF900..=0xFAFF).contains(&code)
                || ch == '々'
                || ch == '〆';
            let is_kana = (0x30A1..=0x30FA).contains(&code)
                || (0x30FC..=0x30FE).contains(&code)
                || (0xFF66..=0xFF9F).contains(&code);
            if is_kanji {
                if cur_kana.chars().count() >= 2 {
                    push_key(cur_kana.clone());
                }
                cur_kana.clear();
                cur_kanji.push(ch);
            } else if is_kana {
                if cur_kanji.chars().count() >= 2 {
                    push_cjk_ngrams(&cur_kanji, &mut push_key);
                }
                cur_kanji.clear();
                cur_kana.push(ch);
            } else {
                if cur_kanji.chars().count() >= 2 {
                    push_cjk_ngrams(&cur_kanji, &mut push_key);
                }
                if cur_kana.chars().count() >= 2 {
                    push_key(cur_kana.clone());
                }
                cur_kanji.clear();
                cur_kana.clear();
            }
        }
        if cur_kanji.chars().count() >= 2 {
            push_cjk_ngrams(&cur_kanji, &mut push_key);
        }
        if cur_kana.chars().count() >= 2 {
            push_key(cur_kana);
        }
    }
    keys
}

fn push_cjk_ngrams(run: &str, push_key: &mut impl FnMut(String)) {
    let chars: Vec<char> = run.chars().collect();
    push_key(run.to_string());
    if chars.len() > 2 {
        for w in chars.windows(2) {
            let mut bg = String::new();
            bg.push(w[0]);
            bg.push(w[1]);
            push_key(bg);
        }
    }
}

/// Build an FTS5 MATCH string for a list of AND-clauses, optionally restricted to specific FTS columns.
pub fn build_fts_match(clauses: &[AndClause], columns: Option<&[&str]>) -> Option<String> {
    let mut parts = Vec::new();
    for cl in clauses {
        let mut alt_exprs = Vec::new();
        let mut seen = HashSet::new();
        for alt in &cl.alts {
            if let Some(enc) = encode_fts_term(&alt.term) {
                if seen.insert(enc.clone()) {
                    alt_exprs.push(enc);
                }
            }
        }
        if alt_exprs.is_empty() {
            continue;
        } else if alt_exprs.len() == 1 {
            parts.push(alt_exprs.into_iter().next().unwrap_or_default());
        } else {
            parts.push(format!("({})", alt_exprs.join(" OR ")));
        }
    }
    if parts.is_empty() {
        return None;
    }
    let inner = parts.join(" AND ");
    if let Some(cols) = columns {
        if !cols.is_empty() {
            return Some(format!("{{{}}} : ({inner})", cols.join(" ")));
        }
    }
    Some(inner)
}

/// Build an FTS5 MATCH expression preserving all AND-clauses while expanding each clause with its own PMI identifiers.
pub fn build_fts_match_with_pmi(
    clauses: &[AndClause],
    clause_pmi: &[Vec<String>],
    columns: Option<&[&str]>,
) -> Option<String> {
    if clause_pmi.iter().all(Vec::is_empty) {
        return None;
    }
    let mut parts = Vec::new();
    for (idx, cl) in clauses.iter().enumerate() {
        let mut alt_exprs = Vec::new();
        let mut seen = HashSet::new();
        for alt in &cl.alts {
            if let Some(enc) = encode_fts_term(&alt.term) {
                if seen.insert(enc.clone()) {
                    alt_exprs.push(enc);
                }
            }
        }
        if let Some(pmi_list) = clause_pmi.get(idx) {
            for pmi in pmi_list {
                if let Some(enc) = encode_fts_term(pmi) {
                    if seen.insert(enc.clone()) {
                        alt_exprs.push(enc);
                    }
                }
            }
        }
        if alt_exprs.is_empty() {
            continue;
        } else if alt_exprs.len() == 1 {
            parts.push(alt_exprs.into_iter().next().unwrap_or_default());
        } else {
            parts.push(format!("({})", alt_exprs.join(" OR ")));
        }
    }
    if parts.is_empty() {
        return None;
    }
    let inner = parts.join(" AND ");
    if let Some(cols) = columns {
        if !cols.is_empty() {
            return Some(format!("{{{}}} : ({inner})", cols.join(" ")));
        }
    }
    Some(inner)
}

/// Return true if a call-site `qualifier` (`""`, `"."`, `"self"`, `"Self"`, `"super"`, `"Vec"`, `"okf"`, ...)
/// is compatible with candidate target symbol `(target_file, target_qname)` from `(caller_file, caller_enclosing_qname)`.
pub fn qualifier_matches_symbol(
    qualifier: &str,
    target_file: &str,
    target_qname: &str,
    caller_file: &str,
    caller_enclosing_qname: &str,
) -> bool {
    let q = qualifier.trim();
    if q.is_empty() {
        return true;
    }

    let q_parts: Vec<&str> = target_qname
        .split('.')
        .flat_map(|s| s.split("::"))
        .filter(|s| !s.is_empty())
        .collect();
    let target_containers: &[&str] = if q_parts.len() >= 2 {
        &q_parts[..q_parts.len() - 1]
    } else {
        &[]
    };

    if q == "." {
        return !target_containers.is_empty();
    }

    if matches!(q, "self" | "Self" | "this") {
        if caller_file.is_empty() || caller_file != target_file || target_containers.is_empty() {
            return false;
        }
        let caller_parts: Vec<&str> = caller_enclosing_qname
            .split('.')
            .flat_map(|s| s.split("::"))
            .filter(|s| !s.is_empty())
            .collect();
        if caller_parts.len() >= 2 {
            let caller_c = &caller_parts[..caller_parts.len() - 1];
            return caller_c == target_containers
                || (target_containers.len() == caller_c.len() + 1
                    && target_containers[..caller_c.len()] == *caller_c)
                || (caller_c.len() == target_containers.len() + 1
                    && caller_c[..target_containers.len()] == *target_containers);
        }
        return true;
    }

    if q == "self_mod" {
        return caller_file.is_empty() || caller_file == target_file;
    }

    if let Some(rest) = q.strip_prefix("self_mod::") {
        if !caller_file.is_empty() {
            let c_dir = std::path::Path::new(caller_file)
                .parent()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let t_norm = target_file.replace('\\', "/");
            if !c_dir.is_empty() && !t_norm.starts_with(&format!("{c_dir}/")) {
                return false;
            }
        }
        return qualifier_path_or_container_matches(rest, target_file, target_containers);
    }

    if q == "super" || q.starts_with("super::") {
        if !caller_file.is_empty() {
            let caller_p = std::path::Path::new(caller_file);
            let c_stem = caller_p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let c_dir = caller_p
                .parent()
                .unwrap_or_else(|| std::path::Path::new(""));
            let super_dir = if matches!(c_stem, "mod" | "lib" | "main" | "index" | "__init__") {
                c_dir.parent().unwrap_or_else(|| std::path::Path::new(""))
            } else {
                c_dir
            };
            let super_s = super_dir.to_string_lossy().replace('\\', "/");
            let t_norm = target_file.replace('\\', "/");
            let same_subtree = if super_s.is_empty() {
                true
            } else {
                t_norm.starts_with(&format!("{super_s}/"))
                    || t_norm == format!("{super_s}.rs")
                    || t_norm == format!("{super_s}.py")
                    || t_norm == format!("{super_s}.ts")
            };
            if !same_subtree {
                return false;
            }
        }
        if let Some(rest) = q.strip_prefix("super::") {
            return qualifier_path_or_container_matches(rest, target_file, target_containers);
        }
        return true;
    }

    qualifier_path_or_container_matches(q, target_file, target_containers)
}

fn qualifier_path_or_container_matches(
    q: &str,
    target_file: &str,
    target_containers: &[&str],
) -> bool {
    let segs: Vec<&str> = q
        .split("::")
        .flat_map(|s| s.split('.'))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if segs.is_empty() {
        return true;
    }

    // 1. Container match (e.g. `CodeIndex::new` -> `CodeIndex.new`, `PointExpiryService.Expire`)
    if target_containers.len() >= segs.len() {
        let tail = &target_containers[target_containers.len() - segs.len()..];
        if tail
            .iter()
            .zip(segs.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            return true;
        }
    }

    // 2. Module/file path match (e.g. `okf::sync_okf` -> `src/okf.rs`, `engine::open_ro` -> `src/engine/mod.rs`)
    let norm_fp = target_file.replace('\\', "/");
    let raw_comps: Vec<&str> = norm_fp.split('/').filter(|s| !s.is_empty()).collect();
    if raw_comps.is_empty() {
        return false;
    }
    let last_comp = raw_comps[raw_comps.len() - 1];
    let last_stem = std::path::Path::new(last_comp)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(last_comp);

    let mut all_segs: Vec<&str> = raw_comps[..raw_comps.len() - 1].to_vec();
    all_segs.push(last_stem);
    if all_segs.len() >= segs.len() {
        let tail = &all_segs[all_segs.len() - segs.len()..];
        if tail
            .iter()
            .zip(segs.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            return true;
        }
    }

    if matches!(last_stem, "mod" | "lib" | "index" | "__init__") && raw_comps.len() >= 2 {
        let dir_segs = &raw_comps[..raw_comps.len() - 1];
        if dir_segs.len() >= segs.len() {
            let tail = &dir_segs[dir_segs.len() - segs.len()..];
            if tail
                .iter()
                .zip(segs.iter())
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
            {
                return true;
            }
        }
    }

    false
}

/// Returns true if `alt` matches `raw_text` using exact `=word` boundaries or substring checks.
pub fn alt_matches_text(
    raw_text: &str,
    alt: &QueryAlt,
    case_sensitive: bool,
    force_word_boundary_ascii: bool,
) -> bool {
    let eff_case_sensitive = case_sensitive && !alt.is_alias;
    let is_ascii_ident_pat = !alt.term.is_empty()
        && alt
            .term
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_');
    if (alt.word_boundary || force_word_boundary_ascii) && is_ascii_ident_pat {
        return contains_word_boundary(raw_text, &alt.term, eff_case_sensitive);
    }
    if eff_case_sensitive {
        raw_text.contains(&alt.term)
    } else {
        raw_text
            .to_ascii_lowercase()
            .contains(&alt.term.to_ascii_lowercase())
    }
}

/// Post-filter an already FTS-candidate entity for `=word` clauses and `--not` exclusions.
pub fn passes_word_and_not_filters(
    raw_text: &str,
    query: &ExpandedQuery,
    not_queries: &[ExpandedQuery],
) -> bool {
    for cl in &query.clauses {
        if cl.alts.iter().any(|a| a.word_boundary) {
            let matched = cl.alts.iter().any(|alt| {
                if alt.word_boundary {
                    alt_matches_text(raw_text, alt, false, true)
                } else {
                    alt_matches_text(raw_text, alt, false, false)
                }
            });
            if !matched {
                return false;
            }
        }
    }
    !matches_any_not(raw_text, not_queries, false)
}

/// Evaluate whether raw text matches ALL AND-clauses (for direct non-FTS matching).
pub fn matches_all_clauses(
    raw_text: &str,
    clauses: &[AndClause],
    case_sensitive: bool,
    force_word_boundary_ascii: bool,
) -> bool {
    if clauses.is_empty() {
        return false;
    }
    clauses.iter().all(|cl| {
        cl.alts
            .iter()
            .any(|alt| alt_matches_text(raw_text, alt, case_sensitive, force_word_boundary_ascii))
    })
}

/// Evaluate AND-clauses against `raw_text` using the exact same tokenization,
/// unindexable-clause skipping, and phrase rules as FTS5 (`build_fts_match`).
pub fn matches_clauses_fts_like(
    raw_text: &str,
    clauses: &[AndClause],
    allow_hex_prefix: bool,
) -> bool {
    let tok_buf = tokenize_field_for_index(raw_text);
    let doc_tokens: Vec<&str> = tok_buf.split_whitespace().collect();
    let mut active_clauses = 0usize;

    for cl in clauses {
        if !cl
            .alts
            .iter()
            .any(|alt| encode_fts_term(&alt.term).is_some())
        {
            continue;
        }
        active_clauses += 1;
        let matched = cl.alts.iter().any(|alt| {
            if tokens_match_fts_term(&doc_tokens, &alt.term) == Some(true) {
                return true;
            }
            if allow_hex_prefix {
                let t = alt.term.trim();
                if (6..=40).contains(&t.len()) && t.chars().all(|c| c.is_ascii_hexdigit()) {
                    return alt_matches_text(raw_text, alt, false, false);
                }
            }
            false
        });
        if !matched {
            return false;
        }
    }

    active_clauses > 0
}

pub fn matches_any_not(
    raw_text: &str,
    not_queries: &[ExpandedQuery],
    case_sensitive: bool,
) -> bool {
    not_queries
        .iter()
        .any(|nq| matches_all_clauses(raw_text, &nq.clauses, case_sensitive, false))
}

pub fn collect_all_query_terms(query: &ExpandedQuery) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for cl in &query.clauses {
        for alt in &cl.alts {
            let low = alt.term.to_ascii_lowercase();
            if seen.insert(low) {
                out.push(alt.term.clone());
            }
        }
    }
    for id in &query.pmi_identifiers {
        let low = id.to_ascii_lowercase();
        if seen.insert(low) {
            out.push(id.clone());
        }
    }
    out
}

pub fn parse_ymd_strict(s: &str) -> Result<String, String> {
    let trimmed = s.trim();
    if NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").is_ok() && trimmed.len() == 10 {
        Ok(trimmed.to_string())
    } else {
        Err(format!(
            "invalid date `{s}` for --since (expected YYYY-MM-DD)"
        ))
    }
}

pub fn levenshtein_ci(a: &str, b: &str) -> usize {
    let av: Vec<char> = a.to_ascii_lowercase().chars().collect();
    let bv: Vec<char> = b.to_ascii_lowercase().chars().collect();
    let m = av.len();
    let n = bv.len();
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];
    for i in 1..=m {
        curr[0] = i;
        for j in 1..=n {
            let cost = usize::from(av[i - 1] != bv[j - 1]);
            curr[j] = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[n]
}

pub fn rank_suggestions(needle: &str, candidates: &[String], limit: usize) -> Vec<String> {
    let n_low = needle.to_ascii_lowercase();
    let mut unique: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for c in candidates {
        if !c.is_empty() && seen.insert(c.clone()) {
            unique.push(c.clone());
        }
    }
    let mut scored: Vec<(usize, usize, String)> = unique
        .into_iter()
        .filter_map(|cand| {
            let c_low = cand.to_ascii_lowercase();
            let sub_bonus = usize::from(!(c_low.contains(&n_low) || n_low.contains(&c_low)));
            let dist = levenshtein_ci(&n_low, &c_low);
            let max_len = n_low.chars().count().max(c_low.chars().count()).max(1);
            let threshold = (max_len / 2).max(3);
            if sub_bonus == 0 || dist <= threshold {
                Some((sub_bonus, dist, cand))
            } else {
                None
            }
        })
        .collect();
    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    scored.into_iter().take(limit).map(|(_, _, c)| c).collect()
}

#[cfg(test)]
mod tests {
    use super::qualifier_matches_symbol;

    #[test]
    fn issue27_self_qualifier_matches_trait_impl_without_sibling_cross_talk() {
        assert!(qualifier_matches_symbol(
            "Self",
            "src/t.rs",
            "MyStruct.inherent_entry",
            "src/t.rs",
            "MyStruct.MyTrait.trait_op",
        ));
        assert!(qualifier_matches_symbol(
            "Self",
            "src/t.rs",
            "inner.MyStruct.inherent_entry",
            "src/t.rs",
            "inner.MyStruct.MyTrait.trait_op",
        ));
        assert!(qualifier_matches_symbol(
            "Self",
            "src/t.rs",
            "MyStruct.MyTrait.trait_op",
            "src/t.rs",
            "MyStruct.helper",
        ));
        assert!(!qualifier_matches_symbol(
            "Self",
            "src/t.rs",
            "inner.TypeA.f",
            "src/t.rs",
            "inner.TypeB.op",
        ));
        assert!(!qualifier_matches_symbol(
            "Self",
            "src/t.rs",
            "TypeA.MyTrait.f",
            "src/t.rs",
            "TypeB.MyTrait.op",
        ));
        assert!(!qualifier_matches_symbol(
            "Self",
            "src/t.rs",
            "OtherStruct.sibling_entry",
            "src/t.rs",
            "MyStruct.MyTrait.trait_op",
        ));
    }
}
