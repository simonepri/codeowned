//! Reads Codeowners Plus: a `.codeowners` file per folder, and one winning rule per file.

use std::collections::{BTreeMap, BTreeSet};
use std::iter::successors;
use std::path::Path;

use anyhow::Result;
use serde::Deserialize;

use super::{
    has_glob_chars, join, parse_owners, read_optional, to_approvers, Approvers, Migration,
    OwnersTree,
};
use crate::core::glob::Glob;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Settings {
    ignore: Vec<String>,
    allow_self_approval: bool,
    disable_smart_dismissal: bool,
    unskippable_reviewers: Vec<String>,
}

/// One `.codeowners` file. Its globs are relative to its folder.
#[derive(Default)]
struct FolderRules {
    fallback: Option<Vec<String>>,
    /// In the order they are tried: the first match wins.
    rules: Vec<(Glob, Vec<String>)>,
    second_approval: Vec<Glob>,
}

pub fn convert(repo_root: &Path, tracked: &[String]) -> Result<Migration> {
    let settings: Settings = match read_optional(&repo_root.join("codeowners.toml"))? {
        Some(text) => toml::from_str(&text)?,
        None => Settings::default(),
    };
    let mut warnings = Vec::new();
    if !settings.unskippable_reviewers.is_empty() {
        warnings.push("codeowners.toml: unskippable_reviewers has no equivalent".into());
    }
    let folders = read_folders(repo_root, tracked, &mut warnings)?;
    let ignored = settings
        .ignore
        .iter()
        .map(|entry| Ignore::parse(entry))
        .collect::<Result<Vec<_>>>()?;

    let mut before = BTreeMap::new();
    let mut second_approval_dropped = Vec::new();
    for file in tracked {
        if ignored.iter().any(|ignore| ignore.matches(file)) {
            before.insert(file.clone(), None);
            continue;
        }
        before.insert(file.clone(), approvers(file, &folders));
        if needs_second_approval(file, &folders) {
            second_approval_dropped.push(file.clone());
        }
    }
    Ok(Migration {
        owners_toml: format!(
            "unowned = \"allow\"\nself_approval = {}\nreapprove_changed_files = {:?}\n",
            settings.allow_self_approval,
            if settings.disable_smart_dismissal {
                "none"
            } else {
                "all"
            }
        ),
        owners_files: build_tree(&folders, &ignored, tracked).render(),
        warnings,
        before,
        second_approval_dropped,
    })
}

fn build_tree(
    folders: &BTreeMap<String, FolderRules>,
    ignored: &[Ignore],
    tracked: &[String],
) -> OwnersTree {
    let mut tree = OwnersTree::default();
    for (folder, rules) in folders {
        if let Some(owners) = &rules.fallback {
            tree.add_folder_owners(folder, owners);
        }
        for (glob, owners) in rules.rules.iter().rev() {
            tree.add(folder, glob.as_str(), owners);
        }
    }
    let anyone = ["*".to_string()];
    for ignore in ignored {
        match ignore {
            Ignore::Glob(glob) => tree.add("", glob.as_str(), &anyone),
            Ignore::Prefix(prefix) => {
                let path = prefix.trim_end_matches('/');
                let inside = format!("{path}/");
                if tracked.iter().any(|file| file.starts_with(&inside)) {
                    tree.add_folder_owners(path, &anyone);
                } else {
                    tree.add("", path, &anyone);
                }
            }
        }
    }
    tree
}

/// An `ignore` entry: a glob for the whole path, or else a plain text prefix, so that `src/foo`
/// also ignores `src/foobar`.
enum Ignore {
    Glob(Glob),
    Prefix(String),
}

impl Ignore {
    fn parse(entry: &str) -> Result<Self> {
        if has_glob_chars(entry) {
            return Ok(Self::Glob(Glob::parse_root(entry)?));
        }
        Ok(Self::Prefix(entry.into()))
    }

