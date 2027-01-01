use std::fs;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{bail, Result};
use clap::{Args, ValueEnum};

use crate::git::{find_repo_root, list_tracked_files};
use crate::migrate::{
    compare_approvers, convert_from_codeowners, convert_from_codeowners_plus, write_generated_files,
};
use crate::templates;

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

pub fn run(args: InitArgs) -> Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    let repo_root = find_repo_root(&cwd)?;
    let Some(source) = args.from else {
        return init_fresh(&repo_root, args.force);
    };

    let tracked = list_tracked_files(&repo_root)?;
    let m = match source {
        MigrationSource::Codeowners => convert_from_codeowners(&repo_root, &tracked)?,
        MigrationSource::CodeownersPlus => convert_from_codeowners_plus(&repo_root, &tracked)?,
    };
    let (same, more, fewer) = compare_approvers(&tracked, &m)?;
    write_generated_files(&repo_root, &m, args.force)?;
    for w in &m.warnings {
        eprintln!("warning: {w}");
    }
    println!("{same:>6} files: same approvers");
    println!("{:>6} files: more people can approve", more.len());
    println!("{:>6} files: fewer people can approve", fewer.len());
    for (title, lines) in [
        ("More people can approve:", &more),
        ("Fewer people can approve:", &fewer),
    ] {
        if !lines.is_empty() {
            println!("\n{title}");
            for l in lines {
                println!("  {l}");
            }
        }
    }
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
        let p = repo_root.join(rel);
        if p.exists() && !force {
            bail!("{} already exists (pass --force to overwrite)", p.display());
        }
    }
    for (rel, content) in &files {
        let p = repo_root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&p, content)?;
        println!("created {rel}");
    }
    Ok(ExitCode::SUCCESS)
}
