use std::fs;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{bail, Result};
use clap::{Args, ValueEnum};

use crate::git::{find_repo_root, list_tracked_files};
use crate::migrate::{self, codeowners, codeowners_plus};
use crate::templates;

/// CLI arguments for `codeowned init`.
#[derive(Args)]
pub struct InitArgs {
    /// Convert existing rules from another tool.
    #[arg(long, value_enum)]
    pub from: Option<MigrationSource>,
    /// Overwrite existing files.
    #[arg(long)]
    pub force: bool,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum MigrationSource {
    Codeowners,
    CodeownersPlus,
}

/// Scaffolds starter `owners.toml`/`OWNERS`/workflows or migrates from an existing tool.
pub fn run(args: InitArgs) -> Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    let repo_root = find_repo_root(&cwd)?;
    let Some(source) = args.from else {
        return init_fresh(&repo_root, args.force);
    };

    let tracked = list_tracked_files(&repo_root)?;
    let migration = match source {
        MigrationSource::Codeowners => codeowners::convert(&repo_root, &tracked)?,
        MigrationSource::CodeownersPlus => codeowners_plus::convert(&repo_root, &tracked)?,
    };
    let comparison = migrate::compare(&migration)?;
    migrate::write_files(&repo_root, &migration, args.force)?;
    for warning in &migration.warnings {
        eprintln!("warning: {warning}");
    }
    print!("{}", migrate::format_report(&comparison, &migration));
    Ok(ExitCode::SUCCESS)
}

fn init_fresh(repo_root: &Path, force: bool) -> Result<ExitCode> {
    let files = [
        ("owners.toml", templates::OWNERS_TOML),
        ("OWNERS", templates::ROOT_OWNERS),
        (".github/workflows/owners.yml", templates::WORKFLOW_OWNERS),
        (
            ".github/workflows/owners-review.yml",
            templates::WORKFLOW_OWNERS_REVIEW,
        ),
    ];
    for (rel, _) in &files {
        let path = repo_root.join(rel);
        if path.exists() && !force {
            bail!(
                "{} already exists (pass --force to overwrite)",
                path.display()
            );
        }
    }
    for (rel, content) in &files {
        let path = repo_root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Generated workflows use the action of the same release as this binary.
        let content = content.replace("@vVERSION", concat!("@v", env!("CARGO_PKG_VERSION")));
        fs::write(&path, content)?;
        println!("created {rel}");
    }
    println!("next: add at least one owner to OWNERS, then run `codeowned lint`");
    Ok(ExitCode::SUCCESS)
}