    fn matches(&self, file: &str) -> bool {
        match self {
            Self::Glob(glob) => glob.matches(file),
            Self::Prefix(prefix) => !prefix.is_empty() && file.starts_with(prefix),
        }
    }
}

fn read_folders(
    repo_root: &Path,
    tracked: &[String],
    warnings: &mut Vec<String>,
) -> Result<BTreeMap<String, FolderRules>> {
    let folders: BTreeSet<&str> = tracked.iter().flat_map(|file| parents(file)).collect();
    let mut found = BTreeMap::new();
    for folder in folders {
        let path = join(folder, ".codeowners");
        if let Some(content) = read_optional(&repo_root.join(&path))? {
            found.insert(folder.into(), parse(&path, &content, warnings)?);
        }
    }
    Ok(found)
}

fn parse(path: &str, content: &str, warnings: &mut Vec<String>) -> Result<FolderRules> {
    let mut folder = FolderRules::default();
    for (index, line) in content.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let is_second = line.starts_with('&');
        if is_second || line.starts_with('?') {
            warnings.push(format!(
                "{path}:{}: `&` and `?` rules have no equivalent: {line}",
                index + 1
            ));
        }
        let mut tokens = line.trim_start_matches(['&', '?']).split_whitespace();
        let pattern = tokens.next().unwrap_or_default();
        let owners: Vec<&str> = tokens.collect();
        if owners.is_empty() {
            warnings.push(format!("{path}:{}: no owners, skipped: {line}", index + 1));
            continue;
        }
        let mut glob = pattern.trim_start_matches('/').to_string();
        if glob.ends_with('/') {
            glob.push_str("**");
        }
        if is_second {
            let glob = if glob == "*" { "**" } else { &glob };
            folder.second_approval.push(Glob::parse_root(glob)?);
        } else if line.starts_with('?') {
            continue;
        } else if glob == "*" {
            folder.fallback = Some(parse_owners(owners.into_iter()));
        } else {
            let rule = (Glob::parse_root(&glob)?, parse_owners(owners.into_iter()));
            folder.rules.push(rule);
        }
    }
    // Rules without `**`, then without `*`, are tried first. Among equals, the last line wins.
    folder.rules.reverse();
    folder.rules.sort_by_key(|(glob, _)| {
        let text = glob.as_str();
        let crosses_folders = text.contains("**/") || text.contains("/**");
        (crosses_folders, text.contains('*'))
    });
    Ok(folder)
}

/// The closest folder with a matching rule wins. Fallbacks count only if no rule matches anywhere.
fn approvers(file: &str, folders: &BTreeMap<String, FolderRules>) -> Approvers {
    for (rules, relative) in rules_above(file, folders) {
        if let Some((_, owners)) = rules.rules.iter().find(|(glob, _)| glob.matches(relative)) {
            return to_approvers(owners);
        }
    }
    let fallback = rules_above(file, folders).find_map(|(rules, _)| rules.fallback.as_ref());
    fallback.and_then(|owners| to_approvers(owners))
}

fn needs_second_approval(file: &str, folders: &BTreeMap<String, FolderRules>) -> bool {
    rules_above(file, folders).any(|(rules, relative)| {
        let mut globs = rules.second_approval.iter();
        globs.any(|glob| glob.matches(relative))
    })
}

/// The rules in each folder above `file`, closest first, with the file's path from that folder.
fn rules_above<'a>(
    file: &'a str,
    folders: &'a BTreeMap<String, FolderRules>,
) -> impl Iterator<Item = (&'a FolderRules, &'a str)> {
    parents(file).filter_map(move |folder| {
        let relative = file[folder.len()..].trim_start_matches('/');
        Some((folders.get(folder)?, relative))
    })
}

/// The folders above a path, from the closest one to the root (`""`).
fn parents(path: &str) -> impl Iterator<Item = &str> {
    let parent = |path: &str| path.rfind('/').unwrap_or(0);
    successors(Some(&path[..parent(path)]), move |folder| {
        (!folder.is_empty()).then(|| &folder[..parent(folder)])
    })
}
