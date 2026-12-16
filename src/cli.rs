use std::ffi::OsString;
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
    #[arg(long)]
    pub body: Option<String>,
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
                Err(engine::not_implemented("kcli sync --migrate-legacy"))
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
        Some(Command::Brief(_)) => Err(engine::not_implemented("kcli brief")),
        Some(Command::Inspect(_)) => Err(engine::not_implemented("kcli inspect")),
        Some(Command::Find(_)) => Err(engine::not_implemented("kcli find")),
        Some(Command::Kb(_)) => Err(engine::not_implemented("kcli kb")),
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
