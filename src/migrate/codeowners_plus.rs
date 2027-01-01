use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Result};
use serde::Deserialize;

use crate::core::glob::Glob;
use crate::core::ownership::{FileRead, FileReader};
use crate::migrate::{format_owners_file, normalize_owner_token, ApproverSet, GeneratedMigration};

#[derive(Default, Deserialize)]
struct CopConfig {
    #[serde(default)]
    ignore: Vec<String>,
    #[serde(default)]
    allow_self_approval: bool,
    #[serde(default)]
    unskippable_reviewers: Vec<String>,
}

struct CopRule {
    pattern: String,
    matcher: Glob,
    owners: Vec<String>,
}

struct CopDir {
    fallback: Option<Vec<String>>,
    owner_tests: Vec<CopRule>,
}

pub fn convert_from_codeowners_plus<R: FileReader>(
    reader: &R,
    tracked_files: &[String],
) -> Result<GeneratedMigration> {
    let mut warnings = Vec::new();

    let cop_cfg: CopConfig = match reader.read_file("codeowners.toml") {
        Ok(FileRead::Found(text)) => toml::from_str(&text)?,
        Ok(FileRead::Missing) => CopConfig::default(),
        Ok(FileRead::NotRegularFile { kind }) => {
            bail!("codeowners.toml is a {kind}, expected a regular file");
        }
        Err(err) => bail!("{err}"),
    };

    if !cop_cfg.unskippable_reviewers.is_empty() {
        warnings.push(format!(
            "codeowners.toml: unskippable_reviewers ({}) has no direct equivalent in codeowned",
            cop_cfg.unskippable_reviewers.join(", ")
        ));
    }

    // Collect every directory that appears in tracked files and check for `.codeowners`.
    let mut dirs_to_check = BTreeSet::new();
    dirs_to_check.insert(String::new());
    for f in tracked_files {
        let mut cur = match f.rsplit_once('/') {
            Some((d, _)) => d,
            None => "",
        };
        while !cur.is_empty() {
            dirs_to_check.insert(cur.to_string());
            cur = match cur.rsplit_once('/') {
                Some((p, _)) => p,
                None => "",
            };
        }
    }

    let mut cop_dirs: BTreeMap<String, CopDir> = BTreeMap::new();
    for dir in dirs_to_check {
        let path = if dir.is_empty() {
            ".codeowners".to_string()
        } else {
            format!("{dir}/.codeowners")
        };
        let content = match reader.read_file(&path) {
            Ok(FileRead::Found(text)) => text,
            Ok(FileRead::Missing) => continue,
            Ok(FileRead::NotRegularFile { kind }) => {
                bail!("{path} is a {kind}, expected a regular file");
            }
            Err(err) => bail!("{err}"),
        };

        let mut fallback = None;
        let mut owner_tests = Vec::new();
        for (idx, raw_line) in content.lines().enumerate() {
            let line_num = idx + 1;
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if trimmed.starts_with('&') || trimmed.starts_with('?') {
                warnings.push(format!(
                    "{path}:{line_num}: rule {:?} uses `&` or `?`, which has no equivalent in OWNERS",
                    trimmed
                ));
                continue;
            }
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.len() < 2 {
                warnings.push(format!(
                    "{path}:{line_num}: invalid .codeowners line {trimmed:?}"
                ));
                continue;
            }
            let mut pattern = parts[0].trim_start_matches('/').to_string();
            if pattern.ends_with('/') {
                pattern.push_str("**");
            }
            let owners: Vec<String> = parts[1..]
                .iter()
                .map(|s| normalize_owner_token(s))
                .collect();
            if pattern == "*" {
                fallback = Some(owners);
            } else {
                let matcher = Glob::parse(&pattern)?;
                owner_tests.push(CopRule {
                    pattern,
                    matcher,
                    owners,
                });
            }
        }
        // In Codeowners Plus, later lines take precedence over earlier lines.
        owner_tests.reverse();
        cop_dirs.insert(
            dir,
            CopDir {
                fallback,
                owner_tests,
            },
        );
    }

    // Evaluate Codeowners Plus rules on every tracked file for comparison.
    let mut before = BTreeMap::new();
    for file in tracked_files {
        if is_cop_ignored(file, &cop_cfg.ignore) {
            before.insert(file.clone(), ApproverSet::Anyone);
            continue;
        }
        let approvers = eval_cop_file(file, &cop_dirs);
        before.insert(file.clone(), approvers);
    }

    // Convert into OWNERS files.
    let mut owners_files = BTreeMap::new();
    let mut root_globals = BTreeSet::new();
    let mut root_per_file: Vec<(String, Vec<String>)> = Vec::new();

    for (dir, cop_dir) in &cop_dirs {
        let mut globals = BTreeSet::new();
        if let Some(fb) = &cop_dir.fallback {
            for o in fb {
                globals.insert(o.clone());
            }
        }
        let mut per_file = Vec::new();
        for rule in cop_dir.owner_tests.iter().rev() {
            per_file.push((rule.pattern.clone(), rule.owners.clone()));
        }

        if dir.is_empty() {
            root_globals = globals;
            root_per_file = per_file;
        } else {
            owners_files.insert(
                format!("{dir}/OWNERS"),
                format_owners_file(&globals, &per_file),
            );
        }
    }

    for ig in &cop_cfg.ignore {
        let clean = ig.trim_start_matches('/').trim_end_matches('/');
        if !clean.is_empty() {
            root_per_file.push((format!("{clean}/**"), Vec::new()));
            root_per_file.push((clean.to_string(), Vec::new()));
        }
    }

    if !root_globals.is_empty() || !root_per_file.is_empty() {
        owners_files.insert(
            "OWNERS".to_string(),
            format_owners_file(&root_globals, &root_per_file),
        );
    }

    let config_toml = format!(
        "identity = \"github\"\nunowned = \"deny\"\nself_approval = {}\nrequest_reviews = \"direct\"\n",
        cop_cfg.allow_self_approval
    );

    Ok(GeneratedMigration {
        config_toml,
        owners_files,
        warnings,
        before,
    })
}

