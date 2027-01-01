use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::Path;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::Args;

use crate::commands::who::resolve_target_path;
use crate::core::config::{Config, IdentityMode, ResolvedOwner};
use crate::core::owners_file::{self, is_valid_owners_filename, ImportMode};
use crate::core::ownership::{resolve_import_path, FileRead, FileReader, OwnershipResolver};
use crate::git::{find_repo_root, list_tracked_files, LocalFileReader};

#[derive(Args)]
pub struct LintArgs {
    /// Optional paths to check; defaults to all ownership files in the repository.
    pub paths: Vec<String>,
}

pub fn run(args: LintArgs) -> Result<ExitCode> {
    let cwd = std::env::current_dir().context("failed to read current working directory")?;
    let repo_root = find_repo_root(&cwd)?;
    let reader = LocalFileReader::new(repo_root.clone());

    let tracked = list_tracked_files(&repo_root)?;
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    let config = match reader.read_file("owners.toml") {
        Ok(FileRead::Found(text)) => match Config::parse(&text) {
            Ok(c) => c,
            Err(err) => {
                errors.push(err.to_string());
                Config::default()
            }
        },
        Ok(FileRead::Missing) => Config::default(),
        Ok(FileRead::NotRegularFile { kind }) => {
            errors.push(format!("owners.toml is a {kind}, expected a regular file"));
            Config::default()
        }
        Err(err) => {
            errors.push(err.to_string());
            Config::default()
        }
    };

    // Validate restrictions against tracked files when linting the full repo.
    if args.paths.is_empty() && !config.restricted.is_empty() {
        validate_restrictions(&config, &tracked, &reader, &mut errors);
    }

    let candidate_files = collect_owners_files(&repo_root, &cwd, &args.paths, &tracked)?;
    let mut parsed_files = BTreeMap::new();

    for path in &candidate_files {
        match reader.read_file(path) {
            Ok(FileRead::Found(text)) => match owners_file::parse(path, &text) {
                Ok(parsed) => {
                    check_file_rules(path, &parsed, &config, &mut errors, &mut warnings);
                    parsed_files.insert(path.clone(), parsed);
                }
                Err(err) => errors.push(err.to_string()),
            },
            Ok(FileRead::Missing) => {
                if !args.paths.is_empty() {
                    errors.push(format!("{path}: file not found"));
                }
            }
            Ok(FileRead::NotRegularFile { kind }) => {
                errors.push(format!(
                    "{path}: OWNERS file is a {kind}, expected a regular file"
                ));
            }
            Err(err) => errors.push(err.to_string()),
        }
    }

    // Validate imports, cycles, and `set noparent` owner counts across parsed OWNERS files.
    let mut resolver = OwnershipResolver::new(&reader, &config);
    for (path, parsed) in &parsed_files {
        check_imports_and_cycles(path, parsed, &reader, &mut errors, &mut warnings);

        if parsed.ignore_parent {
            match resolver.resolve_file_only_global(path) {
                Ok((grants, _)) => {
                    let has_wildcard = grants
                        .iter()
                        .any(|g| matches!(g.owner, ResolvedOwner::Wildcard));
                    let count = count_distinct_non_unmapped(&grants);
                    if !has_wildcard && count < 2 {
                        errors.push(format!(
                            "{path}: `set noparent` must have at least 2 owners or `*` (found {count})"
                        ));
                    }
                }
                Err(err) => errors.push(err.to_string()),
            }
        }
    }

    for w in &warnings {
        eprintln!("warning: {w}");
    }
    for e in &errors {
        eprintln!("error: {e}");
    }

    if errors.is_empty() {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

fn collect_owners_files(
    repo_root: &Path,
    cwd: &Path,
    requested: &[String],
    tracked: &[String],
) -> Result<BTreeSet<String>> {
    let mut files = BTreeSet::new();
    if requested.is_empty() {
        for p in tracked {
            if is_valid_owners_filename(p) {
                files.insert(p.clone());
            }
        }
    } else {
        for raw in requested {
            let rel = resolve_target_path(repo_root, cwd, raw)?;
            if is_valid_owners_filename(&rel) {
                files.insert(rel);
            }
        }
    }
    Ok(files)
}

fn validate_restrictions(
    config: &Config,
    tracked: &[String],
    reader: &LocalFileReader,
    errors: &mut Vec<String>,
) {
    let mut matched_counts = vec![0usize; config.restricted.len()];

    for file in tracked {
        let mut matched_rules = Vec::new();
        for (idx, rule) in config.restricted.iter().enumerate() {
            if rule.files.iter().any(|g| g.matches(file)) {
                matched_counts[idx] += 1;
                matched_rules.push(rule.owners_path.as_str());
            }
        }
        if matched_rules.len() > 1 {
            errors.push(format!(
                "owners.toml: overlapping [[restricted]] entries match '{file}': {}",
                matched_rules.join(", ")
            ));
        }
    }

    for (idx, rule) in config.restricted.iter().enumerate() {
        if matched_counts[idx] == 0 {
            errors.push(format!(
                "owners.toml: restricted[{idx}] matches 0 tracked files"
            ));
        }
        match reader.read_file(&rule.owners_path) {
            Ok(FileRead::Found(text)) => {
                if let Err(err) = owners_file::parse(&rule.owners_path, &text) {
                    errors.push(err.to_string());
                }
            }
            Ok(FileRead::Missing) => {
                errors.push(format!(
                    "owners.toml: restricted[{idx}].owners '{}' does not exist",
                    rule.owners_path
                ));
            }
            Ok(FileRead::NotRegularFile { kind }) => {
                errors.push(format!(
                    "owners.toml: restricted[{idx}].owners '{}' is a {kind}",
                    rule.owners_path
                ));
            }
            Err(err) => errors.push(err.to_string()),
        }
    }
}

fn check_file_rules(
    path: &str,
    parsed: &owners_file::OwnersFile,
    config: &Config,
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    for g in &parsed.global_owners {
        check_owner(path, g.line, &g.owner, config, errors);
    }
    for rule in &parsed.per_file {
        for g in &rule.globs {
            if g.as_str().contains('/') {
                warnings.push(format!(
                    "{path}:{}: glob {:?} contains '/'; consider a nested OWNERS file instead",
                    rule.line,
                    g.as_str()
                ));
            }
        }
        for owner in &rule.owners {
            check_owner(path, rule.line, owner, config, errors);
        }
    }
}

fn check_owner(
    path: &str,
    line: usize,
    owner: &owners_file::OwnerRef,
    config: &Config,
    errors: &mut Vec<String>,
) {
    match config.resolve_owner(owner) {
        Ok(ResolvedOwner::UnmappedEmail(email)) if config.identity == IdentityMode::Github => {
            errors.push(format!(
                "{path}:{line}: email '{email}' has no GitHub mapping in owners.toml [identities]"
            ));
        }
        Ok(_) => {}
        Err(msg) => errors.push(format!("{path}:{line}: {msg}")),
    }
}

fn check_imports_and_cycles(
    root_path: &str,
    root_file: &owners_file::OwnersFile,
    reader: &LocalFileReader,
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let mut visited: HashSet<(String, ImportMode)> = HashSet::new();
    visited.insert((root_path.to_string(), ImportMode::All));
    let mut queue: VecDeque<(String, ImportMode, String, usize)> = VecDeque::new();

    for imp in &root_file.imports {
        queue.push_back((root_path.to_string(), imp.mode, imp.path.clone(), imp.line));
    }
    for rule in &root_file.per_file {
        for imp in &rule.imports {
            queue.push_back((root_path.to_string(), imp.mode, imp.path.clone(), imp.line));
        }
    }

    while let Some((from, mode, raw_target, line)) = queue.pop_front() {
        let resolved = match resolve_import_path(&from, &raw_target) {
            Ok(p) => p,
            Err(msg) => {
                errors.push(format!("{from}:{line}: {msg}"));
                continue;
            }
        };
        if resolved == root_path {
            warnings.push(format!("{from}:{line}: import cycle back to '{root_path}'"));
            continue;
        }
        if !visited.insert((resolved.clone(), mode)) {
            continue;
        }

        match reader.read_file(&resolved) {
            Ok(FileRead::Found(text)) => match owners_file::parse(&resolved, &text) {
                Ok(parsed) => {
                    for imp in &parsed.imports {
                        let next_mode = if mode == ImportMode::GlobalOnly {
                            ImportMode::GlobalOnly
                        } else {
                            imp.mode
                        };
                        queue.push_back((resolved.clone(), next_mode, imp.path.clone(), imp.line));
                    }
                    if mode == ImportMode::All {
                        for rule in &parsed.per_file {
                            for imp in &rule.imports {
                                queue.push_back((
                                    resolved.clone(),
                                    ImportMode::GlobalOnly,
                                    imp.path.clone(),
                                    imp.line,
                                ));
                            }
                        }
                    }
                }
                Err(err) => errors.push(err.to_string()),
            },
            Ok(FileRead::Missing) => {
                errors.push(format!(
                    "{from}:{line}: imported file '{resolved}' does not exist"
                ));
            }
            Ok(FileRead::NotRegularFile { kind }) => {
                errors.push(format!(
                    "{from}:{line}: imported file '{resolved}' is a {kind}"
                ));
            }
            Err(err) => errors.push(err.to_string()),
        }
    }
}

fn count_distinct_non_unmapped(grants: &[crate::core::ownership::OwnerGrant]) -> usize {
    let mut set = BTreeSet::new();
    for g in grants {
        match &g.owner {
            ResolvedOwner::User(u) => {
                set.insert(format!("u:{}", u.to_ascii_lowercase()));
            }
            ResolvedOwner::Team { org, slug } => {
                set.insert(format!(
                    "t:{}/{}",
                    org.to_ascii_lowercase(),
                    slug.to_ascii_lowercase()
                ));
            }
            ResolvedOwner::UnmappedEmail(e) => {
                set.insert(format!("e:{}", e.to_ascii_lowercase()));
            }
            ResolvedOwner::Wildcard => {}
        }
    }
    set.len()
}

pub fn ensure_writable(path: &Path, force: bool) -> Result<()> {
    if path.exists() && !force {
        bail!(
            "{} already exists (pass --force to overwrite)",
            path.display()
        );
    }
    Ok(())
}
