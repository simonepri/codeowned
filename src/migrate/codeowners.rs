//! Reads GitHub's `CODEOWNERS`: one file, and the last matching line wins.

use std::path::Path;

use anyhow::{bail, Result};

use super::{matches_any, parse_owners, read_optional, to_approvers, Migration, OwnersTree};
use crate::core::glob::Glob;

/// Where GitHub looks, in order. It uses only the first file it finds.
const LOCATIONS: [&str; 3] = [".github/CODEOWNERS", "CODEOWNERS", "docs/CODEOWNERS"];

struct Rule {
    globs: Vec<Glob>,
    owners: Vec<String>,
}

pub fn convert(repo_root: &Path, tracked: &[String]) -> Result<Migration> {
    let mut warnings = Vec::new();
    let rules = parse(&read_source(repo_root)?, &mut warnings)?;

    let mut tree = OwnersTree::default();
    for rule in &rules {
        // `/src` can name a file or a folder. Keep the meaning that matches something.
        let used = |glob: &&Glob| matches_any(glob, tracked.iter());
        let mut globs: Vec<&Glob> = rule.globs.iter().filter(used).collect();
        if globs.is_empty() {
            globs.extend(rule.globs.first());
        }
        for glob in globs {
            tree.add("", glob.as_str(), &rule.owners);
        }
    }

    let approvers = |file: &String| {
        let last_match = rules
            .iter()
            .rfind(|rule| rule.globs.iter().any(|glob| glob.matches(file)));
        last_match.and_then(|rule| to_approvers(&rule.owners))
    };
    Ok(Migration {
        owners_toml: "unowned = \"allow\"\nself_approval = false\n".into(),
        owners_files: tree.render(),
        warnings,
        before: tracked.iter().map(|f| (f.clone(), approvers(f))).collect(),
        second_approval_dropped: Vec::new(),
    })
}

fn read_source(repo_root: &Path) -> Result<String> {
    for location in LOCATIONS {
        if let Some(content) = read_optional(&repo_root.join(location))? {
            return Ok(content);
        }
    }
    bail!("no CODEOWNERS file found in {}", LOCATIONS.join(", "))
}

fn parse(content: &str, warnings: &mut Vec<String>) -> Result<Vec<Rule>> {
    let mut rules = Vec::new();
    for (index, line) in content.lines().enumerate() {
        let line = strip_comment(line).trim();
        if line.starts_with('[') || line.starts_with("^[") {
            warnings.push(format!(
                "CODEOWNERS:{}: sections have no equivalent: {line}",
                index + 1
            ));
            continue;
        }
        let mut tokens = line.split_whitespace();
        let Some(pattern) = tokens.next() else {
            continue;
        };
        let globs = to_globs(pattern);
        rules.push(Rule {
            globs: globs
                .iter()
                .map(|g| Glob::parse_root(g))
                .collect::<Result<_>>()?,
            owners: parse_owners(tokens),
        });
    }
    Ok(rules)
}

/// Translates a `.gitignore`-style pattern to globs from the repository root.
fn to_globs(pattern: &str) -> Vec<String> {
    let core = pattern.trim_matches('/');
    if matches!(core, "*" | "**" | "") {
        return vec!["**".into()];
    }
    // Without a slash at the start or in the middle, a pattern matches at any depth.
    let anchored = pattern.starts_with('/') || core.contains('/');
    let path = if anchored {
        core.to_string()
    } else {
        format!("**/{core}")
    };
    let contents = format!("{path}/**");
    if pattern.ends_with('/') {
        return vec![contents];
    }
    // `docs/*` means direct children only. Any other name also covers a folder's contents.
    if matches!(core.rsplit('/').next(), Some("*" | "**")) {
        return vec![path];
    }
    vec![path, contents]
}

fn strip_comment(line: &str) -> &str {
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if ch == '#' && !escaped {
            return &line[..index];
        }
        escaped = ch == '\\' && !escaped;
    }
    line
}
