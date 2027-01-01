use std::collections::BTreeMap;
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

/// Creates the config, `OWNERS` files and workflows, from scratch or from another tool's rules.
pub fn run(args: InitArgs) -> Result<ExitCode> {
    let repo_root = find_repo_root(&std::env::current_dir()?)?;
    let workflow = |content: &str| {
        // Use the action of the same release as this binary.
        content.replace("@vVERSION", concat!("@v", env!("CARGO_PKG_VERSION")))
    };
    let mut files = BTreeMap::from([
        (
            ".github/workflows/owners.yml".to_string(),
            workflow(templates::WORKFLOW_OWNERS),
        ),
        (
            ".github/workflows/owners-review.yml".to_string(),
            workflow(templates::WORKFLOW_OWNERS_REVIEW),
        ),
    ]);

    let Some(source) = args.from else {
        files.insert("owners.toml".into(), templates::OWNERS_TOML.into());
        files.insert("OWNERS".into(), templates::ROOT_OWNERS.into());
        write_files(&repo_root, &files, args.force)?;
        for path in files.keys() {
            println!("created {path}");
        }
        println!("next: add at least one owner to OWNERS, then run `codeowned lint`");
        return Ok(ExitCode::SUCCESS);
    };

    let tracked = list_tracked_files(&repo_root)?;
    let migration = match source {
        MigrationSource::Codeowners => codeowners::convert(&repo_root, &tracked)?,
        MigrationSource::CodeownersPlus => codeowners_plus::convert(&repo_root, &tracked)?,
    };
    let comparison = migrate::compare(&migration)?;
    files.insert("owners.toml".into(), migration.owners_toml.clone());
    files.extend(migration.owners_files.clone());
    write_files(&repo_root, &files, args.force)?;
    for warning in &migration.warnings {
        eprintln!("warning: {warning}");
    }
    print!("{}", migrate::format_report(&comparison, &migration));
    Ok(ExitCode::SUCCESS)
}

fn write_files(repo_root: &Path, files: &BTreeMap<String, String>, force: bool) -> Result<()> {
    if let Some(path) = files.keys().find(|path| repo_root.join(path).exists()) {
        if !force {
            bail!("{path} already exists (pass --force to overwrite)");
        }
    }
    for (path, content) in files {
        let path = repo_root.join(path);
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(path, content)?;
    }
    Ok(())
}
