use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Result};

use crate::core::glob::Glob;
use crate::core::ownership::{FileRead, FileReader};
use crate::migrate::{format_owners_file, normalize_owner_token, ApproverSet, GeneratedMigration};

struct CodeownersRule {
    pattern: String,
    matcher: Glob,
    owners: Vec<String>,
}

pub fn convert_from_codeowners<R: FileReader>(
    reader: &R,
    tracked_files: &[String],
) -> Result<GeneratedMigration> {
    let candidates = [".github/CODEOWNERS", "CODEOWNERS", "docs/CODEOWNERS"];
    let mut found = None;
    for c in candidates {
        match reader.read_file(c) {
            Ok(FileRead::Found(text)) => {
                found = Some((c, text));
                break;
            }
            Ok(FileRead::Missing) => continue,
            Ok(FileRead::NotRegularFile { kind }) => {
                bail!("{c} is a {kind}, expected a regular file");
            }
            Err(err) => bail!("{err}"),
        }
    }

    let Some((source_path, content)) = found else {
        bail!("no CODEOWNERS file found at .github/CODEOWNERS, CODEOWNERS, or docs/CODEOWNERS");
    };

    let mut rules = Vec::new();
    let mut warnings = Vec::new();

    for (idx, raw_line) in content.lines().enumerate() {
        let line_num = idx + 1;
        let line = strip_codeowners_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') || line.starts_with("^[") {
            warnings.push(format!(
                "{source_path}:{line_num}: CODEOWNERS section header {line:?} has no equivalent in OWNERS"
            ));
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(pattern) = parts.next() else {
            continue;
        };
        let owners: Vec<String> = parts.map(normalize_owner_token).collect();
        let matcher = compile_codeowners_pattern(pattern)?;
        rules.push(CodeownersRule {
            pattern: pattern.to_string(),
            matcher,
            owners,
        });
    }

    let mut before = BTreeMap::new();
    for file in tracked_files {
        let mut matched: Option<&CodeownersRule> = None;
        for rule in &rules {
            if rule.matcher.matches(file) {
                matched = Some(rule);
            }
        }
        let approvers = match matched {
            None => ApproverSet::Anyone,
            Some(r) if r.owners.is_empty() => ApproverSet::Anyone,
            Some(r) if r.owners.iter().any(|o| o == "*") => ApproverSet::Anyone,
            Some(r) => {
                ApproverSet::Owners(r.owners.iter().map(|o| o.to_ascii_lowercase()).collect())
            }
        };
        before.insert(file.clone(), approvers);
    }

    // Group rules into per-directory OWNERS files.
    let mut dir_globals: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut dir_per_file: BTreeMap<String, Vec<(String, Vec<String>)>> = BTreeMap::new();

    for rule in &rules {
        let pat = rule.pattern.trim();
        if pat == "*" || pat == "/**" || pat == "**" {
            let entry = dir_globals.entry(String::new()).or_default();
            if rule.owners.is_empty() {
                entry.insert("*".to_string());
            } else {
                for o in &rule.owners {
                    entry.insert(o.clone());
                }
            }
            continue;
        }

        if let Some(dir) = as_directory_rule(pat) {
            let entry = dir_globals.entry(dir).or_default();
            if rule.owners.is_empty() {
                entry.insert("*".to_string());
            } else {
                for o in &rule.owners {
                    entry.insert(o.clone());
                }
            }
            continue;
        }

        let (dir, glob) = split_dir_and_glob(pat);
        dir_per_file
            .entry(dir)
            .or_default()
            .push((glob, rule.owners.clone()));
    }

    let mut all_dirs: BTreeSet<String> = BTreeSet::new();
    all_dirs.extend(dir_globals.keys().cloned());
    all_dirs.extend(dir_per_file.keys().cloned());

    let mut owners_files = BTreeMap::new();
    for dir in all_dirs {
        let path = if dir.is_empty() {
            "OWNERS".to_string()
        } else {
            format!("{dir}/OWNERS")
        };
        let globals = dir_globals.get(&dir).cloned().unwrap_or_default();
        let per_file = dir_per_file.get(&dir).cloned().unwrap_or_default();
        owners_files.insert(path, format_owners_file(&globals, &per_file));
    }

    let config_toml = "identity = \"github\"\nunowned = \"allow\"\nself_approval = false\nrequest_reviews = \"direct\"\n".to_string();

    Ok(GeneratedMigration {
        config_toml,
        owners_files,
        warnings,
        before,
    })
}

fn strip_codeowners_comment(line: &str) -> &str {
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '#' {
            return &line[..idx];
        }
    }
    line
}

fn compile_codeowners_pattern(pattern: &str) -> Result<Glob> {
    let p = pattern.trim();
    if p == "*" {
        return Ok(Glob::parse("**")?);
    }
    let has_interior_slash = p
        .trim_start_matches('/')
        .trim_end_matches('/')
        .contains('/');
    let mut norm = p.trim_start_matches('/').to_string();
    if norm.ends_with('/') {
        norm.push_str("**");
    }
    if p.starts_with('/') || has_interior_slash {
        Ok(Glob::parse(&norm)?)
    } else {
        Ok(Glob::parse_find_owners(&norm)?)
    }
}

fn as_directory_rule(pattern: &str) -> Option<String> {
    let trimmed = pattern.trim_start_matches('/');
    let dir = trimmed
        .strip_suffix("/**")
        .or_else(|| trimmed.strip_suffix('/'))?;
    if dir.is_empty() || dir.contains(['*', '?', '[', '{']) {
        return None;
    }
    Some(dir.to_string())
}

fn split_dir_and_glob(pattern: &str) -> (String, String) {
    let trimmed = pattern.trim_start_matches('/');
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() <= 1 {
        return (String::new(), trimmed.trim_end_matches('/').to_string());
    }
    let mut static_prefix = Vec::new();
    let mut idx = 0;
    while idx + 1 < parts.len() {
        if parts[idx].contains(['*', '?', '[', '{']) {
            break;
        }
        static_prefix.push(parts[idx]);
        idx += 1;
    }
    let dir = static_prefix.join("/");
    let rest = parts[idx..].join("/");
    let glob = if rest.ends_with('/') {
        format!("{rest}**")
    } else {
        rest
    };
    (dir, glob)
}
