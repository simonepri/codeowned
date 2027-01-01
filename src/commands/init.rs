use std::fs;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Args, ValueEnum};

use crate::commands::lint::ensure_writable;
use crate::git::{find_repo_root, list_tracked_files, LocalFileReader};
use crate::migrate::codeowners::convert_from_codeowners;
use crate::migrate::codeowners_plus::convert_from_codeowners_plus;
use crate::migrate::{compare_approvers, write_generated_files, ApproverSet};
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
    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let repo_root = find_repo_root(&cwd)?;

    let Some(source) = args.from else {
        return init_fresh(&repo_root, args.force);
    };

    let reader = LocalFileReader::new(repo_root.clone());
    let tracked = list_tracked_files(&repo_root)?;

    let migration = match source {
        MigrationSource::Codeowners => convert_from_codeowners(&reader, &tracked)?,
        MigrationSource::CodeownersPlus => convert_from_codeowners_plus(&reader, &tracked)?,
    };

    let summary = compare_approvers(&tracked, &migration)?;
    write_generated_files(&repo_root, &migration, args.force)?;

    for w in &migration.warnings {
        eprintln!("warning: {w}");
    }

    println!("{:>6} files: same approvers", summary.same_count);
    println!(
        "{:>6} files: more people can approve",
        summary.more_approvers.len()
    );
    println!(
        "{:>6} files: fewer people can approve",
        summary.fewer_approvers.len()
    );

    if !summary.more_approvers.is_empty() {
        println!("\nMore people can approve:");
        for d in summary.more_approvers.iter().take(50) {
            println!(
                "  {}: {} -> {}",
                d.path,
                format_set(&d.before),
                format_set(&d.after)
            );
        }
        if summary.more_approvers.len() > 50 {
            println!("  ... and {} more", summary.more_approvers.len() - 50);
        }
    }

    if !summary.fewer_approvers.is_empty() {
        println!("\nFewer people can approve:");
        for d in summary.fewer_approvers.iter().take(50) {
            println!(
                "  {}: {} -> {}",
                d.path,
                format_set(&d.before),
                format_set(&d.after)
            );
        }
        if summary.fewer_approvers.len() > 50 {
            println!("  ... and {} more", summary.fewer_approvers.len() - 50);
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
        ensure_writable(&repo_root.join(rel), force)?;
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

fn format_set(s: &ApproverSet) -> String {
    match s {
        ApproverSet::Anyone => "*".to_string(),
        ApproverSet::Owners(set) if set.is_empty() => "(none)".to_string(),
        ApproverSet::Owners(set) => set.iter().cloned().collect::<Vec<_>>().join(", "),
    }
}