fn is_cop_ignored(path: &str, ignore: &[String]) -> bool {
    ignore.iter().any(|ig| {
        let clean = ig.trim_start_matches('/').trim_end_matches('/');
        !clean.is_empty() && (path == clean || path.starts_with(&format!("{clean}/")))
    })
}

fn eval_cop_file(file: &str, cop_dirs: &BTreeMap<String, CopDir>) -> ApproverSet {
    let mut dirs_from_leaf = Vec::new();
    let mut cur = match file.rsplit_once('/') {
        Some((d, _)) => d,
        None => "",
    };
    loop {
        dirs_from_leaf.push(cur);
        if cur.is_empty() {
            break;
        }
        cur = match cur.rsplit_once('/') {
            Some((p, _)) => p,
            None => "",
        };
    }

    for dir in &dirs_from_leaf {
        if let Some(cop_dir) = cop_dirs.get(*dir) {
            let rel = if dir.is_empty() {
                file
            } else {
                file.strip_prefix(&format!("{dir}/")).unwrap_or(file)
            };
            for rule in &cop_dir.owner_tests {
                if rule.matcher.matches(rel) {
                    if rule.owners.iter().any(|o| o == "*") {
                        return ApproverSet::Anyone;
                    }
                    return ApproverSet::Owners(
                        rule.owners.iter().map(|o| o.to_ascii_lowercase()).collect(),
                    );
                }
            }
        }
    }

    for dir in &dirs_from_leaf {
        if let Some(cop_dir) = cop_dirs.get(*dir) {
            if let Some(fb) = &cop_dir.fallback {
                if fb.iter().any(|o| o == "*") {
                    return ApproverSet::Anyone;
                }
                return ApproverSet::Owners(fb.iter().map(|o| o.to_ascii_lowercase()).collect());
            }
        }
    }

    ApproverSet::Owners(BTreeSet::new())
}
