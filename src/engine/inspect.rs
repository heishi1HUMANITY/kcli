use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::process::Command;

use crate::code_intel::{
    self, is_source_code_for_diff, list_files_at_ref, list_git_tree_blobs, read_file_text_at_ref,
    resolve_file_at_ref_ro, resolve_git_blob_by_sha_ro, validate_git_rev, BlobRef, BlobSymbol,
    SymbolKind,
};
use crate::config::{normalize_rel_path, sanitize_repo_rel_path, CompiledConfig};
use crate::format::{
    InspectBlameCommitDto, InspectBlameEntryDto, InspectBlameTicketDto, InspectChildTicketDto,
    InspectCommitDto, InspectCommitSymbolDto, InspectDbColumnDto, InspectDbTableDto, InspectDocDto,
    InspectFileOutlineDto, InspectFileRangeDto, InspectItemDto, InspectNotFoundDto, InspectOkfDto,
    InspectOkfSourceDto, InspectOutlineSymbolDto, InspectRefLocDto, InspectReportDto,
    InspectSymbolDto, InspectTicketCommitDto, InspectTicketDto,
};
use crate::okf;
use crate::store::Store;

use super::query::{qualifier_matches_symbol, rank_suggestions};
use super::{open_ro_for_query, EngineError};

#[derive(Debug, Clone)]
pub struct InspectRequest {
    pub targets: Vec<String>,
    pub git_ref: Option<String>,
    pub full: bool,
    pub grep: Option<String>,
    pub why: bool,
}

#[derive(Debug, Clone)]
enum ExplicitKind {
    Okf,
    Ticket,
    Commit,
    Db,
    Sym,
    File,
    Doc,
}

#[derive(Debug, Clone)]
enum ResolvedKind {
    Okf(String),
    Ticket(String),
    Commit(String),
    Db(String),
    FileRange(String, i64, i64),
    Symbol(SymbolMatch),
    FileOutline(String, Vec<String>),
    Doc(String),
    NotFound(String),
}

#[derive(Debug, Clone)]
struct SymbolMatch {
    file_path: String,
    sym: BlobSymbol,
    other_definitions: Vec<String>,
}

type FileParsedText = (Vec<BlobSymbol>, Vec<BlobRef>, String);

#[derive(Clone)]
struct RefBlobEntry {
    symbols: Vec<BlobSymbol>,
    refs: Vec<BlobRef>,
    text: Option<String>,
}

struct CodeIndex<'a> {
    cfg: &'a CompiledConfig,
    store: &'a Store,
    git_ref: Option<&'a str>,
    loaded_ref: bool,
    ref_files: Vec<String>,
    ref_blobs: HashMap<String, RefBlobEntry>,
}

impl<'a> CodeIndex<'a> {
    fn new(cfg: &'a CompiledConfig, store: &'a Store, git_ref: Option<&'a str>) -> Self {
        Self {
            cfg,
            store,
            git_ref,
            loaded_ref: false,
            ref_files: Vec::new(),
            ref_blobs: HashMap::new(),
        }
    }

    fn ensure_ref_loaded(&mut self) -> Result<(), EngineError> {
        if self.loaded_ref {
            return Ok(());
        }
        self.loaded_ref = true;
        if let Some(rev) = self.git_ref {
            let blobs = list_git_tree_blobs(self.cfg, rev)?;
            let mut files = Vec::with_capacity(blobs.len());
            for (rel, blob_sha) in blobs {
                if self.cfg.is_excluded(&rel) {
                    continue;
                }
                files.push(rel.clone());
                if is_source_code_for_diff(self.cfg, &rel) {
                    if let Ok(parsed) =
                        resolve_git_blob_by_sha_ro(self.cfg, self.store, &rel, &blob_sha)
                    {
                        self.ref_blobs.insert(
                            rel,
                            RefBlobEntry {
                                symbols: parsed.symbols,
                                refs: parsed.refs,
                                text: None,
                            },
                        );
                    }
                }
            }
            self.ref_files = files;
        }
        Ok(())
    }

    fn list_candidate_files(&mut self) -> Result<Vec<String>, EngineError> {
        if self.git_ref.is_some() {
            self.ensure_ref_loaded()?;
            return Ok(self.ref_files.clone());
        }
        list_files_at_ref(self.cfg, None).map_err(EngineError::from)
    }

    fn resolve_file_symbols_and_text(
        &mut self,
        rel_path: &str,
    ) -> Result<Option<FileParsedText>, EngineError> {
        if self.cfg.is_excluded(rel_path) {
            return Ok(None);
        }
        if let Some(rev) = self.git_ref {
            self.ensure_ref_loaded()?;
            if let Some(hit) = self.ref_blobs.get(rel_path).cloned() {
                if let Some(text) = hit.text {
                    return Ok(Some((hit.symbols, hit.refs, text)));
                }
                if let Some(text) =
                    read_file_text_at_ref(self.cfg, self.store, rel_path, Some(rev))?
                {
                    let syms = hit.symbols;
                    let refs = hit.refs;
                    if let Some(slot) = self.ref_blobs.get_mut(rel_path) {
                        slot.text = Some(text.clone());
                    }
                    return Ok(Some((syms, refs, text)));
                }
                return Ok(None);
            }
            if let Some((parsed, text)) =
                resolve_file_at_ref_ro(self.cfg, self.store, rel_path, Some(rev))?
            {
                self.ref_blobs.insert(
                    rel_path.to_string(),
                    RefBlobEntry {
                        symbols: parsed.symbols.clone(),
                        refs: parsed.refs.clone(),
                        text: Some(text.clone()),
                    },
                );
                return Ok(Some((parsed.symbols, parsed.refs, text)));
            }
            return Ok(None);
        }
        match resolve_file_at_ref_ro(self.cfg, self.store, rel_path, None)? {
            Some((parsed, text)) => Ok(Some((parsed.symbols, parsed.refs, text))),
            None => Ok(None),
        }
    }

