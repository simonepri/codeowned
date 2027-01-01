pub mod check;
pub mod init;
pub mod lint;
pub mod who;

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
    Who(who::WhoArgs),
    /// Validate OWNERS files and config.
    Lint(lint::LintArgs),
    /// Initialize OWNERS files and workflows.
    Init(init::InitArgs),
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
        Command::Who(args) => who::run(args),
        Command::Lint(args) => lint::run(args),
        Command::Init(args) => init::run(args),
    }
}
