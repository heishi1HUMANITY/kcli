use std::collections::{HashMap, HashSet};
use std::path::Path;

use thiserror::Error;

use crate::config::{CompiledConfig, ConfigError};
use crate::store::tokenizer::split_ascii_identifier;
use crate::store::{Store, StoreError};

fn is_stop_nl_word(tok: &str) -> bool {
    matches!(
        tok,
        "the"
            | "and"
            | "for"
            | "with"
            | "from"
            | "into"
            | "that"
            | "this"
            | "when"
            | "then"
            | "than"
            | "not"
            | "are"
            | "was"
            | "were"
            | "has"
            | "have"
            | "had"
            | "will"
            | "can"
            | "use"
            | "using"
            | "fix"
            | "add"
            | "update"
            | "remove"
            | "delete"
            | "refactor"
            | "chore"
            | "feat"
            | "merge"
            | "pull"
            | "request"
            | "branch"
            | "commit"
            | "wip"
            | "stg"
            | "dev"
            | "prod"
    )
}

pub const MIN_CO_TICKET_COUNT: usize = 3;

#[derive(Debug, Error)]
pub enum CooccurError {
    #[error("config error: {0}")]
    Config(#[from] ConfigError),

    #[error("store error: {0}")]
    Store(#[from] StoreError),

    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CooccurStats {
    pub tickets_analyzed: usize,
    pub pairs_indexed: usize,
}

pub fn is_ready(_cfg: &CompiledConfig, _store: &Store) -> bool {
    true
}

/// Rebuild `term_identifier_pmi` across all reachable tickets using `MIN_CO_TICKET_COUNT`.
pub fn rebuild_pmi(cfg: &CompiledConfig, store: &Store) -> Result<CooccurStats, CooccurError> {
    rebuild_pmi_with_min_co(cfg, store, MIN_CO_TICKET_COUNT)
}

pub fn rebuild_pmi_with_min_co(
    cfg: &CompiledConfig,
    store: &Store,
    min_co_count: usize,
) -> Result<CooccurStats, CooccurError> {
    let conn = store.conn();

    // 1. Load all tickets (reachable tickets only live in `tickets` table).
    let mut ticket_stmt = conn.prepare("SELECT ticket_id, title, summary FROM tickets")?;
    let tickets = ticket_stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    if tickets.is_empty() {
        let tx = conn.unchecked_transaction()?;
        tx.execute("DELETE FROM term_identifier_pmi", [])?;
        tx.commit()?;
        return Ok(CooccurStats::default());
    }

    // 2. Load identifier tokens per ticket from commit_symbols.
    let mut ticket_idents: HashMap<String, HashSet<String>> = HashMap::new();
    {
        let mut sym_stmt = conn.prepare(
            "SELECT c.ticket_id, cs.symbol_qname, cs.symbol_name
             FROM commit_symbols cs
             JOIN commits c ON c.commit_sha = cs.commit_sha
             WHERE c.is_reachable = 1",
        )?;
        let rows = sym_stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        for (tid, qname, sname) in rows {
            let entry = ticket_idents.entry(tid).or_default();
            collect_ident_tokens(&qname, entry);
            collect_ident_tokens(&sname, entry);
        }
    }

    // 3. Add identifier tokens from ddl_events (tables altered/created by tickets).
    {
        let mut ddl_stmt = conn
            .prepare("SELECT ticket_id, table_name FROM ddl_events WHERE ticket_id IS NOT NULL")?;
        let rows = ddl_stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (tid, tbl_name) in rows {
            let entry = ticket_idents.entry(tid).or_default();
            collect_ident_tokens(&tbl_name, entry);
        }
    }

    // 4. Add identifier tokens from changed code file stems when associated with reachable commits.
    {
        let mut file_stmt = conn.prepare(
            "SELECT c.ticket_id, cf.file_path
             FROM commit_files cf
             JOIN commits c ON c.commit_sha = cf.commit_sha
             WHERE c.is_reachable = 1 AND cf.change_type != 'D'",
        )?;
        let rows = file_stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (tid, fpath) in rows {
            if cfg.is_doc_only(&fpath) {
                continue;
            }
            if let Some(stem) = Path::new(&fpath).file_stem().and_then(|s| s.to_str()) {
                let entry = ticket_idents.entry(tid).or_default();
                collect_ident_tokens(stem, entry);
            }
        }
    }

    // 5. Count document frequencies and co-occurrences across tickets having both NL & identifier terms.
    let mut df_nl: HashMap<String, usize> = HashMap::new();
    let mut df_id: HashMap<String, usize> = HashMap::new();
    let mut co_counts: HashMap<(String, String), usize> = HashMap::new();
    let mut n_docs = 0usize;

    for (tid, title, summary) in &tickets {
        let Some(idents) = ticket_idents.get(tid) else {
            continue;
        };
        if idents.is_empty() {
            continue;
        }
        let nl_terms = extract_nl_terms(title, summary, tid);
        if nl_terms.is_empty() {
            continue;
        }
        n_docs += 1;

        for w in &nl_terms {
            *df_nl.entry(w.clone()).or_insert(0) += 1;
        }
        for id in idents {
            *df_id.entry(id.clone()).or_insert(0) += 1;
        }
        for w in &nl_terms {
            for id in idents {
                if w == id {
                    continue;
                }
                *co_counts.entry((w.clone(), id.clone())).or_insert(0) += 1;
            }
        }
    }

    let min_threshold = min_co_count.max(1);
    let mut scored_rows: Vec<(String, String, i64, f64)> = Vec::new();
    if n_docs > 0 {
        let n_f = n_docs as f64;
        for ((w, id), co) in co_counts {
            if co < min_threshold {
                continue;
            }
            let c_w = *df_nl.get(&w).unwrap_or(&0) as f64;
            let c_id = *df_id.get(&id).unwrap_or(&0) as f64;
            if c_w <= 0.0 || c_id <= 0.0 {
                continue;
            }
            let ratio = ((co as f64) * n_f) / (c_w * c_id);
            let pmi = ratio.log2();
            if pmi.is_finite() && pmi > 0.0 {
                scored_rows.push((w, id, co as i64, pmi));
            }
        }
    }

    scored_rows.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.1.cmp(&b.1))
    });

