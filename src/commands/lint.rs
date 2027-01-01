use std::collections::BTreeSet;
use std::process::ExitCode;

use anyhow::Result;
use clap::Args;

use crate::commands::who::resolve_target_path;
use crate::core::config::{Config, ResolvedOwner};
use crate::core::files::is_ownership_path;
use crate::core::ownership::OwnershipResolver;
use crate::core::validate;
use crate::git::{find_repo_root, list_tracked_files, load_from_checkout};

#[derive(Args)]
pub struct LintArgs {
    /// Optional paths to filter reported problems; defaults to the whole repository.
    pub paths: Vec<String>,
}

pub fn run(args: LintArgs) -> Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    let root = find_repo_root(&cwd)?;
    let files = load_from_checkout(&root)?;
    let tracked = list_tracked_files(&root)?;
    let cfg = files
        .read_regular("owners.toml")
        .ok()
        .flatten()
        .and_then(|t| Config::parse(t).ok())
        .unwrap_or_default();

    let report = validate::inspect(&files, &cfg);
    let mut errors: Vec<String> = report.problems.iter().map(ToString::to_string).collect();

    for np in &report.noparent {
        let ok = np
            .owners
            .iter()
            .any(|o| matches!(o, ResolvedOwner::Wildcard))
            || np.owners.len() >= 2
            || (!np.owners.is_empty()
                && np
                    .owners
                    .iter()
                    .any(|o| matches!(o, ResolvedOwner::Team { .. })));
        if !ok {
            let loc = np
                .line
                .map_or_else(|| np.file.clone(), |l| format!("{}:{l}", np.file));
            errors.push(format!(
                "{loc}: `set noparent` must have at least 2 owners or `*` (found {})",
                np.owners.len()
            ));
        }
    }

    if args.paths.is_empty() {
        if !cfg.restricted.is_empty() {
            let mut counts = vec![0usize; cfg.restricted.len()];
            for file in &tracked {
                let mut matched = Vec::new();
                for (i, r) in cfg.restricted.iter().enumerate() {
                    if r.files.iter().any(|g| g.0.matches(file)) {
                        counts[i] += 1;
                        matched.push(r.owners.as_str());
                    }
                }
                if matched.len() > 1 {
                    errors.push(format!(
                        "owners.toml: overlapping [[restricted]] entries match '{file}': {}",
                        matched.join(", ")
                    ));
                }
            }
            for (i, c) in counts.into_iter().enumerate() {
                if c == 0 {
                    errors.push(format!(
                        "owners.toml: restricted[{i}] matches 0 tracked files"
                    ));
                }
            }
        }
        if files.get("owners.toml").is_some() {
            if let Ok(fo) = OwnershipResolver::new(&files, &cfg).resolve("owners.toml") {
                if !fo
                    .grants
                    .iter()
                    .any(|g| !matches!(g.owner, ResolvedOwner::UnmappedEmail(_)))
                {
                    errors.push("owners.toml: owners.toml itself must have an owner".into());
                }
            }
        }
    } else {
        let filter: BTreeSet<_> = args
            .paths
            .iter()
            .map(|p| resolve_target_path(&root, &cwd, p))
            .collect::<Result<_>>()?;
        for p in &filter {
            if is_ownership_path(p) && files.get(p).is_none() {
                errors.push(format!("{p}: file not found"));
            }
        }
        errors.retain(|e| {
            filter
                .iter()
                .any(|f| e.starts_with(&format!("{f}:")) || e == f)
        });
    }

    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    for e in &errors {
        eprintln!("error: {e}");
    }
    Ok(if errors.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