    fn all_symbols(&mut self) -> Result<Vec<(String, BlobSymbol)>, EngineError> {
        if self.git_ref.is_some() {
            self.ensure_ref_loaded()?;
            let mut out = Vec::new();
            for (fp, entry) in &self.ref_blobs {
                for s in &entry.symbols {
                    out.push((fp.clone(), s.clone()));
                }
            }
            out.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.start_line.cmp(&b.1.start_line))
            });
            return Ok(out);
        }
        let mut stmt = self.store.conn().prepare(
            "SELECT w.file_path, bs.symbol_qname, bs.symbol_name, bs.kind, bs.start_line,
                    bs.doc_start_line, bs.end_line, bs.signature, bs.norm_ast_hash
             FROM worktree_stat_cache w
             JOIN blob_symbols bs ON bs.blob_sha = w.blob_sha
             ORDER BY w.file_path ASC, bs.start_line ASC",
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
        Ok(rows
            .into_iter()
            .filter(|(fp, _)| !self.cfg.is_excluded(fp))
            .collect())
    }

    fn find_callers(
        &mut self,
        target_file: &str,
        target_sym: &BlobSymbol,
    ) -> Result<Vec<(u8, String, String, i64)>, EngineError> {
        let mut raw_hits: Vec<(String, String, i64, String)> = Vec::new();

        if self.git_ref.is_some() {
            self.ensure_ref_loaded()?;
            for (fp, entry) in &self.ref_blobs {
                for r in &entry.refs {
                    if !r.is_definition
                        && r.ref_kind == "call"
                        && !r.enclosing_qname.is_empty()
                        && (r.target_name == target_sym.symbol_name
                            || r.target_name == target_sym.symbol_qname)
                    {
                        raw_hits.push((
                            fp.clone(),
                            r.enclosing_qname.clone(),
                            r.line_no,
                            r.qualifier.clone(),
                        ));
                    }
                }
            }
        } else {
            let mut stmt = self.store.conn().prepare(
                "SELECT w.file_path, r.enclosing_qname, r.line_no, r.qualifier
                 FROM worktree_stat_cache w
                 JOIN blob_refs r ON r.blob_sha = w.blob_sha
                 WHERE r.is_definition = 0
                   AND r.ref_kind = 'call'
                   AND r.enclosing_qname != ''
                   AND (r.target_name = ?1 OR r.target_name = ?2)",
            )?;
            raw_hits = stmt
                .query_map([&target_sym.symbol_name, &target_sym.symbol_qname], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
        }

        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut ranked = Vec::new();
        for (fp, enc, line_no, qual) in raw_hits {
            if self.cfg.is_excluded(&fp) {
                continue;
            }
            if fp == target_file && enc == target_sym.symbol_qname {
                continue;
            }
            if !qualifier_matches_symbol(&qual, target_file, &target_sym.symbol_qname, &fp, &enc) {
                continue;
            }
            if !seen.insert((fp.clone(), enc.clone())) {
                continue;
            }
            let prio = match super::classify_role(self.cfg, &fp).as_deref() {
                Some("entrypoint") => 0u8,
                Some("test") => 2u8,
                _ => 1u8,
            };
            ranked.push((prio, fp, enc, line_no));
        }
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.3.cmp(&b.3))
        });
        ranked.truncate(5);
        Ok(ranked)
    }

    fn find_callees(
        &mut self,
        target_file: &str,
        target_sym: &BlobSymbol,
        refs: &[BlobRef],
    ) -> Result<Vec<String>, EngineError> {
        let all_syms = self.all_symbols()?;
        let mut by_name: HashMap<String, Vec<(String, BlobSymbol)>> = HashMap::new();
        let mut by_qname: HashMap<String, Vec<(String, BlobSymbol)>> = HashMap::new();
        for (fp, s) in all_syms {
            if s.kind != SymbolKind::Callable {
                continue;
            }
            by_name
                .entry(s.symbol_name.clone())
                .or_default()
                .push((fp.clone(), s.clone()));
            by_qname
                .entry(s.symbol_qname.clone())
                .or_default()
                .push((fp, s));
        }

        let target_c = target_sym.symbol_qname.rsplit_once('.').map(|x| x.0);
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for r in refs {
            if r.enclosing_qname != target_sym.symbol_qname
                || r.is_definition
                || r.ref_kind != "call"
            {
                continue;
            }

            let mut matched: Vec<&(String, BlobSymbol)> = Vec::new();
            for list in [by_qname.get(&r.target_name), by_name.get(&r.target_name)]
                .into_iter()
                .flatten()
            {
                for cand in list {
                    if cand.0 == target_file && cand.1.symbol_qname == target_sym.symbol_qname {
                        continue;
                    }
                    if qualifier_matches_symbol(
                        &r.qualifier,
                        &cand.0,
                        &cand.1.symbol_qname,
                        target_file,
                        &r.enclosing_qname,
                    ) {
                        matched.push(cand);
                    }
                }
            }

            if matched.is_empty() {
                continue;
            }
            matched.sort_by_key(|(cfp, csym)| {
                let diff_file = usize::from(cfp != target_file);
                let cand_c = csym.symbol_qname.rsplit_once('.').map(|x| x.0);
                let diff_container =
                    usize::from(!(diff_file == 0 && target_c.is_some() && target_c == cand_c));
                let is_test =
                    usize::from(super::classify_role(self.cfg, cfp).as_deref() == Some("test"));
                (
                    diff_file,
                    diff_container,
                    is_test,
                    cfp.clone(),
                    csym.symbol_qname.clone(),
                )
            });

            if let Some((dfp, dsym)) = matched.first() {
                let key = format!("{dfp}::{}", dsym.symbol_qname);
                if seen.insert(key) {
                    out.push(format!(
                        "{}::{}",
                        self.cfg.strip_display_prefix(dfp),
                        dsym.symbol_qname
                    ));
                    if out.len() >= 5 {
                        break;
                    }
                }
            }
        }
        Ok(out)
    }

    fn find_symbol_refs(
        &mut self,
        target_file: &str,
        target_sym: &BlobSymbol,
    ) -> Result<Vec<InspectRefLocDto>, EngineError> {
        let mut raw: Vec<(String, i64, String, bool)> = Vec::new();
        if self.git_ref.is_some() {
            self.ensure_ref_loaded()?;
            for (fp, entry) in &self.ref_blobs {
                for r in &entry.refs {
                    if (r.target_name == target_sym.symbol_name
                        || r.target_name == target_sym.symbol_qname)
                        && !matches!(r.ref_kind.as_str(), "local_decl" | "string")
                    {
                        raw.push((
                            fp.clone(),
                            r.line_no,
                            r.enclosing_qname.clone(),
                            r.is_definition,
                        ));
                    }
                }
            }
        } else {
            let mut stmt = self.store.conn().prepare(
                "SELECT w.file_path, r.line_no, r.enclosing_qname, r.is_definition
                 FROM worktree_stat_cache w
                 JOIN blob_refs r ON r.blob_sha = w.blob_sha
                 WHERE (r.target_name = ?1 OR r.target_name = ?2)
                   AND r.ref_kind NOT IN ('local_decl', 'string')
                 ORDER BY r.is_definition DESC, w.file_path ASC, r.line_no ASC
                 LIMIT 30",
            )?;
            raw = stmt
                .query_map([&target_sym.symbol_name, &target_sym.symbol_qname], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)? != 0,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
        }

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for (fp, ln, enc, is_def) in raw {
            if self.cfg.is_excluded(&fp) {
                continue;
            }
            let effective_def = is_def || (fp == target_file && ln == target_sym.start_line);
            if seen.insert((fp.clone(), ln)) {
                out.push(InspectRefLocDto {
                    display_path: self.cfg.strip_display_prefix(&fp),
                    line_no: ln,
                    enclosing_qname: enc,
                    is_definition: effective_def,
                });
            }
            if out.len() >= 15 {
                break;
            }
        }
        out.sort_by(|a, b| {
            b.is_definition
                .cmp(&a.is_definition)
                .then_with(|| a.display_path.cmp(&b.display_path))
                .then_with(|| a.line_no.cmp(&b.line_no))
        });
        Ok(out)
    }
}

