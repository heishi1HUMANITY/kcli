use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::engine::{self, EngineError};
use crate::format;

pub const EXIT_OK: i32 = 0;
pub const EXIT_CHECK_WARN: i32 = 1;
pub const EXIT_ERROR: i32 = 2;

#[derive(Debug, Parser)]
#[command(
    name = "kcli",
    version,
    about = "Stack-agnostic codebase intelligence and OKF v0.3 knowledge CLI"
)]
pub struct Cli {
    /// Target repository path (defaults to current working directory)
    #[arg(long, global = true)]
    pub repo: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// 1-shot vertical-slice briefing for initial investigation
    Brief(BriefArgs),
    /// Multi-target auto-disambiguated deep inspection
    Inspect(InspectArgs),
    /// Faceted exhaustive search and hotspot aggregation
    Find(FindArgs),
    /// OKF v0.3 knowledge authoring, anchoring, and pinpoint freshness verification
    Kb(KbArgs),
    /// Index diagnostics, rebuild, and legacy migration
    Sync(SyncArgs),
}

#[derive(Debug, Args)]
pub struct BriefArgs {
    #[arg(required = true)]
    pub terms: Vec<String>,
    #[arg(long)]
    pub exact: bool,
    #[arg(long = "ref")]
    pub git_ref: Option<String>,
    #[arg(long)]
    pub limit: Option<usize>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct InspectArgs {
    #[arg(required = true)]
    pub targets: Vec<String>,
    #[arg(long = "ref")]
    pub git_ref: Option<String>,
    #[arg(long)]
    pub full: bool,
    #[arg(long)]
    pub grep: Option<String>,
    #[arg(long)]
    pub why: bool,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum FindAxis {
    Tickets,
    Refs,
    Symbols,
    Db,
    Docs,
    Okf,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum FindSort {
    Relevance,
    Recent,
}

#[derive(Debug, Args)]
pub struct FindArgs {
    #[arg(required = true)]
    pub terms: Vec<String>,
    #[arg(long = "in", value_enum)]
    pub axis: Option<FindAxis>,
    #[arg(long)]
    pub agg: bool,
    #[arg(short = 'n', long)]
    pub limit: Option<usize>,
    #[arg(long)]
    pub all: bool,
    #[arg(long)]
    pub since: Option<String>,
    #[arg(long = "not")]
    pub not_terms: Vec<String>,
    #[arg(long)]
    pub no_files: bool,
    #[arg(long)]
    pub funcs: bool,
    #[arg(long)]
    pub part: bool,
    #[arg(long)]
    pub lines: bool,
    #[arg(short = 'i', long)]
    pub ignore_case: bool,
    #[arg(long, value_enum, default_value_t = FindSort::Recent)]
    pub sort: FindSort,
    #[arg(long = "ref")]
    pub git_ref: Option<String>,
    #[arg(long)]
    pub exact: bool,
    #[arg(long)]
    pub full: bool,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct KbArgs {
    #[command(subcommand)]
    pub subcommand: KbSubcommand,
}

#[derive(Debug, Subcommand)]
pub enum KbSubcommand {
    /// Verify OKF v0.3 compliance and 4-layer pinpoint anchor freshness
    Check(KbCheckArgs),
    /// Create or losslessly update an OKF v0.3 concept file
    Write(KbWriteArgs),
    /// Discover missing sources or refresh anchor hashes
    Anchor(KbAnchorArgs),
    /// Add or remove aliases on a concept
    Alias(KbAliasArgs),
    /// Record a verification event and refresh anchor hashes
    Verify(KbVerifyArgs),
    /// Mark a concept as deprecated
    Deprecate(KbDeprecateArgs),
    /// Package OKF bundle into a tar.gz archive
    Pack(KbPackArgs),
    /// Import an OKF directory or archive and optionally run kb check
    Import(KbImportArgs),
}

#[derive(Debug, Args)]
pub struct KbCheckArgs {
    pub concepts: Vec<String>,
    #[arg(long)]
    pub quiet_ok: bool,
    #[arg(long = "ref")]
    pub git_ref: Option<String>,
}

#[derive(Debug, Args)]
pub struct KbWriteArgs {
    pub concept_id: String,
    #[arg(long = "type")]
    pub concept_type: Option<String>,
    #[arg(long)]
    pub title: Option<String>,
    #[arg(long)]
    pub desc: Option<String>,
    #[arg(long)]
    pub tags: Option<String>,
    #[arg(long)]
    pub aliases: Option<String>,
    #[arg(long = "source")]
    pub sources: Vec<String>,
    #[arg(long)]
    pub status: Option<String>,
    #[arg(long)]
    pub by: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    pub body: Option<String>,
    #[arg(long, conflicts_with = "body")]
    pub stdin: bool,
}

#[derive(Debug, Args)]
pub struct KbAnchorArgs {
    pub concepts: Vec<String>,
    #[arg(long)]
    pub discover: bool,
    #[arg(long)]
    pub refresh_hashes: bool,
}

#[derive(Debug, Args)]
pub struct KbAliasArgs {
    pub concept_id: String,
    #[arg(required = true)]
    pub terms: Vec<String>,
    #[arg(long)]
    pub remove: bool,
}

#[derive(Debug, Args)]
pub struct KbVerifyArgs {
    pub concept_id: String,
    #[arg(long)]
    pub by: String,
}

#[derive(Debug, Args)]
pub struct KbDeprecateArgs {
    pub concept_id: String,
    #[arg(long)]
    pub superseded_by: Option<String>,
}

#[derive(Debug, Args)]
pub struct KbPackArgs {
    pub out_archive: PathBuf,
}

#[derive(Debug, Args)]
pub struct KbImportArgs {
    pub src: PathBuf,
    #[arg(long)]
    pub check: bool,
}

#[derive(Debug, Args)]
pub struct SyncArgs {
    #[arg(long, conflicts_with_all = ["status", "migrate_legacy"])]
    pub full: bool,
    #[arg(long, conflicts_with_all = ["full", "migrate_legacy"])]
    pub status: bool,
    #[arg(long, conflicts_with_all = ["full", "status"])]
    pub migrate_legacy: bool,
    #[arg(long, requires = "migrate_legacy", value_name = "DIR")]
    pub from: Option<PathBuf>,
    #[arg(long)]
    pub json: bool,
}

pub fn run() -> i32 {
    run_with_args(std::env::args_os(), Path::new("."))
}

pub fn run_with_args<I, T>(args: I, default_cwd: &Path) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let parsed = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(err) => {
            let code = if err.use_stderr() {
                EXIT_ERROR
            } else {
                EXIT_OK
            };
            let _ = err.print();
            return code;
        }
    };

    let start_dir = parsed.repo.as_deref().unwrap_or(default_cwd);

    let result = dispatch(parsed.command, start_dir);
    map_result_to_exit_code(result)
}

fn map_result_to_exit_code(result: Result<String, EngineError>) -> i32 {
    match result {
        Ok(output) => {
            if !output.is_empty() {
                println!("{output}");
            }
            EXIT_OK
        }
        Err(EngineError::CheckFailed(msg)) => {
            if !msg.is_empty() {
                println!("{msg}");
            }
            EXIT_CHECK_WARN
        }
        Err(err) => {
            eprintln!("error: {err}");
            EXIT_ERROR
        }
    }
}

fn dispatch(command: Option<Command>, start_dir: &Path) -> Result<String, EngineError> {
    match command {
        None => {
            let state = engine::overview(start_dir)?;
            Ok(format::render_overview(&state))
        }
        Some(Command::Sync(args)) => {
            if args.status {
                let status = engine::sync_status(start_dir)?;
                if args.json {
                    serde_json::to_string_pretty(&status)
                        .map_err(|e| EngineError::Runtime(e.to_string()))
                } else {
                    Ok(format::render_sync_status(&status))
                }
            } else if args.migrate_legacy {
                let report = engine::sync_migrate_legacy(start_dir, args.from.as_deref())?;
                if args.json {
                    serde_json::to_string_pretty(&report)
                        .map_err(|e| EngineError::Runtime(e.to_string()))
                } else {
                    Ok(format::render_migrate_legacy_report(&report))
                }
            } else if args.full {
                let report = engine::sync_full(start_dir)?;
                if args.json {
                    serde_json::to_string_pretty(&report)
                        .map_err(|e| EngineError::Runtime(e.to_string()))
                } else {
                    Ok(format::render_sync_report(&report))
                }
            } else {
                let report = engine::sync_incremental(start_dir)?;
                if args.json {
                    serde_json::to_string_pretty(&report)
                        .map_err(|e| EngineError::Runtime(e.to_string()))
                } else {
                    Ok(format::render_sync_report(&report))
                }
            }
        }
        Some(Command::Brief(args)) => {
            let report = engine::run_brief(
                start_dir,
                engine::BriefRequest {
                    terms: args.terms,
                    exact: args.exact,
                    git_ref: args.git_ref,
                    limit: args.limit,
                },
            )?;
            if args.json {
                serde_json::to_string_pretty(&report)
                    .map_err(|e| EngineError::Runtime(e.to_string()))
            } else {
                Ok(format::render_brief(&report))
            }
        }
        Some(Command::Inspect(args)) => {
            let report = engine::run_inspect(
                start_dir,
                engine::InspectRequest {
                    targets: args.targets,
                    git_ref: args.git_ref,
                    full: args.full,
                    grep: args.grep,
                    why: args.why,
                },
            )?;
            if args.json {
                serde_json::to_string_pretty(&report)
                    .map_err(|e| EngineError::Runtime(e.to_string()))
            } else {
                Ok(format::render_inspect(&report))
            }
        }
        Some(Command::Find(args)) => {
            let axis = args.axis.map(|a| match a {
                FindAxis::Tickets => engine::FindAxisKind::Tickets,
                FindAxis::Refs => engine::FindAxisKind::Refs,
                FindAxis::Symbols => engine::FindAxisKind::Symbols,
                FindAxis::Db => engine::FindAxisKind::Db,
                FindAxis::Docs => engine::FindAxisKind::Docs,
                FindAxis::Okf => engine::FindAxisKind::Okf,
            });
            let sort = match args.sort {
                FindSort::Relevance => engine::FindSortKind::Relevance,
                FindSort::Recent => engine::FindSortKind::Recent,
            };
            let report = engine::run_find(
                start_dir,
                engine::FindRequest {
                    terms: args.terms,
                    axis,
                    agg: args.agg,
                    limit: args.limit,
                    all: args.all,
                    since: args.since,
                    not_terms: args.not_terms,
                    no_files: args.no_files,
                    funcs: args.funcs,
                    part: args.part,
                    lines: args.lines,
                    ignore_case: args.ignore_case,
                    sort,
                    git_ref: args.git_ref,
                    exact: args.exact,
                    full: args.full,
                },
            )?;
            if args.json {
                serde_json::to_string_pretty(&report)
                    .map_err(|e| EngineError::Runtime(e.to_string()))
            } else {
                Ok(format::render_find(&report))
            }
        }
        Some(Command::Kb(kb)) => dispatch_kb(kb, start_dir),
    }
}

fn split_csv_opt(raw: Option<String>) -> Option<Vec<String>> {
    raw.map(|s| {
        s.split(',')
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(ToString::to_string)
            .collect()
    })
}

fn parse_kb_sources(raw: &[String]) -> Result<Vec<(String, String)>, EngineError> {
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let Some((id, uri)) = entry.split_once('=') else {
            return Err(EngineError::Runtime(format!(
                "invalid --source `{entry}`: expected `ID=URI`"
            )));
        };
        let id_t = id.trim();
        let uri_t = uri.trim();
        if id_t.is_empty() || uri_t.is_empty() {
            return Err(EngineError::Runtime(format!(
                "invalid --source `{entry}`: ID and URI cannot be empty"
            )));
        }
        out.push((id_t.to_string(), uri_t.to_string()));
    }
    Ok(out)
}

fn dispatch_kb(kb: KbArgs, start_dir: &Path) -> Result<String, EngineError> {
    match kb.subcommand {
        KbSubcommand::Check(args) => engine::kb_check(
            start_dir,
            &args.concepts,
            args.git_ref.as_deref(),
            args.quiet_ok,
        ),
        KbSubcommand::Write(args) => {
            let sources = parse_kb_sources(&args.sources)?;
            let mut body = args.body;
            if args.stdin || body.as_deref() == Some("-") {
                let mut buf = String::new();
                std::io::stdin()
                    .read_to_string(&mut buf)
                    .map_err(|e| EngineError::Runtime(format!("failed reading stdin: {e}")))?;
                body = Some(buf);
            }
            engine::kb_write(
                start_dir,
                engine::KbWriteRequest {
                    concept_id: args.concept_id,
                    concept_type: args.concept_type,
                    title: args.title,
                    desc: args.desc,
                    tags: split_csv_opt(args.tags),
                    aliases: split_csv_opt(args.aliases),
                    sources,
                    status: args.status,
                    by: args.by,
                    body,
                },
            )
        }
        KbSubcommand::Anchor(args) => engine::kb_anchor(
            start_dir,
            &args.concepts,
            args.discover,
            args.refresh_hashes,
        ),
        KbSubcommand::Alias(args) => {
            engine::kb_alias(start_dir, &args.concept_id, &args.terms, args.remove)
        }
        KbSubcommand::Verify(args) => engine::kb_verify(start_dir, &args.concept_id, &args.by),
        KbSubcommand::Deprecate(args) => {
            engine::kb_deprecate(start_dir, &args.concept_id, args.superseded_by.as_deref())
        }
        KbSubcommand::Pack(args) => engine::kb_pack(start_dir, &args.out_archive),
        KbSubcommand::Import(args) => engine::kb_import(start_dir, &args.src, args.check),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_spec_0_1_2() {
        assert_eq!(map_result_to_exit_code(Ok("ok".to_string())), EXIT_OK);
        assert_eq!(
            map_result_to_exit_code(Err(EngineError::CheckFailed("stale".to_string()))),
            EXIT_CHECK_WARN
        );
        assert_eq!(
            map_result_to_exit_code(Err(EngineError::Runtime("boom".to_string()))),
            EXIT_ERROR
        );
    }
}
