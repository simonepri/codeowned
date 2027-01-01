use std::collections::BTreeSet;
use std::path::Path;
use std::process::ExitCode;

use anyhow::Result;
use clap::Args;

use crate::commands::who::resolve_target_path;
use crate::core::config::{Config, ResolvedOwner};
use crate::core::files::{is_ownership_path, FileEntry, OwnershipFiles};
use crate::core::owners_file;
use crate::core::ownership::OwnershipResolver;
use crate::core::validate::{self, ValidationReport};
use crate::git::{find_repo_root, load_from_checkout};

/// CLI arguments for `codeowned lint`.
#[derive(Args)]
pub struct LintArgs {
    /// Optional paths to filter reported problems; defaults to the whole repository.
    pub paths: Vec<String>,
}

/// Validates ownership files and configuration in the local checkout.
pub fn run(args: LintArgs) -> Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    let root = find_repo_root(&cwd)?;
    let files = load_from_checkout(&root)?;
    let config = files
        .read_regular("owners.toml")
        .ok()
        .flatten()
        .and_then(|text| Config::parse(text).ok())
        .unwrap_or_default();

    let report = validate::inspect(&files, &config);
    let mut errors: Vec<String> = report.problems.iter().map(ToString::to_string).collect();
    check_noparent_counts(&report, &mut errors);
    check_needless_rules(&files, &mut errors);

    if args.paths.is_empty() {
        check_config_ownership(&files, &config, &mut errors);
    } else {
        apply_path_filter(&root, &cwd, &args.paths, &files, &mut errors)?;
    }

    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    for error in &errors {
        eprintln!("error: {error}");
    }
    Ok(if errors.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn check_noparent_counts(report: &ValidationReport, errors: &mut Vec<String>) {
    for rule in &report.noparent {
        let has_wildcard = rule
            .owners
            .iter()
            .any(|owner| matches!(owner, ResolvedOwner::Wildcard));
        let has_team = rule
            .owners
            .iter()
            .any(|owner| matches!(owner, ResolvedOwner::Team { .. }));
        let valid = has_wildcard || rule.owners.len() >= 2 || (!rule.owners.is_empty() && has_team);
        if !valid {
            let loc = rule
                .line
                .map_or_else(|| rule.file.clone(), |line| format!("{}:{line}", rule.file));
            errors.push(format!(
                "{loc}: `set noparent` must have at least 2 owners or `*` (found {})",
                rule.owners.len()
            ));
        }
    }
}

/// Finds `OWNERS` files that change nothing, and `set noparent` lines that don't say why.
fn check_needless_rules(files: &OwnershipFiles, errors: &mut Vec<String>) {
    for (path, entry) in files.iter() {
        if let Some(above) = validate::same_rules_above(files, path) {
            errors.push(format!(
                "{path}: has the same rules as {above}, which already covers this folder; remove it"
            ));
        }
        let FileEntry::Regular(text) = entry else {
            continue;
        };
        // Files that don't parse are already reported.
        let parsed = owners_file::parse(path, text).unwrap_or_default();
        for line in parsed.unexplained_noparent {
            errors.push(format!(
                "{path}:{line}: add a comment that says why parent owners can't approve here"
            ));
        }
    }
}

fn check_config_ownership(files: &OwnershipFiles, config: &Config, errors: &mut Vec<String>) {
    if files.get("owners.toml").is_none() {
        return;
    }
    if let Ok(ownership) = OwnershipResolver::new(files, config).resolve("owners.toml") {
        let has_owner = ownership
            .grants
            .iter()
            .any(|grant| !matches!(grant.owner, ResolvedOwner::UnmappedEmail(_)));
        if !has_owner {
            errors.push("owners.toml: owners.toml itself must have an owner".into());
        }
    }
}

fn apply_path_filter(
    repo_root: &Path,
    cwd: &Path,
    raw_paths: &[String],
    files: &OwnershipFiles,
    errors: &mut Vec<String>,
) -> Result<()> {
    let filter: BTreeSet<String> = raw_paths
        .iter()
        .map(|path| resolve_target_path(repo_root, cwd, path))
        .collect::<Result<_>>()?;
    for path in &filter {
        if is_ownership_path(path) && files.get(path).is_none() {
            errors.push(format!("{path}: file not found"));
        }
    }
    errors.retain(|error| {
        filter
            .iter()
            .any(|target| error.starts_with(&format!("{target}:")) || error == target)
    });
    Ok(())
}
