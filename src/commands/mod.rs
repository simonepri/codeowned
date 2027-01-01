pub mod check;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "codeowned", version, about = "Google-style OWNERS for GitHub")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check ownership approvals on a pull request.
    Check(check::CheckArgs),
    /// Show who can approve a file.
    Who,
    /// Validate OWNERS files and config.
    Lint,
    /// Initialize OWNERS files and workflows.
    Init,
}

pub fn run() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(cli: Cli) -> anyhow::Result<ExitCode> {
    match cli.command {
        Command::Check(args) => check::run(args),
        Command::Who | Command::Lint | Command::Init => {
            anyhow::bail!("not implemented yet");
        }
    }
}
