use std::collections::BTreeSet;
use std::path::Path;
use std::process::ExitCode;

use anyhow::Result;
use clap::Args;

use crate::commands::who::resolve_target_path;
use crate::core::config::{Config, ResolvedOwner};
use crate::core::files::{is_ownership_path, OwnershipFiles};
use crate::core::ownership::OwnershipResolver;
use crate::core::validate::{self, ValidationReport};
use crate::git::{find_repo_root, list_tracked_files, load_from_checkout};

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
    let tracked = list_tracked_files(&root)?;
    let config = files
        .read_regular("owners.toml")
        .ok()
        .flatten()
        .and_then(|text| Config::parse(text).ok())
        .unwrap_or_default();

    let report = validate::inspect(&files, &config);
    let mut errors: Vec<String> = report.problems.iter().map(ToString::to_string).collect();
    check_noparent_counts(&report, &mut errors);

    if args.paths.is_empty() {
        check_restricted_coverage(&config, &tracked, &mut errors);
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

fn check_restricted_coverage(config: &Config, tracked: &[String], errors: &mut Vec<String>) {
    if config.restricted.is_empty() {
        return;
    }
    let mut counts = vec![0usize; config.restricted.len()];
    for file in tracked {
        let mut matched = Vec::new();
        for (index, rule) in config.restricted.iter().enumerate() {
            if rule.files.iter().any(|glob| glob.0.matches(file)) {
                counts[index] += 1;
                matched.push(rule.owners.as_str());
            }
        }
        if matched.len() > 1 {
            errors.push(format!(
                "owners.toml: overlapping [[restricted]] entries match '{file}': {}",
                matched.join(", ")
            ));
        }
    }
    for (index, count) in counts.into_iter().enumerate() {
        if count == 0 {
            errors.push(format!(
                "owners.toml: restricted[{index}] matches 0 tracked files"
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
