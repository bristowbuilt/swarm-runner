use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use swarm_runner::cli::{Cli, run_cli};

#[tokio::main]
async fn main() -> ExitCode {
    let _ = tracing_subscriber::fmt()
        // Warnings show unless RUST_LOG says otherwise; the bare default hides all but errors.
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .try_init();

    let cli = Cli::parse();
    run_cli(cli).await
}