pub fn run_inspect(start_dir: &Path, req: InspectRequest) -> Result<InspectReportDto, EngineError> {
    if req.targets.is_empty() {
        return Err(EngineError::Runtime(
            "inspect requires at least one target".to_string(),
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

    let (store, sync_in_progress) = open_ro_for_query(&cfg)?;
    let mut code_idx = CodeIndex::new(&cfg, &store, req.git_ref.as_deref());
    let mut ref_docs_cache: Option<Vec<crate::doc_ingest::ParsedDocSection>> = None;

    let mut resolved = Vec::with_capacity(req.targets.len());
    let mut ticket_count = 0usize;
    for raw in &req.targets {
        let kind = resolve_target(
            &cfg,
            &store,
            &mut code_idx,
            req.git_ref.as_deref(),
            &mut ref_docs_cache,
            raw,
        )?;
        if matches!(kind, ResolvedKind::Ticket(_)) {
            ticket_count += 1;
        }
        resolved.push(kind);
    }
    let compare_mode = ticket_count >= 2;

    let mut items = Vec::with_capacity(resolved.len());
    for kind in resolved {
        let item = match kind {
            ResolvedKind::Okf(cid) => build_okf_item(&cfg, &store, &cid, &req)?,
            ResolvedKind::Ticket(tid) => build_ticket_item(&cfg, &store, &tid, &req, compare_mode)?,
            ResolvedKind::Commit(sha) => build_commit_item(&cfg, &store, &sha)?,
            ResolvedKind::Db(tname) => build_db_item(&cfg, &store, &tname)?,
            ResolvedKind::FileRange(fp, s, e) => {
                build_file_range_item(&cfg, &mut code_idx, &fp, s, e, &req)?
            }
            ResolvedKind::Symbol(sm) => build_symbol_item(&cfg, &store, &mut code_idx, sm, &req)?,
            ResolvedKind::FileOutline(fp, cands) => {
                build_file_outline_item(&cfg, &mut code_idx, &fp, cands, &req)?
            }
            ResolvedKind::Doc(sid) => {
                build_doc_item(&cfg, &store, &sid, &req, ref_docs_cache.as_deref())?
            }
            ResolvedKind::NotFound(raw) => build_not_found_item(&cfg, &store, &mut code_idx, &raw)?,
        };
        items.push(item);
    }

    Ok(InspectReportDto {
        sync_in_progress,
        git_ref: req.git_ref,
        items,
    })
}

fn split_explicit_prefix(raw: &str) -> (Option<ExplicitKind>, &str) {
    let trimmed = raw.trim();
    if let Some((pfx, rest)) = trimmed.split_once(':') {
        if rest.starts_with(':') {
            return (None, trimmed);
        }
        let rest_t = rest.trim();
        let kind = match pfx.to_ascii_lowercase().as_str() {
            "okf" => Some(ExplicitKind::Okf),
            "ticket" => Some(ExplicitKind::Ticket),
            "commit" => Some(ExplicitKind::Commit),
            "db" => Some(ExplicitKind::Db),
            "sym" => Some(ExplicitKind::Sym),
            "file" => Some(ExplicitKind::File),
            "doc" => Some(ExplicitKind::Doc),
            _ => None,
        };
        if let Some(k) = kind {
            if !rest_t.is_empty() {
                return (Some(k), rest_t);
            }
        }
    }
    (None, trimmed)
}

fn resolve_target(
    cfg: &CompiledConfig,
    store: &Store,
    code_idx: &mut CodeIndex<'_>,
    git_ref: Option<&str>,
    ref_docs_cache: &mut Option<Vec<crate::doc_ingest::ParsedDocSection>>,
    raw: &str,
) -> Result<ResolvedKind, EngineError> {
    let (explicit, spec) = split_explicit_prefix(raw);
    if spec.is_empty() {
        return Ok(ResolvedKind::NotFound(raw.to_string()));
    }

    match explicit {
        Some(ExplicitKind::Okf) => {
            return Ok(resolve_okf(cfg, store, spec)
                .map(ResolvedKind::Okf)
                .unwrap_or_else(|| ResolvedKind::NotFound(raw.to_string())));
        }
        Some(ExplicitKind::Ticket) => {
            return Ok(resolve_ticket(store, spec)
                .map(ResolvedKind::Ticket)
                .unwrap_or_else(|| ResolvedKind::NotFound(raw.to_string())));
        }
        Some(ExplicitKind::Commit) => {
            return Ok(resolve_commit(cfg, store, spec)
                .map(ResolvedKind::Commit)
                .unwrap_or_else(|| ResolvedKind::NotFound(raw.to_string())));
        }
        Some(ExplicitKind::Db) => {
            return Ok(resolve_db_table(store, spec)
                .map(ResolvedKind::Db)
                .unwrap_or_else(|| ResolvedKind::NotFound(raw.to_string())));
        }
        Some(ExplicitKind::Sym) => {
            return Ok(resolve_symbol(cfg, code_idx, spec)?
                .map(ResolvedKind::Symbol)
                .unwrap_or_else(|| ResolvedKind::NotFound(raw.to_string())));
        }
        Some(ExplicitKind::File) => {
            if let Some((fp, s, e)) = resolve_file_range(cfg, code_idx, spec)? {
                return Ok(ResolvedKind::FileRange(fp, s, e));
            }
            if let Some((fp, ambig)) = resolve_file_path(cfg, code_idx, spec)? {
                return Ok(ResolvedKind::FileOutline(fp, ambig));
            }
            return Ok(ResolvedKind::NotFound(raw.to_string()));
        }
        Some(ExplicitKind::Doc) => {
            return Ok(resolve_doc(cfg, store, git_ref, ref_docs_cache, spec)?
                .map(ResolvedKind::Doc)
                .unwrap_or_else(|| ResolvedKind::NotFound(raw.to_string())));
        }
        None => {}
    }

    // Priority auto-resolver:
    // 1. OKF concept
    if let Some(cid) = resolve_okf(cfg, store, spec) {
        return Ok(ResolvedKind::Okf(cid));
    }
    // 2. Ticket ID
    if let Some(tid) = resolve_ticket(store, spec) {
        return Ok(ResolvedKind::Ticket(tid));
    }
    // 3. Git commit SHA (7..40 hex chars)
    if let Some(sha) = resolve_commit(cfg, store, spec) {
        return Ok(ResolvedKind::Commit(sha));
    }
    // 4. DB table name
    if let Some(tbl) = resolve_db_table(store, spec) {
        return Ok(ResolvedKind::Db(tbl));
    }
    // 5. <path>:<start>-<end>
    if let Some((fp, s, e)) = resolve_file_range(cfg, code_idx, spec)? {
        return Ok(ResolvedKind::FileRange(fp, s, e));
    }
    // 6. <path>::<symbol> or single symbol name
    if let Some(sm) = resolve_symbol(cfg, code_idx, spec)? {
        return Ok(ResolvedKind::Symbol(sm));
    }
    // 7. Existing file path
    if let Some((fp, ambig)) = resolve_file_path(cfg, code_idx, spec)? {
        return Ok(ResolvedKind::FileOutline(fp, ambig));
    }
    // 8. Product doc section fallback
    if let Some(sid) = resolve_doc(cfg, store, git_ref, ref_docs_cache, spec)? {
        return Ok(ResolvedKind::Doc(sid));
    }

    Ok(ResolvedKind::NotFound(spec.to_string()))
}

fn resolve_okf(cfg: &CompiledConfig, store: &Store, spec: &str) -> Option<String> {
    let mut cands = vec![spec.to_string()];
    if let Ok(norm) = okf::normalize_concept_arg(cfg, spec, false) {
        if !cands.contains(&norm) {
            cands.push(norm);
        }
    }
    for cand in cands {
        if let Ok((cid, fpath)) = store.conn().query_row(
            "SELECT concept_id, file_path FROM okf_concepts WHERE concept_id = ?1",
            [&cand],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        ) {
            if !cfg.is_excluded(&fpath) {
                return Some(cid);
            }
        }
    }
    None
}

fn resolve_ticket(store: &Store, spec: &str) -> Option<String> {
    let trimmed = spec.trim();
    if let Ok(tid) = store.conn().query_row(
        "SELECT ticket_id FROM tickets WHERE ticket_id = ?1",
        [trimmed],
        |r| r.get::<_, String>(0),
    ) {
        return Some(tid);
    }
    if let Ok(mut stmt) = store
        .conn()
        .prepare("SELECT ticket_id FROM tickets WHERE LOWER(ticket_id) = LOWER(?1)")
    {
        if let Ok(rows) = stmt.query_map([trimmed], |r| r.get::<_, String>(0)) {
            let matches: Vec<String> = rows.flatten().collect();
            if matches.len() == 1 {
                return Some(matches[0].clone());
            }
        }
    }
    let pr_num = trimmed
        .strip_prefix('#')
        .or_else(|| {
            trimmed
                .strip_prefix("pr:")
                .or_else(|| trimmed.strip_prefix("PR:"))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()));
    if let Some(num) = pr_num {
        let synth = format!("pr:{num}");
        if let Ok(tid) = store.conn().query_row(
            "SELECT ticket_id FROM tickets WHERE LOWER(ticket_id) = LOWER(?1)",
            [&synth],
            |r| r.get::<_, String>(0),
        ) {
            return Some(tid);
        }
        let pat = format!("%,{num},%");
        if let Ok(mut stmt) = store.conn().prepare(
            "SELECT ticket_id FROM tickets WHERE (',' || REPLACE(pr_numbers, ' ', '') || ',') LIKE ?1",
        ) {
            if let Ok(rows) = stmt.query_map([&pat], |r| r.get::<_, String>(0)) {
                let matches: Vec<String> = rows.flatten().collect();
                if matches.len() == 1 {
                    return Some(matches[0].clone());
                }
            }
        }
    }
    None
}

fn resolve_commit(cfg: &CompiledConfig, store: &Store, spec: &str) -> Option<String> {
    let trimmed = spec.trim();
    if !(7..=40).contains(&trimmed.len()) || !trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let pat = format!("{}%", trimmed.to_ascii_lowercase());
    if let Ok(mut stmt) = store
        .conn()
        .prepare("SELECT commit_sha FROM commits WHERE LOWER(commit_sha) LIKE ?1 LIMIT 2")
    {
        if let Ok(rows) = stmt.query_map([&pat], |r| r.get::<_, String>(0)) {
            let hits: Vec<String> = rows.flatten().collect();
            if hits.len() == 1 {
                return Some(hits[0].clone());
            }
        }
    }
    let clean = validate_git_rev(trimmed).ok()?;
    let target = format!("{clean}^{{commit}}");
    let out = Command::new("git")
        .arg("-C")
        .arg(&cfg.repo_root)
        .args(["rev-parse", "--verify", "--quiet", &target])
        .output()
        .ok()?;
    if out.status.success() {
        let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!sha.is_empty()).then_some(sha)
    } else {
        None
    }
}

fn resolve_db_table(store: &Store, spec: &str) -> Option<String> {
    store
        .conn()
        .query_row(
            "SELECT table_name FROM db_tables WHERE LOWER(table_name) = LOWER(?1)",
            [spec],
            |r| r.get::<_, String>(0),
        )
        .ok()
}

fn expand_path_candidates(cfg: &CompiledConfig, raw_path: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(norm) = sanitize_repo_rel_path(raw_path) {
        if !norm.is_empty() && !cfg.is_excluded(&norm) {
            out.push(norm.clone());
        }
        for pfx in &cfg.raw.paths.strip_prefixes {
            if let Some(pnorm) = sanitize_repo_rel_path(pfx) {
                if !pnorm.is_empty() {
                    let cand = format!("{pnorm}/{norm}");
                    if !cfg.is_excluded(&cand) && !out.contains(&cand) {
                        out.push(cand);
                    }
                }
            }
        }
    }
    out
}

fn resolve_file_path(
    cfg: &CompiledConfig,
    code_idx: &mut CodeIndex<'_>,
    spec: &str,
) -> Result<Option<(String, Vec<String>)>, EngineError> {
    let all_files = code_idx.list_candidate_files()?;
    let file_set: HashSet<&String> = all_files.iter().collect();

    for cand in expand_path_candidates(cfg, spec) {
        if file_set.contains(&cand) {
            return Ok(Some((cand, Vec::new())));
        }
    }

    let norm_spec = normalize_rel_path(spec);
    if norm_spec.is_empty() {
        return Ok(None);
    }
    let suffix_slash = format!("/{norm_spec}");
    let mut matches: Vec<String> = all_files
        .iter()
        .filter(|f| !cfg.is_excluded(f))
        .filter(|f| *f == &norm_spec || f.ends_with(&suffix_slash))
        .cloned()
        .collect();
    if matches.is_empty() {
        matches = all_files
            .iter()
            .filter(|f| !cfg.is_excluded(f))
            .filter(|f| {
                Path::new(f)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|st| st.eq_ignore_ascii_case(&norm_spec))
            })
            .cloned()
            .collect();
    }
    matches.sort();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some((
            matches.into_iter().next().unwrap_or_default(),
            Vec::new(),
        ))),
        _ => Ok(Some((spec.trim().to_string(), matches))),
    }
}

fn resolve_file_range(
    cfg: &CompiledConfig,
    code_idx: &mut CodeIndex<'_>,
    spec: &str,
) -> Result<Option<(String, i64, i64)>, EngineError> {
    let Some((raw_path, range_str)) = spec.rsplit_once(':') else {
        return Ok(None);
    };
    let (start_s, end_s) = match range_str.split_once('-') {
        Some((a, b)) => (a, b),
        None => (range_str, range_str),
    };
    let Ok(start) = start_s.trim().parse::<i64>() else {
        return Ok(None);
    };
    let Ok(end) = end_s.trim().parse::<i64>() else {
        return Ok(None);
    };
    if start < 1 || end < start {
        return Ok(None);
    }
    if let Some((fp, ambig)) = resolve_file_path(cfg, code_idx, raw_path)? {
        if ambig.is_empty() && !fp.is_empty() {
            return Ok(Some((fp, start, end)));
        }
    }
    Ok(None)
}

