use std::collections::HashSet;
use std::fs;
use std::sync::LazyLock;

use regex::Regex;
use scraper::{ElementRef, Html, Node};
use thiserror::Error;

use crate::code_intel::{list_files_at_ref, safe_resolve_worktree_path, sha256_16hex};
use crate::config::{CompiledConfig, CompiledDocConfig, ConfigError};
use crate::store::{insert_fts_row_on_conn, FtsEntry, Store, StoreError};

static MD_HEADING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(#{1,6})\s+(.+?)(?:\s+#+\s*|\s*)$").expect("valid heading regex")
});

#[derive(Debug, Error)]
pub enum DocIngestError {
    #[error("config error: {0}")]
    Config(#[from] ConfigError),

    #[error("store error: {0}")]
    Store(#[from] StoreError),

    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("code_intel error: {0}")]
    CodeIntel(#[from] crate::code_intel::CodeIntelError),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocSyncStats {
    pub files_scanned: usize,
    pub sections_indexed: usize,
}

#[derive(Debug, Clone)]
pub struct ParsedDocSection {
    pub section_id: String,
    pub doc_name: String,
    pub file_path: String,
    pub heading_path: String,
    pub start_line: i64,
    pub end_line: i64,
    pub body_text: String,
    pub norm_sec_hash: String,
}

pub fn is_ready(_cfg: &CompiledConfig, _store: &Store) -> bool {
    true
}

/// Hash doc configs and worktree file `(path, mtime_ns, len)` tuples for lightweight change detection.
pub fn compute_docs_signature(cfg: &CompiledConfig) -> String {
    if cfg.docs.is_empty() {
        return "none".to_string();
    }
    let mut entries = Vec::new();
    for doc in &cfg.raw.docs {
        entries.push(format!(
            "cfg:{}:{}:{}",
            doc.name,
            doc.glob,
            doc.split_headings.join(",")
        ));
    }

    if let Ok(files) = list_files_at_ref(cfg, None) {
        for rel in files {
            if cfg.docs.iter().any(|d| d.glob.is_match(&rel)) {
                if let Some((_, full)) = safe_resolve_worktree_path(cfg, &rel) {
                    if let Ok(meta) = fs::symlink_metadata(&full) {
                        let mtime_ns = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_nanos())
                            .unwrap_or(0);
                        entries.push(format!("file:{rel}:{mtime_ns}:{}", meta.len()));
                    }
                }
            }
        }
    }
    entries.sort();
    sha256_16hex(entries.join("\n").as_bytes())
}

/// Parse all matching HTML and Markdown product documents, build section trees (`heading_path`, `norm_sec_hash`),
/// and update `doc_sections` and `fts_all` (`entity_kind = 'doc'`) atomically.
pub fn sync_docs(cfg: &CompiledConfig, store: &Store) -> Result<DocSyncStats, DocIngestError> {
    let mut stats = DocSyncStats::default();
    if cfg.docs.is_empty() {
        let tx = store.conn().unchecked_transaction()?;
        tx.execute("DELETE FROM doc_sections", [])?;
        tx.execute("DELETE FROM fts_all WHERE entity_kind = 'doc'", [])?;
        tx.commit()?;
        return Ok(stats);
    }

    let files = list_files_at_ref(cfg, None)?;
    let mut all_sections = Vec::new();

    for rel in files {
        let Some(doc_cfg) = cfg.docs.iter().find(|d| d.glob.is_match(&rel)) else {
            continue;
        };
        let Some((norm_rel, full_path)) = safe_resolve_worktree_path(cfg, &rel) else {
            continue;
        };
        let Ok(bytes) = fs::read(&full_path) else {
            continue;
        };
        if crate::code_intel::is_probably_binary(&bytes) {
            continue;
        }
        stats.files_scanned += 1;
        let text = String::from_utf8_lossy(&bytes);
        let lower = norm_rel.to_ascii_lowercase();

        let mut file_sections = if lower.ends_with(".html") || lower.ends_with(".htm") {
            section_html(doc_cfg, &norm_rel, &text)
        } else {
            section_markdown(doc_cfg, &norm_rel, &text)
        };
        all_sections.append(&mut file_sections);
    }

    stats.sections_indexed = all_sections.len();

    let tx = store.conn().unchecked_transaction()?;
    tx.execute("DELETE FROM doc_sections", [])?;
    tx.execute("DELETE FROM fts_all WHERE entity_kind = 'doc'", [])?;

    for sec in &all_sections {
        tx.execute(
            "INSERT INTO doc_sections
             (section_id, doc_name, file_path, heading_path, start_line, end_line, body_text, norm_sec_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                sec.section_id,
                sec.doc_name,
                sec.file_path,
                sec.heading_path,
                sec.start_line,
                sec.end_line,
                sec.body_text,
                sec.norm_sec_hash,
            ],
        )?;

        let leaf_heading = sec
            .heading_path
            .rsplit(" > ")
            .next()
            .unwrap_or(&sec.heading_path);
        insert_fts_row_on_conn(
            &tx,
            &FtsEntry {
                entity_kind: "doc",
                entity_id: &sec.section_id,
                title: leaf_heading,
                alias: &sec.doc_name,
                summary: &sec.heading_path,
                symbol: &sec.file_path,
                body: &sec.body_text,
            },
        )?;
    }

    tx.commit()?;
    Ok(stats)
}

fn parse_split_levels(split_headings: &[String]) -> [bool; 7] {
    let mut allowed = [false; 7];
    for raw in split_headings {
        let lower = raw.trim().to_ascii_lowercase();
        let num = lower
            .strip_prefix('h')
            .unwrap_or(lower.as_str())
            .parse::<usize>()
            .ok();
        if let Some(n) = num {
            if (1..=6).contains(&n) {
                allowed[n] = true;
            }
        }
    }
    if !allowed.iter().any(|&v| v) {
        allowed[2] = true;
        allowed[3] = true;
        allowed[4] = true;
    }
    allowed
}

fn slugify_heading(text: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in text.trim().chars() {
        if ch.is_alphanumeric() || !ch.is_ascii() && !ch.is_whitespace() {
            if ch.is_ascii() {
                out.push(ch.to_ascii_lowercase());
            } else {
                out.push(ch);
            }
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "section".to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

fn alloc_unique_section_id(rel_path: &str, raw_slug: &str, seen: &mut HashSet<String>) -> String {
    let base = if raw_slug.trim().is_empty() {
        "section".to_string()
    } else {
        raw_slug.trim().to_string()
    };
    let candidate = format!("{rel_path}#{base}");
    if seen.insert(candidate.clone()) {
        return candidate;
    }
    let mut idx = 2usize;
    loop {
        let next = format!("{rel_path}#{base}-{idx}");
        if seen.insert(next.clone()) {
            return next;
        }
        idx += 1;
    }
}

fn compute_norm_sec_hash(heading_path: &str, body_text: &str) -> String {
    let norm_head = heading_path
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let norm_body = body_text.split_whitespace().collect::<Vec<_>>().join(" ");
    let payload = format!("{norm_head}\n{norm_body}");
    sha256_16hex(payload.as_bytes())
}

pub fn section_markdown(
    doc_cfg: &CompiledDocConfig,
    rel_path: &str,
    text: &str,
) -> Vec<ParsedDocSection> {
    let allowed = parse_split_levels(&doc_cfg.split_headings);
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len().max(1) as i64;

    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut sections: Vec<ParsedDocSection> = Vec::new();

    struct Pending {
        heading_path: String,
        slug: String,
        start_line: i64,
        body_lines: Vec<String>,
    }

    let mut cur: Option<Pending> = None;
    let mut top_h1: Option<String> = None;
    let mut fence_state: Option<(char, usize)> = None;

    for (idx, raw_line) in lines.iter().enumerate() {
        let line_no = idx as i64 + 1;
        let trimmed = raw_line.trim_start();

        if let Some((fc, flen)) = fence_state {
            let run = trimmed.chars().take_while(|&c| c == fc).count();
            if run >= flen && trimmed.trim_start_matches(fc).trim().is_empty() {
                fence_state = None;
            }
            if let Some(p) = cur.as_mut() {
                p.body_lines.push((*raw_line).to_string());
            }
            continue;
        }
        let backticks = trimmed.chars().take_while(|&c| c == '`').count();
        if backticks >= 3 {
            fence_state = Some(('`', backticks));
            if let Some(p) = cur.as_mut() {
                p.body_lines.push((*raw_line).to_string());
            }
            continue;
        }
        let tildes = trimmed.chars().take_while(|&c| c == '~').count();
        if tildes >= 3 {
            fence_state = Some(('~', tildes));
            if let Some(p) = cur.as_mut() {
                p.body_lines.push((*raw_line).to_string());
            }
            continue;
        }

        if let Some(caps) = MD_HEADING_RE.captures(raw_line) {
            let level = caps[1].len();
            let title = caps[2].trim().to_string();

            if level == 1 && !allowed[1] {
                if top_h1.is_none() {
                    top_h1 = Some(title);
                }
                continue;
            }

            if (1..=6).contains(&level) && allowed[level] {
                if let Some(prev) = cur.take() {
                    let body = prev.body_lines.join("\n").trim().to_string();
                    let sid = alloc_unique_section_id(rel_path, &prev.slug, &mut seen_ids);
                    let hash = compute_norm_sec_hash(&prev.heading_path, &body);
                    sections.push(ParsedDocSection {
                        section_id: sid,
                        doc_name: doc_cfg.name.clone(),
                        file_path: rel_path.to_string(),
                        heading_path: prev.heading_path,
                        start_line: prev.start_line,
                        end_line: (line_no - 1).max(prev.start_line),
                        body_text: body,
                        norm_sec_hash: hash,
                    });
                }

                while let Some(&(l, _)) = stack.last() {
                    if l >= level {
                        stack.pop();
                    } else {
                        break;
                    }
                }
                stack.push((level, title.clone()));
                let heading_path = stack
                    .iter()
                    .map(|(_, t)| t.as_str())
                    .collect::<Vec<_>>()
                    .join(" > ");
                let slug = slugify_heading(&heading_path);
                cur = Some(Pending {
                    heading_path,
                    slug,
                    start_line: line_no,
                    body_lines: Vec::new(),
                });
                continue;
            }
        }

        if cur.is_none() && !raw_line.trim().is_empty() {
            let intro_title = top_h1.clone().unwrap_or_else(|| doc_cfg.name.clone());
            cur = Some(Pending {
                heading_path: intro_title,
                slug: "intro".to_string(),
                start_line: line_no,
                body_lines: vec![(*raw_line).to_string()],
            });
        } else if let Some(p) = cur.as_mut() {
            p.body_lines.push((*raw_line).to_string());
        }
    }

    if let Some(last) = cur.take() {
        let body = last.body_lines.join("\n").trim().to_string();
        let sid = alloc_unique_section_id(rel_path, &last.slug, &mut seen_ids);
        let hash = compute_norm_sec_hash(&last.heading_path, &body);
        sections.push(ParsedDocSection {
            section_id: sid,
            doc_name: doc_cfg.name.clone(),
            file_path: rel_path.to_string(),
            heading_path: last.heading_path,
            start_line: last.start_line,
            end_line: total_lines.max(last.start_line),
            body_text: body,
            norm_sec_hash: hash,
        });
    }

    sections
}

struct PendingHtml {
    heading_path: String,
    slug: String,
    start_line: i64,
    text_buf: String,
}

struct HtmlSectionCtx<'a> {
    allowed: [bool; 7],
    doc_cfg: &'a CompiledDocConfig,
    rel_path: &'a str,
    source_lines: &'a [&'a str],
    stack: Vec<(usize, String)>,
    seen_ids: HashSet<String>,
    sections: Vec<ParsedDocSection>,
    cur: Option<PendingHtml>,
    doc_title: Option<String>,
    line_cursor: usize,
}

fn flush_html_section(ctx: &mut HtmlSectionCtx<'_>, end_line: i64) {
    if let Some(prev) = ctx.cur.take() {
        let body = collapse_ws(&prev.text_buf);
        let is_empty_intro = prev.slug == "intro" && body.is_empty() && !ctx.sections.is_empty();
        if !is_empty_intro {
            let sid = alloc_unique_section_id(ctx.rel_path, &prev.slug, &mut ctx.seen_ids);
            let hash = compute_norm_sec_hash(&prev.heading_path, &body);
            ctx.sections.push(ParsedDocSection {
                section_id: sid,
                doc_name: ctx.doc_cfg.name.clone(),
                file_path: ctx.rel_path.to_string(),
                heading_path: prev.heading_path,
                start_line: prev.start_line,
                end_line: end_line.max(prev.start_line),
                body_text: body,
                norm_sec_hash: hash,
            });
        }
    }
}

fn visit_html_el(el_ref: ElementRef<'_>, ctx: &mut HtmlSectionCtx<'_>) {
    let tag = el_ref.value().name().to_ascii_lowercase();
    if matches!(tag.as_str(), "script" | "style" | "noscript" | "template") {
        return;
    }

    if tag == "title" && ctx.doc_title.is_none() {
        let t = collapse_ws(&el_ref.text().collect::<String>());
        if !t.is_empty() {
            ctx.doc_title = Some(t);
        }
        return;
    }

    let heading_lvl = match tag.as_str() {
        "h1" => Some(1usize),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    };

    if let Some(lvl) = heading_lvl {
        let heading_txt = collapse_ws(&el_ref.text().collect::<String>());
        if lvl == 1 && !ctx.allowed[1] {
            if ctx.doc_title.is_none() && !heading_txt.is_empty() {
                ctx.doc_title = Some(heading_txt);
            }
            return;
        }
        if ctx.allowed[lvl] && !heading_txt.is_empty() {
            let start_line = locate_html_heading_line(
                ctx.source_lines,
                &mut ctx.line_cursor,
                &tag,
                &heading_txt,
            );
            flush_html_section(ctx, start_line - 1);

            while let Some(&(l, _)) = ctx.stack.last() {
                if l >= lvl {
                    ctx.stack.pop();
                } else {
                    break;
                }
            }
            ctx.stack.push((lvl, heading_txt));
            let heading_path = ctx
                .stack
                .iter()
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join(" > ");
            let slug = el_ref
                .value()
                .attr("id")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| slugify_heading(&heading_path));
            ctx.cur = Some(PendingHtml {
                heading_path,
                slug,
                start_line,
                text_buf: String::new(),
            });
            return;
        }
    }

    for child in el_ref.children() {
        match child.value() {
            Node::Element(_) => {
                if let Some(child_el) = ElementRef::wrap(child) {
                    visit_html_el(child_el, ctx);
                }
            }
            Node::Text(txt) => {
                let piece = txt.text.trim();
                if piece.is_empty() {
                    continue;
                }
                if ctx.cur.is_none() {
                    let intro = ctx
                        .doc_title
                        .clone()
                        .unwrap_or_else(|| ctx.doc_cfg.name.clone());
                    ctx.cur = Some(PendingHtml {
                        heading_path: intro,
                        slug: "intro".to_string(),
                        start_line: 1,
                        text_buf: piece.to_string(),
                    });
                } else if let Some(p) = ctx.cur.as_mut() {
                    if !p.text_buf.is_empty() {
                        p.text_buf.push(' ');
                    }
                    p.text_buf.push_str(piece);
                }
            }
            _ => {}
        }
    }
}

pub fn section_html(
    doc_cfg: &CompiledDocConfig,
    rel_path: &str,
    html_text: &str,
) -> Vec<ParsedDocSection> {
    let allowed = parse_split_levels(&doc_cfg.split_headings);
    let doc = Html::parse_document(html_text);
    let source_lines: Vec<&str> = html_text.lines().collect();
    let total_lines = source_lines.len().max(1) as i64;

    let mut ctx = HtmlSectionCtx {
        allowed,
        doc_cfg,
        rel_path,
        source_lines: &source_lines,
        stack: Vec::new(),
        seen_ids: HashSet::new(),
        sections: Vec::new(),
        cur: None,
        doc_title: None,
        line_cursor: 0,
    };

    visit_html_el(doc.root_element(), &mut ctx);
    flush_html_section(&mut ctx, total_lines);
    ctx.sections
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn locate_html_heading_line(
    lines: &[&str],
    cursor: &mut usize,
    tag: &str,
    heading_txt: &str,
) -> i64 {
    let tag_needle = format!("<{tag}");
    let head_prefix: String = heading_txt.chars().take(16).collect();
    for (idx, line) in lines.iter().enumerate().skip(*cursor) {
        let lower = line.to_ascii_lowercase();
        if lower.contains(&tag_needle) && (head_prefix.is_empty() || line.contains(&head_prefix)) {
            *cursor = idx + 1;
            return (idx + 1) as i64;
        }
    }
    for (idx, line) in lines.iter().enumerate().skip(*cursor) {
        if !head_prefix.is_empty() && line.contains(&head_prefix) {
            *cursor = idx + 1;
            return (idx + 1) as i64;
        }
    }
    ((*cursor).min(lines.len().saturating_sub(1)) + 1) as i64
}