    let pairs_indexed = scored_rows.len();
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM term_identifier_pmi", [])?;
    {
        let mut ins = tx.prepare(
            "INSERT INTO term_identifier_pmi (nl_term, ident_token, co_ticket_count, pmi_score)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (w, id, co, pmi) in &scored_rows {
            ins.execute(rusqlite::params![w, id, co, pmi])?;
        }
    }
    tx.commit()?;

    Ok(CooccurStats {
        tickets_analyzed: tickets.len(),
        pairs_indexed,
    })
}

fn collect_ident_tokens(raw: &str, out: &mut HashSet<String>) {
    for part in raw.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if part.len() < 3 {
            continue;
        }
        for tok in split_ascii_identifier(part) {
            if tok.len() < 3 || is_ident_noise(&tok) || tok.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            out.insert(tok);
        }
    }
}

fn is_ident_noise(tok: &str) -> bool {
    matches!(
        tok,
        "get"
            | "set"
            | "new"
            | "run"
            | "err"
            | "str"
            | "int"
            | "val"
            | "src"
            | "pub"
            | "func"
            | "test"
            | "tests"
            | "spec"
            | "impl"
            | "mod"
            | "main"
            | "lib"
            | "util"
            | "utils"
            | "common"
            | "index"
            | "data"
            | "type"
            | "init"
    )
}

fn is_kanji(ch: char) -> bool {
    let code = ch as u32;
    (0x4E00..=0x9FFF).contains(&code)
        || (0x3400..=0x4DBF).contains(&code)
        || (0xF900..=0xFAFF).contains(&code)
        || ch == '々'
        || ch == '〆'
}

fn is_katakana(ch: char) -> bool {
    let code = ch as u32;
    (0x30A1..=0x30FA).contains(&code)
        || (0x30FC..=0x30FE).contains(&code)
        || (0xFF66..=0xFF9F).contains(&code)
}

fn extract_nl_terms(title: &str, summary: &str, ticket_id: &str) -> HashSet<String> {
    let mut terms = HashSet::new();
    let tid_lower = ticket_id.to_ascii_lowercase();
    let combined = format!("{title} {summary}");

    // 1. ASCII NL words (length >= 3, excluding stop words and ticket ID parts)
    for word in combined.split(|c: char| !c.is_ascii_alphanumeric()) {
        if word.len() < 3 {
            continue;
        }
        let lower = word.to_ascii_lowercase();
        if lower == tid_lower
            || lower.chars().all(|c| c.is_ascii_digit())
            || is_stop_nl_word(&lower)
        {
            continue;
        }
        for sub in split_ascii_identifier(word) {
            if sub.len() >= 3 && !is_stop_nl_word(&sub) && !sub.chars().all(|c| c.is_ascii_digit())
            {
                terms.insert(sub);
            }
        }
    }

    // 2. CJK contiguous Kanji runs (>= 2 chars plus internal Kanji 2-grams) & Katakana runs (>= 2 chars).
    let mut cur_kanji = String::new();
    let mut cur_kata = String::new();

    let flush_kanji = |buf: &mut String, out: &mut HashSet<String>| {
        let chars: Vec<char> = buf.chars().collect();
        if chars.len() >= 2 {
            out.insert(buf.clone());
            if chars.len() > 2 {
                for w in chars.windows(2) {
                    let bi: String = w.iter().collect();
                    out.insert(bi);
                }
            }
        }
        buf.clear();
    };
    let flush_kata = |buf: &mut String, out: &mut HashSet<String>| {
        if buf.chars().count() >= 2 {
            out.insert(buf.clone());
        }
        buf.clear();
    };

    for ch in combined.chars() {
        if is_kanji(ch) {
            flush_kata(&mut cur_kata, &mut terms);
            cur_kanji.push(ch);
        } else if is_katakana(ch) {
            flush_kanji(&mut cur_kanji, &mut terms);
            cur_kata.push(ch);
        } else {
            flush_kanji(&mut cur_kanji, &mut terms);
            flush_kata(&mut cur_kata, &mut terms);
        }
    }
    flush_kanji(&mut cur_kanji, &mut terms);
    flush_kata(&mut cur_kata, &mut terms);

    terms
}