fn file_matches_module_hint(file_path: &str, mod_hint: &str) -> bool {
    let segs: Vec<&str> = mod_hint
        .split("::")
        .flat_map(|s| s.split('/'))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if segs.is_empty() {
        return false;
    }
    let norm_fp = file_path.replace('\\', "/");
    let raw_comps: Vec<&str> = norm_fp.split('/').filter(|s| !s.is_empty()).collect();
    if raw_comps.is_empty() {
        return false;
    }
    let last_comp = raw_comps[raw_comps.len() - 1];
    let last_stem = Path::new(last_comp)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(last_comp);

    let mut path_segs: Vec<&str> = raw_comps[..raw_comps.len() - 1].to_vec();
    path_segs.push(last_stem);

    if path_segs.len() >= segs.len() {
        let tail = &path_segs[path_segs.len() - segs.len()..];
        if tail
            .iter()
            .zip(segs.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            return true;
        }
        for win in path_segs.windows(segs.len()) {
            if win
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

fn resolve_symbol(
    cfg: &CompiledConfig,
    code_idx: &mut CodeIndex<'_>,
    spec: &str,
) -> Result<Option<SymbolMatch>, EngineError> {
    // Support `<path>::<sym>` or `<path>#<sym>`
    for sep in ["::", "#"] {
        if let Some((left, right)) = spec.split_once(sep) {
            let right_t = right.trim();
            if !right_t.is_empty() {
                if let Some((fp, ambig)) = resolve_file_path(cfg, code_idx, left.trim())? {
                    if ambig.is_empty() && !fp.is_empty() {
                        if let Some((syms, _, _)) = code_idx.resolve_file_symbols_and_text(&fp)? {
                            if let Some(m) = pick_best_symbol_in_list(&fp, &syms, right_t) {
                                return Ok(Some(m));
                            }
                        }
                    }
                }
            }
        }
    }

    // Match across workspace or --ref symbols
    let all = code_idx.all_symbols()?;
    let spec_dot = spec.replace("::", ".");
    let mut exact_q: Vec<(String, BlobSymbol)> = Vec::new();
    let mut scoped_m: Vec<(String, BlobSymbol)> = Vec::new();
    let mut exact_n: Vec<(String, BlobSymbol)> = Vec::new();
    let mut suffix_m: Vec<(String, BlobSymbol)> = Vec::new();
    let dot_suffix = format!(".{spec_dot}");
    let col_suffix = format!("::{spec}");
    let mod_sym_split = spec
        .rsplit_once("::")
        .map(|(l, r)| (l.trim(), r.trim(), r.trim().replace("::", ".")));

    for (fp, sym) in all {
        if sym.symbol_qname == spec || sym.symbol_qname == spec_dot {
            exact_q.push((fp, sym));
            continue;
        }
        if let Some((mod_part, sym_part, ref sym_part_dot)) = mod_sym_split {
            if !mod_part.is_empty()
                && !sym_part.is_empty()
                && file_matches_module_hint(&fp, mod_part)
                && (sym.symbol_qname == sym_part
                    || sym.symbol_qname == *sym_part_dot
                    || sym.symbol_name == sym_part
                    || sym.symbol_qname.ends_with(&format!(".{sym_part_dot}")))
            {
                scoped_m.push((fp, sym));
                continue;
            }
        }
        if sym.symbol_name == spec || sym.symbol_name == spec_dot {
            exact_n.push((fp, sym));
        } else if sym.symbol_qname.ends_with(&dot_suffix) || sym.symbol_qname.ends_with(&col_suffix)
        {
            suffix_m.push((fp, sym));
        }
    }

    let mut chosen_list = if !exact_q.is_empty() {
        exact_q
    } else if !scoped_m.is_empty() {
        scoped_m
    } else if !exact_n.is_empty() {
        exact_n
    } else {
        suffix_m
    };

    if chosen_list.is_empty() {
        return Ok(None);
    }

    chosen_list.sort_by_key(|(fp, sym)| {
        let role_rank = match super::classify_role(cfg, fp).as_deref() {
            Some("test") => 2u8,
            Some("entrypoint") => 0u8,
            _ => 1u8,
        };
        let kind_rank = match sym.kind {
            SymbolKind::Callable => 0u8,
            SymbolKind::Container => 1u8,
            SymbolKind::Value => 2u8,
        };
        (role_rank, kind_rank, fp.clone(), sym.start_line)
    });

    let (primary_fp, primary_sym) = chosen_list.remove(0);
    let others = chosen_list
        .into_iter()
        .take(5)
        .map(|(fp, s)| {
            format!(
                "{}:{} :: {}",
                cfg.strip_display_prefix(&fp),
                s.start_line,
                s.symbol_qname
            )
        })
        .collect();
    Ok(Some(SymbolMatch {
        file_path: primary_fp,
        sym: primary_sym,
        other_definitions: others,
    }))
}

fn pick_best_symbol_in_list(
    file_path: &str,
    syms: &[BlobSymbol],
    sym_target: &str,
) -> Option<SymbolMatch> {
    let target_dot = sym_target.replace("::", ".");
    let mut exact_q = Vec::new();
    let mut exact_n = Vec::new();
    let mut suffix = Vec::new();
    let dot_s = format!(".{target_dot}");
    let col_s = format!("::{sym_target}");

    for s in syms {
        if s.symbol_qname == sym_target || s.symbol_qname == target_dot {
            exact_q.push(s.clone());
        } else if s.symbol_name == sym_target || s.symbol_name == target_dot {
            exact_n.push(s.clone());
        } else if s.symbol_qname.ends_with(&dot_s) || s.symbol_qname.ends_with(&col_s) {
            suffix.push(s.clone());
        }
    }
    let list = if !exact_q.is_empty() {
        exact_q
    } else if !exact_n.is_empty() {
        exact_n
    } else {
        suffix
    };
    list.into_iter().next().map(|sym| SymbolMatch {
        file_path: file_path.to_string(),
        sym,
        other_definitions: Vec::new(),
    })
}

fn resolve_doc(
    cfg: &CompiledConfig,
    store: &Store,
    git_ref: Option<&str>,
    ref_docs_cache: &mut Option<Vec<crate::doc_ingest::ParsedDocSection>>,
    spec: &str,
) -> Result<Option<String>, EngineError> {
    if let Some(rev) = git_ref {
        if ref_docs_cache.is_none() {
            *ref_docs_cache = Some(super::load_doc_sections_at_ref(cfg, store, rev)?);
        }
        let secs = ref_docs_cache.as_deref().unwrap_or(&[]);
        for sec in secs {
            if sec.section_id == spec && !cfg.is_excluded(&sec.file_path) {
                return Ok(Some(sec.section_id.clone()));
            }
        }
        let mut sorted: Vec<&crate::doc_ingest::ParsedDocSection> = secs
            .iter()
            .filter(|s| !cfg.is_excluded(&s.file_path))
            .collect();
        sorted.sort_by(|a, b| {
            a.file_path
                .cmp(&b.file_path)
                .then_with(|| a.start_line.cmp(&b.start_line))
        });
        let spec_l = spec.to_ascii_lowercase();
        for sec in sorted {
            if sec.section_id.eq_ignore_ascii_case(&spec_l)
                || sec.file_path.eq_ignore_ascii_case(&spec_l)
                || cfg
                    .strip_display_prefix(&sec.file_path)
                    .eq_ignore_ascii_case(&spec_l)
                || sec.doc_name.eq_ignore_ascii_case(&spec_l)
                || sec.heading_path.to_ascii_lowercase().contains(&spec_l)
            {
                return Ok(Some(sec.section_id.clone()));
            }
        }
        return Ok(None);
    }

    if let Ok((sid, fp)) = store.conn().query_row(
        "SELECT section_id, file_path FROM doc_sections WHERE section_id = ?1",
        [spec],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    ) {
        if !cfg.is_excluded(&fp) {
            return Ok(Some(sid));
        }
    }

    let Ok(mut stmt) = store
        .conn()
        .prepare("SELECT section_id, doc_name, file_path, heading_path FROM doc_sections ORDER BY file_path, start_line")
    else {
        return Ok(None);
    };
    let Ok(mapped) = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    else {
        return Ok(None);
    };
    let rows: Vec<(String, String, String, String)> = mapped.flatten().collect();
    let spec_l = spec.to_ascii_lowercase();
    for (sid, dname, fp, hpath) in rows {
        if cfg.is_excluded(&fp) {
            continue;
        }
        if sid.eq_ignore_ascii_case(&spec_l)
            || fp.eq_ignore_ascii_case(&spec_l)
            || cfg.strip_display_prefix(&fp).eq_ignore_ascii_case(&spec_l)
            || dname.eq_ignore_ascii_case(&spec_l)
            || hpath.to_ascii_lowercase().contains(&spec_l)
        {
            return Ok(Some(sid));
        }
    }
    Ok(None)
}

fn extract_issue_source_id(msg: &str) -> Option<&str> {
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

fn build_okf_item(
    cfg: &CompiledConfig,
    store: &Store,
    cid: &str,
    req: &InspectRequest,
) -> Result<InspectItemDto, EngineError> {
    let (
        file_path,
        concept_type,
        title,
        description,
        status,
        superseded_by,
        trust_tier,
        tags,
        aliases,
        body_text,
    ) = store.conn().query_row(
        "SELECT file_path, concept_type, title, description, status, superseded_by, trust_tier,
                    tags_text, aliases_text, body_text
             FROM okf_concepts WHERE concept_id = ?1",
        [cid],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
            ))
        },
    )?;

    let check_rep = okf::check_bundle(cfg, store, &[cid.to_string()], req.git_ref.as_deref())?;
    let mut source_issues: HashMap<String, String> = HashMap::new();
    for iss in &check_rep.issues {
        if let Some(sid) = extract_issue_source_id(&iss.message) {
            source_issues
                .entry(sid.to_string())
                .or_insert_with(|| iss.code.clone());
        }
    }
    let freshness = if check_rep.issues.is_empty() {
        "FRESH".to_string()
    } else {
        format!("STALE ({} issues)", check_rep.issues.len())
    };

    let mut s_stmt = store.conn().prepare(
        "SELECT source_id, resource_uri, title FROM okf_sources WHERE concept_id = ?1 ORDER BY rowid ASC",
    )?;
    let sources: Vec<InspectOkfSourceDto> = s_stmt
        .query_map([cid], |r| {
            let id: String = r.get(0)?;
            let resource: String = r.get(1)?;
            let stitle: String = r.get(2)?;
            let status = source_issues
                .get(&id)
                .cloned()
                .unwrap_or_else(|| "FRESH".to_string());
            Ok(InspectOkfSourceDto {
                id,
                resource,
                title: stitle,
                status,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut l_stmt = store.conn().prepare(
        "SELECT to_concept_id FROM okf_links WHERE from_concept_id = ?1 ORDER BY to_concept_id ASC",
    )?;
    let links: Vec<String> = l_stmt
        .query_map([cid], |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?;

    let (body, truncated) =
        filter_or_truncate_text(&body_text, req.grep.as_deref(), req.full, 3000);

    Ok(InspectItemDto::Okf(InspectOkfDto {
        concept_id: cid.to_string(),
        file_path,
        concept_type,
        trust_tier,
        status,
        superseded_by,
        title,
        description,
        tags,
        aliases,
        freshness,
        sources,
        links,
        body,
        truncated,
    }))
}

fn build_ticket_item(
    cfg: &CompiledConfig,
    store: &Store,
    tid: &str,
    req: &InspectRequest,
    compare_mode: bool,
) -> Result<InspectItemDto, EngineError> {
    let (title, summary, search_body, is_synthetic, parent_ticket_id, release_targets, pr_numbers, first_date, last_date, code_commit_count, other_commit_count, total_effective_loc) =
        store.conn().query_row(
            "SELECT title, summary, search_body, is_synthetic, parent_ticket_id, release_targets,
                    pr_numbers, first_date, last_date, code_commit_count, other_commit_count, total_effective_loc
             FROM tickets WHERE ticket_id = ?1",
            [tid],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)? != 0,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, i64>(10)?,
                    r.get::<_, i64>(11)?,
                ))
            },
        )?;

    let mut c_stmt = store.conn().prepare(
        "SELECT commit_sha, substr(commit_sha, 1, 7), author_date, commit_kind, subject
         FROM commits
         WHERE ticket_id = ?1 AND is_reachable = 1
         ORDER BY author_date ASC, commit_sha ASC",
    )?;
    let raw_commits: Vec<(String, String, String, String, String)> = c_stmt
        .query_map([tid], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut omitted_doc_only = 0usize;
    let mut omitted_revert = 0usize;
    let mut omitted_reapply = 0usize;
    let mut selected_commits = Vec::new();

    for (sha, sha7, adate, kind, subj) in raw_commits {
        if compare_mode {
            match kind.as_str() {
                "doc_only" => {
                    omitted_doc_only += 1;
                    continue;
                }
                "revert" => {
                    omitted_revert += 1;
                    continue;
                }
                "reapply" => {
                    omitted_reapply += 1;
                    continue;
                }
                _ => {}
            }
        }

        let eff_loc: i64 = store.conn().query_row(
            "SELECT COALESCE(SUM(added_lines + deleted_lines), 0)
             FROM commit_symbols WHERE commit_sha = ?1",
            [&sha],
            |r| r.get(0),
        )?;
        let mut sym_stmt = store.conn().prepare(
            "SELECT cs.file_path, cs.symbol_qname FROM commit_symbols cs
             WHERE cs.commit_sha = ?1
             ORDER BY (cs.added_lines + cs.deleted_lines) DESC, cs.symbol_qname ASC",
        )?;
        let top_symbols: Vec<String> = sym_stmt
            .query_map([&sha], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .flatten()
            .filter(|(fp, _)| !cfg.is_excluded(fp))
            .map(|(_, q)| q)
            .take(4)
            .collect();

        selected_commits.push(InspectTicketCommitDto {
            sha7,
            date: adate,
            commit_kind: kind,
            subject: subj,
            effective_loc: eff_loc,
            top_symbols,
        });
    }

    let commits_total = selected_commits.len();
    if compare_mode {
        selected_commits.sort_by(|a, b| {
            b.effective_loc
                .cmp(&a.effective_loc)
                .then_with(|| b.date.cmp(&a.date))
        });
        selected_commits.truncate(4);
        strip_common_subject_prefix(&mut selected_commits);
    } else {
        if !req.full {
            selected_commits.truncate(40);
        }
        strip_common_subject_prefix(&mut selected_commits);
    }

    let (child_tickets, child_tickets_total, child_tickets_truncated) = if compare_mode {
        (Vec::new(), 0, false)
    } else {
        let mut ch_stmt = store.conn().prepare(
            "SELECT ticket_id, last_date, title
             FROM tickets
             WHERE parent_ticket_id = ?1
             ORDER BY last_date DESC, ticket_id ASC",
        )?;
        let all_children: Vec<InspectChildTicketDto> = ch_stmt
            .query_map([tid], |r| {
                Ok(InspectChildTicketDto {
                    ticket_id: r.get(0)?,
                    last_date: r.get(1)?,
                    title: r.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let total = all_children.len();
        let cap = if req.full {
            usize::MAX
        } else {
            cfg.raw.limits.tail_ids_limit
        };
        let trunc = total > cap;
        let shown: Vec<InspectChildTicketDto> = all_children.into_iter().take(cap).collect();
        (shown, total, trunc)
    };

    let sym_limit = if compare_mode { 15 } else { 30 };
    let mut cs_stmt = store.conn().prepare(
        "SELECT cs.file_path, cs.symbol_qname
         FROM commit_symbols cs
         JOIN commits c ON c.commit_sha = cs.commit_sha
         WHERE c.ticket_id = ?1 AND c.is_reachable = 1 AND c.commit_kind != 'reapply'
         GROUP BY cs.file_path, cs.symbol_qname
         ORDER BY SUM(cs.added_lines + cs.deleted_lines) DESC, cs.symbol_qname ASC",
    )?;
    let changed_symbols: Vec<String> = cs_stmt
        .query_map([tid], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .flatten()
        .filter(|(fp, _)| !cfg.is_excluded(fp))
        .take(sym_limit)
        .map(|(_, q)| q)
        .collect();

    let mut cf_stmt = store.conn().prepare(
        "SELECT DISTINCT cf.file_path
         FROM commit_files cf
         JOIN commits c ON c.commit_sha = cf.commit_sha
         WHERE c.ticket_id = ?1 AND c.is_reachable = 1
         ORDER BY cf.file_path ASC",
    )?;
    let all_changed_files: Vec<String> = cf_stmt
        .query_map([tid], |r| r.get::<_, String>(0))?
        .flatten()
        .filter(|fp| !cfg.is_excluded(fp))
        .map(|fp| cfg.strip_display_prefix(&fp))
        .collect();
    let changed_files_total = all_changed_files.len();
    let file_cap = if compare_mode {
        30
    } else if req.full {
        usize::MAX
    } else {
        60
    };
    let changed_files: Vec<String> = all_changed_files.into_iter().take(file_cap).collect();

    let (body, truncated) = if compare_mode {
        (String::new(), false)
    } else {
        filter_or_truncate_text(&search_body, req.grep.as_deref(), req.full, 3000)
    };

    Ok(InspectItemDto::Ticket(InspectTicketDto {
        ticket_id: tid.to_string(),
        title,
        summary,
        is_synthetic,
        parent_ticket_id,
        release_targets,
        pr_numbers,
        first_date,
        last_date,
        code_commit_count,
        other_commit_count,
        total_effective_loc,
        compare_mode,
        omitted_doc_only,
        omitted_revert,
        omitted_reapply,
        commits_total,
        commits: selected_commits,
        child_tickets_total,
        child_tickets_truncated,
        child_tickets,
        changed_symbols,
        changed_files_total,
        changed_files,
        body,
        truncated,
    }))
}

fn strip_common_subject_prefix(commits: &mut [InspectTicketCommitDto]) {
    if commits.len() < 2 {
        return;
    }
    let first: Vec<char> = commits[0].subject.chars().collect();
    let mut prefix_len = first.len();
    for c in commits.iter().skip(1) {
        let cur: Vec<char> = c.subject.chars().collect();
        let common = first
            .iter()
            .zip(cur.iter())
            .take(prefix_len)
            .take_while(|(a, b)| a == b)
            .count();
        prefix_len = common;
    }
    // Snap backward to a delimiter boundary (`]`, `:`, `-`, or space) so we never chop mid-word.
    while prefix_len > 0 {
        let ch = first[prefix_len - 1];
        if ch.is_whitespace() || matches!(ch, ']' | ':' | '-') {
            break;
        }
        prefix_len -= 1;
    }
    if prefix_len >= 4 {
        for c in commits.iter_mut() {
            let trimmed: String = c.subject.chars().skip(prefix_len).collect();
            let trimmed_clean = trimmed.trim_start();
            if !trimmed_clean.is_empty() {
                c.subject = trimmed_clean.to_string();
            }
        }
    }
}

fn build_commit_item(
    cfg: &CompiledConfig,
    store: &Store,
    sha: &str,
) -> Result<InspectItemDto, EngineError> {
    if let Ok((commit_sha, ticket_id, commit_kind, author_date, is_reachable, subject, body)) =
        store.conn().query_row(
            "SELECT commit_sha, ticket_id, commit_kind, author_date, is_reachable, subject, body
             FROM commits WHERE commit_sha = ?1",
            [sha],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)? != 0,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                ))
            },
        )
    {
        let mut f_stmt = store.conn().prepare(
            "SELECT file_path, change_type FROM commit_files WHERE commit_sha = ?1 ORDER BY file_path ASC",
        )?;
        let files: Vec<String> = f_stmt
            .query_map([&commit_sha], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .flatten()
            .filter(|(fp, _)| !cfg.is_excluded(fp))
            .map(|(fp, ct)| format!("[{ct}] {}", cfg.strip_display_prefix(&fp)))
            .collect();

        let mut s_stmt = store.conn().prepare(
            "SELECT file_path, symbol_qname, change_kind, added_lines, deleted_lines
             FROM commit_symbols WHERE commit_sha = ?1
             ORDER BY (added_lines + deleted_lines) DESC, symbol_qname ASC",
        )?;
        let symbols: Vec<InspectCommitSymbolDto> = s_stmt
            .query_map([&commit_sha], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?
            .flatten()
            .filter(|(fp, _, _, _, _)| !cfg.is_excluded(fp))
            .map(|(fp, q, ck, add, del)| InspectCommitSymbolDto {
                file_path: cfg.strip_display_prefix(&fp),
                symbol_qname: q,
                change_kind: ck,
                added_lines: add,
                deleted_lines: del,
            })
            .collect();

        return Ok(InspectItemDto::Commit(InspectCommitDto {
            commit_sha,
            ticket_id,
            commit_kind,
            author_date,
            is_reachable,
            subject,
            body,
            files,
            symbols,
        }));
    }

    // Fallback: inspect unindexed git commit directly cleanly via git show -s
    let clean = validate_git_rev(sha)?;
    let out = Command::new("git")
        .arg("-C")
        .arg(&cfg.repo_root)
        .args(["show", "-s", "--format=%H%n%cI%n%s%n%b", &clean])
        .output()
        .map_err(|e| EngineError::Runtime(format!("git show failed: {e}")))?;
    if !out.status.success() {
        return Ok(InspectItemDto::NotFound(InspectNotFoundDto {
            target: sha.to_string(),
            suggestions: Vec::new(),
        }));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let full_sha = lines.next().unwrap_or(sha).to_string();
    let date = lines.next().unwrap_or("").to_string();
    let subject = lines.next().unwrap_or("").to_string();
    let body = lines.collect::<Vec<_>>().join("\n");

    Ok(InspectItemDto::Commit(InspectCommitDto {
        commit_sha: full_sha,
        ticket_id: "(unindexed)".to_string(),
        commit_kind: "commit".to_string(),
        author_date: date,
        is_reachable: false,
        subject,
        body,
        files: Vec::new(),
        symbols: Vec::new(),
    }))
}

fn build_db_item(
    cfg: &CompiledConfig,
    store: &Store,
    table_name: &str,
) -> Result<InspectItemDto, EngineError> {
    let (role_label, source_state, table_comment, ref_file_count) = store.conn().query_row(
        "SELECT role_label, source_state, table_comment, ref_file_count
         FROM db_tables WHERE table_name = ?1",
        [table_name],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        },
    )?;

    let warning = match source_state.as_str() {
        "migration_only" => {
            Some("pending migration: table exists in SQL migrations but not live DB".to_string())
        }
        "ddl_fallback" => Some("DB offline: showing DDL fallback schema".to_string()),
        _ => None,
    };

    let mut c_stmt = store.conn().prepare(
        "SELECT ordinal_pos, column_name, column_type, is_nullable, key_kind, default_val, column_comment
         FROM db_columns WHERE table_name = ?1 ORDER BY ordinal_pos ASC",
    )?;
    let columns: Vec<InspectDbColumnDto> = c_stmt
        .query_map([table_name], |r| {
            Ok(InspectDbColumnDto {
                ordinal_pos: r.get(0)?,
                column_name: r.get(1)?,
                column_type: r.get(2)?,
                is_nullable: r.get::<_, i64>(3)? != 0,
                key_kind: r.get(4)?,
                default_val: r.get(5)?,
                column_comment: r.get(6)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let t_low = table_name.to_ascii_lowercase();
    let mut r_stmt = store.conn().prepare(
        "SELECT w.file_path, r.enclosing_qname, r.line_no
         FROM worktree_stat_cache w
         JOIN blob_refs r ON r.blob_sha = w.blob_sha
         WHERE r.target_lower = ?1
         ORDER BY w.file_path ASC, r.line_no ASC",
    )?;
    let mut by_file_fn: BTreeMap<(String, String), Vec<i64>> = BTreeMap::new();
    for (fp, enc, ln) in r_stmt
        .query_map([&t_low], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .flatten()
    {
        if !cfg.is_excluded(&fp) {
            by_file_fn
                .entry((cfg.strip_display_prefix(&fp), enc))
                .or_default()
                .push(ln);
        }
    }
    let refs: Vec<String> = by_file_fn
        .into_iter()
        .take(20)
        .map(|((fp, enc), lns)| {
            let ls = lns
                .iter()
                .take(5)
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
                .join(",");
            if enc.is_empty() {
                format!("{fp} (lines {ls})")
            } else {
                format!("{fp} :: {enc} (lines {ls})")
            }
        })
        .collect();

    let mut d_stmt = store.conn().prepare(
        "SELECT op_kind, source_path, COALESCE(ticket_id, ''), COALESCE(substr(commit_sha, 1, 7), ''), COALESCE(event_date, '')
         FROM ddl_events WHERE LOWER(table_name) = LOWER(?1)
         ORDER BY COALESCE(event_date, '') DESC",
    )?;
    let ddl_history: Vec<String> = d_stmt
        .query_map([table_name], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .flatten()
        .filter(|(_, sp, _, _, _)| !cfg.is_excluded(sp))
        .map(|(op, sp, tid, sha7, dt)| {
            let who = if !tid.is_empty() {
                format!("{tid} ({sha7})")
            } else if !sha7.is_empty() {
                sha7
            } else {
                "migration".to_string()
            };
            format!("{dt} {op} [{who}] in {}", cfg.strip_display_prefix(&sp))
        })
        .collect();

    let mut o_stmt = store.conn().prepare(
        "SELECT DISTINCT s.concept_id, s.resource_uri, c.file_path
         FROM okf_sources s
         JOIN okf_concepts c ON c.concept_id = s.concept_id
         WHERE LOWER(s.resource_uri) LIKE 'db://%'",
    )?;
    let okf_concepts: Vec<String> = o_stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .flatten()
        .filter(|(_, _, fp)| !cfg.is_excluded(fp))
        .filter(|(_, uri, _)| {
            let rest = uri.trim().split_once("://").map(|x| x.1).unwrap_or("");
            let tbl = rest.split('#').next().unwrap_or("").trim();
            tbl.eq_ignore_ascii_case(table_name)
        })
        .map(|(cid, _, _)| cid)
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();

    Ok(InspectItemDto::DbTable(InspectDbTableDto {
        table_name: table_name.to_string(),
        role_label,
        source_state,
        warning,
        table_comment,
        ref_file_count,
        columns,
        refs,
        ddl_history,
        okf_concepts,
    }))
}

fn build_file_range_item(
    cfg: &CompiledConfig,
    code_idx: &mut CodeIndex<'_>,
    file_path: &str,
    start: i64,
    end: i64,
    req: &InspectRequest,
) -> Result<InspectItemDto, EngineError> {
    let Some((_, _, text)) = code_idx.resolve_file_symbols_and_text(file_path)? else {
        return Ok(InspectItemDto::NotFound(InspectNotFoundDto {
            target: format!("{file_path}:{start}-{end}"),
            suggestions: Vec::new(),
        }));
    };
    let all_lines: Vec<&str> = text.lines().collect();
    let max_ln = all_lines.len() as i64;
    let clamped_start = start.max(1).min(max_ln.max(1));
    let clamped_end = end.max(clamped_start).min(max_ln.max(1));

    let mut lines: Vec<(i64, String)> = Vec::new();
    for ln in clamped_start..=clamped_end {
        if let Some(txt) = all_lines.get((ln - 1) as usize) {
            lines.push((ln, (*txt).to_string()));
        }
    }
    if let Some(ref pat) = req.grep {
        lines = grep_context_lines(&lines, pat);
    }

    Ok(InspectItemDto::FileRange(InspectFileRangeDto {
        display_path: cfg.strip_display_prefix(file_path),
        file_path: file_path.to_string(),
        start_line: clamped_start,
        end_line: clamped_end,
        lines,
    }))
}

fn build_symbol_item(
    cfg: &CompiledConfig,
    store: &Store,
    code_idx: &mut CodeIndex<'_>,
    sm: SymbolMatch,
    req: &InspectRequest,
) -> Result<InspectItemDto, EngineError> {
    let Some((file_syms, file_refs, file_text)) =
        code_idx.resolve_file_symbols_and_text(&sm.file_path)?
    else {
        return Ok(InspectItemDto::NotFound(InspectNotFoundDto {
            target: sm.sym.symbol_qname,
            suggestions: Vec::new(),
        }));
    };

    let all_lines: Vec<&str> = file_text.lines().collect();
    let total_file_lines = all_lines.len() as i64;
    let d_start = sm.sym.doc_start_line.max(1).min(sm.sym.start_line.max(1));
    let s_end = sm
        .sym
        .end_line
        .max(sm.sym.start_line)
        .min(total_file_lines.max(1));

    let mut full_numbered = Vec::new();
    for ln in d_start..=s_end {
        if let Some(txt) = all_lines.get((ln - 1) as usize) {
            full_numbered.push((ln, (*txt).to_string()));
        }
    }

    let mut grep_filtered = false;
    let mut truncated = false;
    let mut structural_summary = Vec::new();
    let body_lines = if let Some(ref pat) = req.grep {
        grep_filtered = true;
        grep_context_lines(&full_numbered, pat)
    } else if !req.full && full_numbered.len() > 80 {
        truncated = true;
        let (head, tail) = full_numbered.split_at(40);
        structural_summary = summarize_tail_structure(tail);
        head.to_vec()
    } else {
        full_numbered
    };

    let (callers, callees) = if sm.sym.kind == SymbolKind::Callable {
        let callers: Vec<String> = code_idx
            .find_callers(&sm.file_path, &sm.sym)?
            .into_iter()
            .map(|(_, fp, enc, ln)| format!("{} :: {}:{}", cfg.strip_display_prefix(&fp), enc, ln))
            .collect();
        let callees = code_idx.find_callees(&sm.file_path, &sm.sym, &file_refs)?;
        (callers, callees)
    } else {
        (Vec::new(), Vec::new())
    };

    let mut members = Vec::new();
    let mut sym_refs = Vec::new();
    if matches!(sm.sym.kind, SymbolKind::Container | SymbolKind::Value) {
        let dot_p = format!("{}.", sm.sym.symbol_qname);
        let col_p = format!("{}::", sm.sym.symbol_qname);
        for other in &file_syms {
            if other.symbol_qname == sm.sym.symbol_qname {
                continue;
            }
            if other.symbol_qname.starts_with(&dot_p)
                || other.symbol_qname.starts_with(&col_p)
                || (other.start_line > sm.sym.start_line && other.end_line <= sm.sym.end_line)
            {
                members.push(format!(
                    "{} ({}-{})",
                    other.symbol_qname, other.start_line, other.end_line
                ));
            }
        }
        sym_refs = code_idx.find_symbol_refs(&sm.file_path, &sm.sym)?;
    }

    let (blame_summary, blame_why_commits, blame_why_tickets) = compute_blame_info(
        cfg,
        store,
        &sm.file_path,
        &sm.sym,
        req.git_ref.as_deref(),
        req.why,
    );

    let okf_concepts = find_reverse_okf_concepts(cfg, store, &sm.file_path, &sm.sym)?;

    Ok(InspectItemDto::Symbol(InspectSymbolDto {
        display_path: cfg.strip_display_prefix(&sm.file_path),
        file_path: sm.file_path,
        symbol_qname: sm.sym.symbol_qname,
        symbol_kind: sm.sym.kind.as_str().to_string(),
        start_line: sm.sym.start_line,
        doc_start_line: d_start,
        end_line: s_end,
        signature: sm.sym.signature,
        body_lines,
        structural_summary,
        truncated,
        grep_filtered,
        callers,
        callees,
        members,
        refs: sym_refs,
        blame_summary,
        blame_why_commits,
        blame_why_tickets,
        okf_concepts,
        other_definitions: sm.other_definitions,
    }))
}

fn summarize_tail_structure(tail: &[(i64, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for (ln, txt) in tail {
        let t = txt.trim();
        if t.is_empty() || t == "}" || t == "};" {
            continue;
        }
        let is_struct = t.starts_with("if ")
            || t.starts_with("else")
            || t.starts_with("for ")
            || t.starts_with("while ")
            || t.starts_with("loop ")
            || t.starts_with("match ")
            || t.starts_with("switch ")
            || t.starts_with("case ")
            || t.starts_with("return")
            || t.starts_with("throw ")
            || t.starts_with("fn ")
            || t.starts_with("pub fn ")
            || t.starts_with("func ")
            || t.starts_with("def ")
            || t.ends_with('{');
        if is_struct {
            out.push(format!(
                "{ln:>5}: {}",
                t.chars().take(80).collect::<String>()
            ));
            if out.len() >= 20 {
                break;
            }
        }
    }
    if out.is_empty() {
        out.push(format!("({} omitted lines)", tail.len()));
    }
    out
}

fn compute_blame_info(
    cfg: &CompiledConfig,
    store: &Store,
    file_path: &str,
    sym: &BlobSymbol,
    git_ref: Option<&str>,
    why: bool,
) -> (
    Vec<InspectBlameEntryDto>,
    Vec<InspectBlameCommitDto>,
    Vec<InspectBlameTicketDto>,
) {
    let l_start = sym.start_line.max(1);
    let l_end = sym.end_line.max(l_start);
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(&cfg.repo_root).args([
        "blame",
        "--porcelain",
        "-L",
        &format!("{l_start},{l_end}"),
    ]);
    if let Some(rev) = git_ref {
        if let Ok(clean) = validate_git_rev(rev) {
            cmd.arg(clean);
        }
    }
    cmd.args(["--", file_path]);
    let Ok(out) = cmd.output() else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    if !out.status.success() {
        return (Vec::new(), Vec::new(), Vec::new());
    }

    let text = String::from_utf8_lossy(&out.stdout);
    let mut sha_counts: HashMap<String, usize> = HashMap::new();
    let mut uncommitted_lines = 0usize;
    let mut expect_sha = true;

    for line in text.lines() {
        if expect_sha {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3
                && parts[0].len() == 40
                && parts[0].chars().all(|c| c.is_ascii_hexdigit())
            {
                let sha = parts[0];
                if sha.chars().all(|c| c == '0') {
                    uncommitted_lines += 1;
                } else {
                    *sha_counts.entry(sha.to_string()).or_insert(0) += 1;
                }
                expect_sha = false;
                continue;
            }
        }
        if line.starts_with('\t') {
            expect_sha = true;
        }
    }

    #[derive(Clone)]
    struct BlameCommitRow {
        sha: String,
        ticket_id: String,
        author_date: String,
        subject: String,
        ticket_title: String,
        lines: usize,
    }

    let mut commit_rows = Vec::new();
    for (sha, lines) in sha_counts {
        let info = store
            .conn()
            .query_row(
                "SELECT c.ticket_id, c.author_date, c.subject, COALESCE(t.title, '')
                 FROM commits c
                 LEFT JOIN tickets t ON t.ticket_id = c.ticket_id
                 WHERE c.commit_sha = ?1",
                [&sha],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .ok();
        let (ticket_id, author_date, subject, ticket_title) = info.unwrap_or_else(|| {
            (
                format!("commit:{}", &sha[..7]),
                String::new(),
                String::new(),
                String::new(),
            )
        });
        commit_rows.push(BlameCommitRow {
            sha,
            ticket_id,
            author_date,
            subject,
            ticket_title,
            lines,
        });
    }

    commit_rows.sort_by(|a, b| {
        b.lines
            .cmp(&a.lines)
            .then_with(|| b.author_date.cmp(&a.author_date))
            .then_with(|| a.sha.cmp(&b.sha))
    });

    let mut ticket_agg: HashMap<String, (usize, String, String)> = HashMap::new();
    for cr in &commit_rows {
        let e = ticket_agg.entry(cr.ticket_id.clone()).or_insert((
            0,
            cr.sha[..7].to_string(),
            cr.ticket_title.clone(),
        ));
        e.0 += cr.lines;
    }
    let mut ranked_tickets: Vec<(String, usize, String, String)> = ticket_agg
        .into_iter()
        .map(|(tid, (lns, s7, ttl))| (tid, lns, s7, ttl))
        .collect();
    ranked_tickets.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut summary = Vec::new();
    if uncommitted_lines > 0 {
        summary.push(InspectBlameEntryDto {
            ticket_id: "UNCOMMITTED".to_string(),
            lines: uncommitted_lines,
            uncommitted: true,
            sample_sha7: "WORKTREE".to_string(),
        });
    }
    for (tid, lns, s7, _) in ranked_tickets.iter().take(3) {
        summary.push(InspectBlameEntryDto {
            ticket_id: tid.clone(),
            lines: *lns,
            uncommitted: false,
            sample_sha7: s7.clone(),
        });
    }

    let mut why_commits = Vec::new();
    let mut why_tickets = Vec::new();
    if why {
        for cr in commit_rows.iter().take(15) {
            why_commits.push(InspectBlameCommitDto {
                sha7: cr.sha[..7].to_string(),
                ticket_id: cr.ticket_id.clone(),
                author_date: cr.author_date.clone(),
                subject: cr.subject.clone(),
                lines: cr.lines,
            });
        }
        for (tid, lns, _, ttl) in ranked_tickets.into_iter().take(5) {
            why_tickets.push(InspectBlameTicketDto {
                ticket_id: tid,
                title: ttl,
                lines: lns,
            });
        }
    }

    (summary, why_commits, why_tickets)
}

fn find_reverse_okf_concepts(
    cfg: &CompiledConfig,
    store: &Store,
    file_path: &str,
    sym: &BlobSymbol,
) -> Result<Vec<String>, EngineError> {
    let mut stmt = store.conn().prepare(
        "SELECT s.concept_id, s.resource_uri, c.file_path
         FROM okf_sources s
         JOIN okf_concepts c ON c.concept_id = s.concept_id
         WHERE LOWER(s.resource_uri) LIKE 'code://%'",
    )?;
    let mut out = BTreeSet::new();
    let stripped = cfg.strip_display_prefix(file_path);

    for (cid, uri, fp) in stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .flatten()
    {
        if cfg.is_excluded(&fp) {
            continue;
        }
        let rest = uri.trim().split_once("://").map(|x| x.1).unwrap_or("");
        let (rpath, rsym) = match rest.split_once('#') {
            Some((p, s)) => (normalize_rel_path(p), Some(s.trim())),
            None => (normalize_rel_path(rest), None),
        };
        let path_match = rpath.eq_ignore_ascii_case(file_path)
            || (!stripped.is_empty() && rpath.eq_ignore_ascii_case(&stripped))
            || expand_path_candidates(cfg, &rpath)
                .iter()
                .any(|c| c.eq_ignore_ascii_case(file_path));
        if !path_match {
            continue;
        }
        match rsym {
            None => {
                out.insert(cid);
            }
            Some(s) if s == sym.symbol_qname || s == sym.symbol_name => {
                out.insert(cid);
            }
            _ => {}
        }
    }
    Ok(out.into_iter().collect())
}

fn build_file_outline_item(
    cfg: &CompiledConfig,
    code_idx: &mut CodeIndex<'_>,
    file_path: &str,
    ambig: Vec<String>,
    req: &InspectRequest,
) -> Result<InspectItemDto, EngineError> {
    if !ambig.is_empty() {
        return Ok(InspectItemDto::FileOutline(InspectFileOutlineDto {
            display_path: cfg.strip_display_prefix(file_path),
            file_path: file_path.to_string(),
            lang: String::new(),
            symbols: Vec::new(),
            ambiguous_candidates: ambig
                .into_iter()
                .map(|c| cfg.strip_display_prefix(&c))
                .collect(),
            grep_lines: Vec::new(),
        }));
    }

    let Some((syms, _, text)) = code_idx.resolve_file_symbols_and_text(file_path)? else {
        return Ok(InspectItemDto::NotFound(InspectNotFoundDto {
            target: file_path.to_string(),
            suggestions: Vec::new(),
        }));
    };
    let lang = code_intel::detect_language(file_path).to_string();

    let mut symbols: Vec<InspectOutlineSymbolDto> = syms
        .into_iter()
        .map(|s| InspectOutlineSymbolDto {
            kind: s.kind.as_str().to_string(),
            symbol_qname: s.symbol_qname,
            start_line: s.start_line,
            end_line: s.end_line,
            signature: s.signature,
        })
        .collect();

    let mut grep_lines = Vec::new();
    if let Some(ref pat) = req.grep {
        let pat_l = pat.to_ascii_lowercase();
        let all_numbered: Vec<(i64, String)> = text
            .lines()
            .enumerate()
            .map(|(i, l)| (i as i64 + 1, l.to_string()))
            .collect();
        grep_lines = grep_context_lines(&all_numbered, pat);
        let matched_ln_set: HashSet<i64> = grep_lines.iter().map(|(ln, _)| *ln).collect();
        symbols.retain(|s| {
            s.symbol_qname.to_ascii_lowercase().contains(&pat_l)
                || s.signature.to_ascii_lowercase().contains(&pat_l)
                || (s.start_line..=s.end_line).any(|l| matched_ln_set.contains(&l))
        });
    }

    Ok(InspectItemDto::FileOutline(InspectFileOutlineDto {
        display_path: cfg.strip_display_prefix(file_path),
        file_path: file_path.to_string(),
        lang,
        symbols,
        ambiguous_candidates: Vec::new(),
        grep_lines,
    }))
}

fn build_doc_item(
    cfg: &CompiledConfig,
    store: &Store,
    sid: &str,
    req: &InspectRequest,
    ref_docs: Option<&[crate::doc_ingest::ParsedDocSection]>,
) -> Result<InspectItemDto, EngineError> {
    let (doc_name, file_path, heading_path, start_line, end_line, body_text) =
        if let Some(secs) = ref_docs {
            let sec = secs.iter().find(|s| s.section_id == sid).ok_or_else(|| {
                EngineError::Runtime(format!("doc section `{sid}` not found at specified --ref"))
            })?;
            (
                sec.doc_name.clone(),
                sec.file_path.clone(),
                sec.heading_path.clone(),
                sec.start_line,
                sec.end_line,
                sec.body_text.clone(),
            )
        } else {
            store.conn().query_row(
                "SELECT doc_name, file_path, heading_path, start_line, end_line, body_text
                 FROM doc_sections WHERE section_id = ?1",
                [sid],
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
            )?
        };
    let (body, truncated) =
        filter_or_truncate_text(&body_text, req.grep.as_deref(), req.full, 3000);

    Ok(InspectItemDto::DocSection(InspectDocDto {
        section_id: sid.to_string(),
        doc_name,
        display_path: cfg.strip_display_prefix(&file_path),
        heading_path,
        start_line,
        end_line,
        body,
        truncated,
    }))
}

fn build_not_found_item(
    cfg: &CompiledConfig,
    store: &Store,
    code_idx: &mut CodeIndex<'_>,
    target: &str,
) -> Result<InspectItemDto, EngineError> {
    let mut cands = Vec::new();
    for (fp, s) in code_idx.all_symbols()? {
        cands.push(s.symbol_qname);
        cands.push(s.symbol_name);
        cands.push(cfg.strip_display_prefix(&fp));
    }
    for fp in code_idx.list_candidate_files()? {
        if !cfg.is_excluded(&fp) {
            cands.push(cfg.strip_display_prefix(&fp));
        }
    }
    if let Ok(mut stmt) = store.conn().prepare("SELECT table_name FROM db_tables") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            cands.extend(rows.flatten());
        }
    }
    if let Ok(mut stmt) = store
        .conn()
        .prepare("SELECT concept_id, file_path FROM okf_concepts")
    {
        if let Ok(rows) =
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        {
            for (cid, fp) in rows.flatten() {
                if !cfg.is_excluded(&fp) {
                    cands.push(cid);
                }
            }
        }
    }
    if let Ok(mut stmt) = store
        .conn()
        .prepare("SELECT ticket_id FROM tickets LIMIT 500")
    {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            cands.extend(rows.flatten());
        }
    }

    let suggestions = rank_suggestions(target, &cands, 5);
    Ok(InspectItemDto::NotFound(InspectNotFoundDto {
        target: target.to_string(),
        suggestions,
    }))
}

fn grep_context_lines(lines: &[(i64, String)], pattern: &str) -> Vec<(i64, String)> {
    let pat_l = pattern.to_ascii_lowercase();
    let mut keep = vec![false; lines.len()];
    for (i, (_, txt)) in lines.iter().enumerate() {
        if txt.to_ascii_lowercase().contains(&pat_l) {
            let lo = i.saturating_sub(2);
            let hi = (i + 2).min(lines.len().saturating_sub(1));
            for slot in &mut keep[lo..=hi] {
                *slot = true;
            }
        }
    }
    lines
        .iter()
        .enumerate()
        .filter(|(i, _)| keep[*i])
        .map(|(_, pair)| pair.clone())
        .collect()
}

fn filter_or_truncate_text(
    text: &str,
    grep: Option<&str>,
    full: bool,
    max_chars: usize,
) -> (String, bool) {
    if let Some(pat) = grep {
        let numbered: Vec<(i64, String)> = text
            .lines()
            .enumerate()
            .map(|(i, l)| (i as i64 + 1, l.to_string()))
            .collect();
        let matched = grep_context_lines(&numbered, pat);
        let rendered = matched
            .into_iter()
            .map(|(ln, txt)| format!("{ln:>5}: {txt}"))
            .collect::<Vec<_>>()
            .join("\n");
        return (rendered, false);
    }
    if full {
        return (text.to_string(), false);
    }
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    let truncated = chars.next().is_some();
    (head, truncated)
}
