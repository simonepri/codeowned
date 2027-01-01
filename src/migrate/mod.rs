//! Turns another tool's rules into `OWNERS` files, and lists every file whose approvers change.
//!
//! Each source module only parses its format. Placing rules, writing files and comparing approvers
//! happen here, so both sources behave the same.

pub mod codeowners;
pub mod codeowners_plus;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::core::config::{Config, UnownedPolicy};
use crate::core::files::OwnershipFiles;
use crate::core::glob::Glob;
use crate::core::ownership::{FileOwnership, OwnershipResolver};

/// Who can approve a file. `None` means that anyone can, or that no approval is needed.
pub type Approvers = Option<BTreeSet<String>>;

/// The generated files, and what the old tool said about every tracked file.
pub struct Migration {
    pub owners_toml: String,
    pub owners_files: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    pub before: BTreeMap<String, Approvers>,
    /// Files that need a second approval today. `OWNERS` files can't express that.
    pub second_approval_dropped: Vec<String>,
}

/// Approver changes, grouped by what they were before and after.
#[derive(Default)]
pub struct Comparison {
    same_count: usize,
    more: BTreeMap<(String, String), Vec<String>>,
    fewer: BTreeMap<(String, String), Vec<String>>,
}

/// Writes the generated files. Checks all of them first, so a conflict leaves nothing half-written.
pub fn write_files(repo_root: &Path, migration: &Migration, force: bool) -> Result<()> {
    let mut files = migration.owners_files.clone();
    files.insert("owners.toml".into(), migration.owners_toml.clone());
    for path in files.keys().map(|rel| repo_root.join(rel)) {
        if path.exists() && !force {
            bail!(
                "{} already exists (pass --force to overwrite)",
                path.display()
            );
        }
    }
    for (rel, content) in files {
        let path = repo_root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
    }
    Ok(())
}

/// Resolves every tracked file with the generated rules and compares it with the old tool.
pub fn compare(migration: &Migration) -> Result<Comparison> {
    let config = Config::parse(&migration.owners_toml)?;
    let mut files = OwnershipFiles::default();
    for (path, content) in &migration.owners_files {
        files.insert_regular(path.clone(), content.clone());
    }
    let mut resolver = OwnershipResolver::new(&files, &config);
    let mut comparison = Comparison::default();
    for (file, before) in &migration.before {
        let after = approvers_of(&resolver.resolve(file)?, &config);
        if *before == after {
            comparison.same_count += 1;
            continue;
        }
        let someone_lost_approval = match (before, &after) {
            (Some(before), Some(after)) => !before.is_subset(after),
            (before, _) => before.is_none(),
        };
        let groups = if someone_lost_approval {
            &mut comparison.fewer
        } else {
            &mut comparison.more
        };
        let change = (format_approvers(before), format_approvers(&after));
        groups.entry(change).or_default().push(file.clone());
    }
    Ok(comparison)
}

pub fn format_report(comparison: &Comparison, migration: &Migration) -> String {
    let mut out = format!("{} files: same approvers\n", comparison.same_count);
    for (label, groups) in [
        ("more people can approve", &comparison.more),
        ("fewer people can approve", &comparison.fewer),
    ] {
        let total: usize = groups.values().map(Vec::len).sum();
        if total > 0 {
            out += &format!("{total} files: {label}:\n");
        }
        for ((before, after), files) in groups {
            out += &format!("  {} files: {before} -> {after}\n", files.len());
            for file in files {
                out += &format!("    {file}\n");
            }
        }
    }
    let dropped = &migration.second_approval_dropped;
    if !dropped.is_empty() {
        out += &format!(
            "{} files: a second required approval is dropped:\n",
            dropped.len()
        );
        for file in dropped {
            out += &format!("  {file}\n");
        }
    }
    out
}

fn approvers_of(ownership: &FileOwnership, config: &Config) -> Approvers {
    let unowned = !ownership.is_covered() && config.unowned == UnownedPolicy::Allow;
    if ownership.has_wildcard() || unowned {
        return None;
    }
    let owners = ownership.grants.iter().map(|grant| grant.owner.to_string());
    Some(owners.collect())
}

fn format_approvers(approvers: &Approvers) -> String {
    match approvers {
        None => "*".into(),
        Some(owners) if owners.is_empty() => "(none)".into(),
        Some(owners) => owners.iter().cloned().collect::<Vec<_>>().join(", "),
    }
}

/// The rules of the `OWNERS` files being generated, by folder.
#[derive(Default)]
struct OwnersTree(BTreeMap<String, FolderRules>);

#[derive(Default)]
struct FolderRules {
    owners: BTreeSet<String>,
    per_file: Vec<String>,
}

impl OwnersTree {
    fn add_folder_owners(&mut self, folder: &str, owners: &[String]) {
        let rules = self.0.entry(folder.into()).or_default();
        rules.owners.extend(owners.iter().cloned());
    }

    /// Adds a rule to the deepest folder that its glob names, so `a/b/*.rs` in the root becomes
    /// `*.rs` in `a/b`. In `glob`, `**/` also matches no folder at all, as in both source formats.
    fn add(&mut self, folder: &str, glob: &str, owners: &[String]) {
        let segments: Vec<&str> = glob.split('/').collect();
        let named = segments[..segments.len() - 1]
            .iter()
            .take_while(|segment| !has_glob_chars(segment))
            .count();
        let folder = join(folder, &segments[..named].join("/"));
        let rest = segments[named..].join("/");
        if matches!(rest.as_str(), "**" | "**/*" | "**/**") {
            return self.add_folder_owners(&folder, owners);
        }
        // A per-file glob already matches at any depth, but its `**/` needs at least one folder.
        let any_depth = rest.trim_start_matches("**/").replace("**/", "{**/,}");
        let rule = format!("per-file {any_depth}={}\n", owners.join(","));
        self.0.entry(folder).or_default().per_file.push(rule);
    }

    fn render(self) -> BTreeMap<String, String> {
        let render_folder = |(folder, rules): (String, FolderRules)| {
            let owners: String = rules.owners.iter().map(|o| format!("{o}\n")).collect();
            (join(&folder, "OWNERS"), owners + &rules.per_file.concat())
        };
        self.0.into_iter().map(render_folder).collect()
    }
}

fn has_glob_chars(text: &str) -> bool {
    text.contains(['*', '?', '[', '{'])
}

fn join(folder: &str, rest: &str) -> String {
    match (folder, rest) {
        ("", rest) => rest.into(),
        (folder, "") => folder.into(),
        (folder, rest) => format!("{folder}/{rest}"),
    }
}

/// Parses the owners of a rule. No owners, or `*`, means that anyone can approve.
fn parse_owners<'a>(tokens: impl Iterator<Item = &'a str>) -> Vec<String> {
    let owners: Vec<String> = tokens
        .map(|token| match token.to_ascii_lowercase() {
            owner if owner == "*" || owner.contains('@') => owner,
            name => format!("@{name}"),
        })
        .collect();
    if owners.is_empty() || owners.iter().any(|owner| owner == "*") {
        return vec!["*".into()];
    }
    owners
}

fn to_approvers(owners: &[String]) -> Approvers {
    (owners != ["*"]).then(|| owners.iter().cloned().collect())
}

/// Reads a file that may not exist. Any other failure is an error, so no rule is lost silently.
fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
    }
}

fn matches_any<'a>(glob: &Glob, mut files: impl Iterator<Item = &'a String>) -> bool {
    files.any(|file| glob.matches(file))
}
