use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use tippet_cli::cli::{Cli, Command, LogFormat};
use tippet_cli::config::load_config_from_path;
use tippet_cli::error::CliError;
use tippet_cli::registry::ConnectorRegistry;
use tippet_cli::runner::{RunOptions, execute_run};

fn init_tracing(format: LogFormat) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    match format {
        LogFormat::Text => {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .compact()
                .init();
        }
        LogFormat::Json => {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .json()
                .init();
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        Command::Run(args) => {
            init_tracing(args.log_format);

            let config = match load_config_from_path(&args.config) {
                Ok(cfg) => cfg,
                Err(err) => {
                    tracing::error!(error = %err, "failed to load configuration");
                    return exit_code_for_error(&err);
                }
            };

            let registry = ConnectorRegistry::with_builtins();
            let options = RunOptions {
                only: args.only,
                dry_run: args.dry_run,
                fail_fast: args.fail_fast,
            };

            match execute_run(&config, &registry, &options).await {
                Ok(report) if report.any_failed() => ExitCode::from(1),
                Ok(_) => ExitCode::SUCCESS,
                Err(err) => {
                    tracing::error!(error = %err, "run failed");
                    exit_code_for_error(&err)
                }
            }
        }
    }
}

fn exit_code_for_error(err: &CliError) -> ExitCode {
    match err {
        CliError::Config(_) => ExitCode::from(2),
        CliError::Runtime(_) => ExitCode::from(1),
    }
}
