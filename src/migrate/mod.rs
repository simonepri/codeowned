pub mod codeowners;
pub mod codeowners_plus;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::Result;

use crate::core::config::{Config, UnownedPolicy};
use crate::core::ownership::{MemoryFiles, OwnershipResolver};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApproverSet {
    Anyone,
    Owners(BTreeSet<String>),
}

pub struct GeneratedMigration {
    pub config_toml: String,
    pub owners_files: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    pub before: BTreeMap<String, ApproverSet>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileApproverDiff {
    pub path: String,
    pub before: ApproverSet,
    pub after: ApproverSet,
}

#[derive(Debug, Default)]
pub struct ComparisonSummary {
    pub same_count: usize,
    pub more_approvers: Vec<FileApproverDiff>,
    pub fewer_approvers: Vec<FileApproverDiff>,
}

pub fn write_generated_files(
    repo_root: &Path,
    migration: &GeneratedMigration,
    force: bool,
) -> Result<Vec<String>> {
    let mut all_paths = vec!["owners.toml".to_string()];
    all_paths.extend(migration.owners_files.keys().cloned());

    if !force {
        for rel in &all_paths {
            let p = repo_root.join(rel);
            if p.exists() {
                anyhow::bail!("{} already exists (pass --force to overwrite)", p.display());
            }
        }
    }

    fs::write(repo_root.join("owners.toml"), &migration.config_toml)?;
    for (rel, content) in &migration.owners_files {
        let full = repo_root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(full, content)?;
    }
    Ok(all_paths)
}

pub fn compare_approvers(
    tracked_files: &[String],
    migration: &GeneratedMigration,
) -> Result<ComparisonSummary> {
    let cfg = Config::parse(&migration.config_toml)?;
    let mut mem = MemoryFiles::default();
    mem.insert("owners.toml", migration.config_toml.clone());
    for (path, content) in &migration.owners_files {
        mem.insert(path.clone(), content.clone());
    }

    let mut resolver = OwnershipResolver::new(&mem, &cfg);
    let mut summary = ComparisonSummary::default();

    for file in tracked_files {
        let before = migration
            .before
            .get(file)
            .cloned()
            .unwrap_or_else(|| ApproverSet::Owners(BTreeSet::new()));
        let fo = resolver.resolve(file)?;
        let after =
            if fo.has_wildcard() || (!fo.is_covered() && cfg.unowned == UnownedPolicy::Allow) {
                ApproverSet::Anyone
            } else {
                let set = fo
                    .grants
                    .iter()
                    .map(|g| g.owner.to_string().to_ascii_lowercase())
                    .collect();
                ApproverSet::Owners(set)
            };

        if before == after {
            summary.same_count += 1;
            continue;
        }

        let diff = FileApproverDiff {
            path: file.clone(),
            before: before.clone(),
            after: after.clone(),
        };

        match (&before, &after) {
            (ApproverSet::Anyone, ApproverSet::Owners(_)) => {
                summary.fewer_approvers.push(diff);
            }
            (ApproverSet::Owners(_), ApproverSet::Anyone) => {
                summary.more_approvers.push(diff);
            }
            (ApproverSet::Owners(b), ApproverSet::Owners(a)) => {
                if b.is_subset(a) {
                    summary.more_approvers.push(diff);
                } else {
                    summary.fewer_approvers.push(diff);
                }
            }
            (ApproverSet::Anyone, ApproverSet::Anyone) => {
                summary.same_count += 1;
            }
        }
    }

    Ok(summary)
}

pub fn format_owners_file(
    globals: &BTreeSet<String>,
    per_file: &[(String, Vec<String>)],
) -> String {
    let mut out = String::new();
    for owner in globals {
        out.push_str(owner);
        out.push('\n');
    }
    for (glob, owners) in per_file {
        if owners.is_empty() {
            out.push_str(&format!("per-file {glob}=*\n"));
        } else {
            out.push_str(&format!("per-file {glob}={}\n", owners.join(",")));
        }
    }
    out
}

pub fn normalize_owner_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "*" || trimmed.starts_with('@') || trimmed.contains('@') {
        trimmed.to_string()
    } else {
        format!("@{trimmed}")
    }
}
