use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Top-level `tippet` command-line interface.
#[derive(Debug, Parser)]
#[command(
    name = "tippet",
    version,
    about = "High-performance columnar data integration engine"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Execute (or dry-run validate) **Pipelines** defined in a TOML configuration file.
    Run(RunArgs),
}

/// Arguments for `tippet run`.
#[derive(Debug, Args)]
pub struct RunArgs {
    /// Path to the TOML configuration file.
    pub config: PathBuf,

    /// Run only the named expanded **Pipeline**(s) (repeatable or comma-separated).
    #[arg(long, value_delimiter = ',')]
    pub only: Vec<String>,

    /// Validate config, **Connections**, and discovered schemas without writing files or mutating state.
    #[arg(long)]
    pub dry_run: bool,

    /// Abort remaining **Pipelines** immediately when any **Pipeline** fails.
    #[arg(long)]
    pub fail_fast: bool,

    /// Structured log output format.
    #[arg(long, value_enum, default_value_t = LogFormat::Text)]
    pub log_format: LogFormat,
}

/// Supported structured logging output formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LogFormat {
    Text,
    Json,
}
