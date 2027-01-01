use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::Result;
use serde::Deserialize;

use crate::core::config::{Config, UnownedPolicy};
use crate::core::files::OwnershipFiles;
use crate::core::glob::Glob;
use crate::core::ownership::OwnershipResolver;

pub struct GeneratedMigration {
    pub config_toml: String,
    pub owners_files: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    pub before: BTreeMap<String, Option<BTreeSet<String>>>,
}

type DirRules = (BTreeSet<String>, Vec<(String, Vec<String>)>);
type CopDir = (Option<Vec<String>>, Vec<(String, Glob, Vec<String>)>);

#[derive(Default, Deserialize)]
struct CopConfig {
    #[serde(default)]
    ignore: Vec<String>,
    #[serde(default)]
    allow_self_approval: bool,
    #[serde(default)]
    unskippable_reviewers: Vec<String>,
}

pub fn write_generated_files(repo_root: &Path, m: &GeneratedMigration, force: bool) -> Result<()> {
    let mut paths = vec!["owners.toml"];
    paths.extend(m.owners_files.keys().map(String::as_str));
    if !force {
        for rel in paths {
            let p = repo_root.join(rel);
            if p.exists() {
                anyhow::bail!("{} already exists (pass --force to overwrite)", p.display());
            }
        }
    }
    fs::write(repo_root.join("owners.toml"), &m.config_toml)?;
    for (rel, content) in &m.owners_files {
        let full = repo_root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(full, content)?;
    }
    Ok(())
}

pub fn compare_approvers(
    tracked: &[String],
    m: &GeneratedMigration,
) -> Result<(usize, Vec<String>, Vec<String>)> {
    let cfg = Config::parse(&m.config_toml)?;
    let mut files = OwnershipFiles::default();
    files.insert_regular("owners.toml", m.config_toml.clone());
    for (p, c) in &m.owners_files {
        files.insert_regular(p.clone(), c.clone());
    }
    let mut resolver = OwnershipResolver::new(&files, &cfg);
    let (mut same, mut more, mut fewer) = (0, Vec::new(), Vec::new());

    for file in tracked {
        let before = m
            .before
            .get(file)
            .cloned()
            .unwrap_or_else(|| Some(BTreeSet::new()));
        let fo = resolver.resolve(file)?;
        let after =
            if fo.has_wildcard() || (!fo.is_covered() && cfg.unowned == UnownedPolicy::Allow) {
                None
            } else {
                Some(fo.grants.iter().map(|g| g.owner.to_string()).collect())
            };
        if before == after {
            same += 1;
            continue;
        }
        let line = format!("{file}: {} -> {}", fmt_set(&before), fmt_set(&after));
        match (&before, &after) {
            (Some(b), Some(a)) if !b.is_subset(a) => fewer.push(line),
            (None, Some(_)) => fewer.push(line),
            _ => more.push(line),
        }
    }
    Ok((same, more, fewer))
}

pub fn convert_from_codeowners(repo_root: &Path, tracked: &[String]) -> Result<GeneratedMigration> {
    let (src, content) = [".github/CODEOWNERS", "CODEOWNERS", "docs/CODEOWNERS"]
        .into_iter()
        .find_map(|c| fs::read_to_string(repo_root.join(c)).ok().map(|s| (c, s)))
        .ok_or_else(|| anyhow::anyhow!("no CODEOWNERS file found"))?;

    let (mut rules, mut warnings) = (Vec::new(), Vec::new());
    for (idx, raw) in content.lines().enumerate() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') || line.starts_with("^[") {
            warnings.push(format!(
                "{src}:{}: CODEOWNERS section header {line:?} has no equivalent in OWNERS",
                idx + 1
            ));
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(pat) = parts.next() else { continue };
        let owners: Vec<_> = parts.map(norm_owner).collect();
        rules.push((pat.to_string(), codeowners_matchers(pat)?, owners));
    }

    let mut before = BTreeMap::new();
    for f in tracked {
        let hit = rules
            .iter()
            .rfind(|(_, ms, _)| ms.iter().any(|m| m.matches(f)));
        let set = match hit {
            Some((_, _, o)) if !o.is_empty() && !o.iter().any(|x| x == "*") => {
                Some(o.iter().cloned().collect())
            }
            _ => None,
        };
        before.insert(f.clone(), set);
    }

    let mut tree: BTreeMap<String, DirRules> = BTreeMap::new();
    for (pat, _, owners) in &rules {
        let pat = pat.trim();
        let dir = if matches!(pat, "*" | "/**" | "**") {
            Some(String::new())
        } else {
            anchored_dir(pat)
        };
        if let Some(d) = dir {
            let entry = &mut tree.entry(d).or_default().0;
            if owners.is_empty() {
                entry.insert("*".into());
            } else {
                entry.extend(owners.iter().cloned());
            }
        } else {
            let (d, glob) = split_dir_and_glob(pat);
            tree.entry(d).or_default().1.push((glob, owners.clone()));
        }
    }

    let config_toml = "identity = \"github\"\nunowned = \"allow\"\nself_approval = false\nrequest_reviews = \"direct\"\n".into();
    Ok(GeneratedMigration {
        config_toml,
        owners_files: render_tree(tree),
        warnings,
        before,
    })
}

pub fn convert_from_codeowners_plus(
    repo_root: &Path,
    tracked: &[String],
) -> Result<GeneratedMigration> {
    let mut warnings = Vec::new();
    let raw_cfg = fs::read_to_string(repo_root.join("codeowners.toml")).ok();
    let cfg: CopConfig = raw_cfg
        .map(|s| toml::from_str(&s))
        .transpose()?
        .unwrap_or_default();
    if !cfg.unskippable_reviewers.is_empty() {
        let list = cfg.unskippable_reviewers.join(", ");
        warnings.push(format!(
            "codeowners.toml: unskippable_reviewers ({list}) has no equivalent"
        ));
    }

    let mut dirs = BTreeSet::from([String::new()]);
    for f in tracked {
        let mut cur = f.rsplit_once('/').map_or("", |(d, _)| d);
        while !cur.is_empty() {
            dirs.insert(cur.into());
            cur = cur.rsplit_once('/').map_or("", |(p, _)| p);
        }
    }

    let mut cop_dirs: BTreeMap<String, CopDir> = BTreeMap::new();
    for dir in dirs {
        let rel = if dir.is_empty() {
            ".codeowners".into()
        } else {
            format!("{dir}/.codeowners")
        };
        let Ok(content) = fs::read_to_string(repo_root.join(&rel)) else {
            continue;
        };
        let (mut fb, mut tests) = (None, Vec::new());
        for (idx, raw) in content.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with(['&', '?']) {
                warnings.push(format!(
                    "{rel}:{}: rule {line:?} uses `&` or `?`, which has no equivalent in OWNERS",
                    idx + 1
                ));
                continue;
            }
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 2 {
                warnings.push(format!(
                    "{rel}:{}: invalid .codeowners line {line:?}",
                    idx + 1
                ));
                continue;
            }
            let mut pat = parts[0].trim_start_matches('/').to_string();
            if pat.ends_with('/') {
                pat.push_str("**");
            }
            let owners: Vec<_> = parts[1..].iter().map(|s| norm_owner(s)).collect();
            if pat == "*" {
                fb = Some(owners);
            } else {
                tests.push((pat.clone(), Glob::parse_root(&pat)?, owners));
            }
        }
        tests.reverse();
        tests.sort_by_key(|(pat, _, _)| {
            (
                pat.contains("**/") || pat.contains("/**"),
                pat.contains('*'),
            )
        });
        cop_dirs.insert(dir, (fb, tests));
    }

    let mut before = BTreeMap::new();
    for f in tracked {
        let ignored = cfg.ignore.iter().any(|ig| {
            let c = ig.trim_matches('/');
            !c.is_empty() && (f == c || f.starts_with(&format!("{c}/")))
        });
        before.insert(
            f.clone(),
            if ignored {
                None
            } else {
                eval_cop_file(f, &cop_dirs)
            },
        );
    }

    let mut tree: BTreeMap<String, DirRules> = BTreeMap::new();
    for (dir, (fb, tests)) in &cop_dirs {
        let g: BTreeSet<_> = fb.iter().flatten().cloned().collect();
        let pf: Vec<_> = tests
            .iter()
            .rev()
            .map(|(p, _, o)| (p.clone(), o.clone()))
            .collect();
        if !g.is_empty() || !pf.is_empty() {
            tree.insert(dir.clone(), (g, pf));
        }
    }
    for ig in &cfg.ignore {
        let c = ig.trim_matches('/');
        if !c.is_empty() {
            let pf = &mut tree.entry(String::new()).or_default().1;
            pf.push((format!("{c}/**"), Vec::new()));
            pf.push((c.into(), Vec::new()));
        }
    }

    let sa = cfg.allow_self_approval;
    let config_toml = format!("identity = \"github\"\nunowned = \"allow\"\nself_approval = {sa}\nrequest_reviews = \"direct\"\n");
    Ok(GeneratedMigration {
        config_toml,
        owners_files: render_tree(tree),
        warnings,
        before,
    })
}

fn eval_cop_file(file: &str, cop_dirs: &BTreeMap<String, CopDir>) -> Option<BTreeSet<String>> {
    let mut dirs = Vec::new();
    let mut cur = file.rsplit_once('/').map_or("", |(d, _)| d);
    loop {
        dirs.push(cur);
        if cur.is_empty() {
            break;
        }
        cur = cur.rsplit_once('/').map_or("", |(p, _)| p);
    }
    let mut rel_path = String::new();
    for (idx, dir) in dirs.iter().enumerate() {
        rel_path = if idx == 0 {
            file.rsplit_once('/').map_or(file, |(_, f)| f).into()
        } else {
            let child = dirs[idx - 1]
                .rsplit_once('/')
                .map_or(dirs[idx - 1], |(_, n)| n);
            format!("{child}/{rel_path}")
        };
        if let Some((_, tests)) = cop_dirs.get(*dir) {
            for (_, m, owners) in tests {
                if m.matches(&rel_path) {
                    return to_set(owners);
                }
            }
        }
    }
    for dir in &dirs {
        if let Some(fb) = cop_dirs.get(*dir).and_then(|(fb, _)| fb.as_ref()) {
            return to_set(fb);
        }
    }
    Some(BTreeSet::new())
}

fn render_tree(tree: BTreeMap<String, DirRules>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (dir, (globals, per_file)) in tree {
        let path = if dir.is_empty() {
            "OWNERS".into()
        } else {
            format!("{dir}/OWNERS")
        };
        let mut text = String::new();
        for o in globals {
            text.push_str(&format!("{o}\n"));
        }
        for (glob, owners) in per_file {
            let rhs = if owners.is_empty() {
                "*".into()
            } else {
                owners.join(",")
            };
            text.push_str(&format!("per-file {glob}={rhs}\n"));
        }
        out.insert(path, text);
    }
    out
}

fn to_set(owners: &[String]) -> Option<BTreeSet<String>> {
    (!owners.iter().any(|o| o == "*")).then(|| owners.iter().cloned().collect())
}

fn fmt_set(s: &Option<BTreeSet<String>>) -> String {
    match s {
        None => "*".into(),
        Some(o) if o.is_empty() => "(none)".into(),
        Some(o) => o.iter().cloned().collect::<Vec<_>>().join(", "),
    }
}

fn norm_owner(raw: &str) -> String {
    let s = raw.trim().to_ascii_lowercase();
    if s == "*" || s.starts_with('@') || s.contains('@') {
        s
    } else {
        format!("@{s}")
    }
}

fn strip_comment(line: &str) -> &str {
    let mut esc = false;
    for (idx, ch) in line.char_indices() {
        if esc {
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else if ch == '#' {
            return &line[..idx];
        }
    }
    line
}

fn codeowners_matchers(pattern: &str) -> Result<Vec<Glob>> {
    let p = pattern.trim();
    if p == "*" {
        return Ok(vec![Glob::parse_root("**")?]);
    }
    let (lead, trail) = (p.starts_with('/'), p.ends_with('/'));
    let core = p.trim_matches('/');
    let parse = if lead || core.contains('/') {
        Glob::parse_root
    } else {
        Glob::parse_find_owners
    };
    if trail {
        return Ok(vec![parse(&format!("{core}/**"))?]);
    }
    if !core.contains(['*', '?', '[', '{']) {
        return Ok(vec![parse(core)?, parse(&format!("{core}/**"))?]);
    }
    Ok(vec![parse(core)?])
}

fn anchored_dir(pat: &str) -> Option<String> {
    let lead = pat.starts_with('/');
    let t = pat.trim_start_matches('/');
    let dir = t
        .strip_suffix("/**")
        .or_else(|| t.strip_suffix('/'))
        .unwrap_or(if lead { t } else { "" });
    let ok =
        (lead || dir.contains('/')) && !dir.is_empty() && !dir.contains(['*', '?', '[', '{', '.']);
    ok.then(|| dir.into())
}

fn split_dir_and_glob(pat: &str) -> (String, String) {
    let (lead, t) = (pat.starts_with('/'), pat.trim_start_matches('/'));
    if !lead && !t.trim_end_matches('/').contains('/') {
        return (
            String::new(),
            if t.ends_with('/') {
                format!("{t}**")
            } else {
                t.into()
            },
        );
    }
    let parts: Vec<&str> = t.split('/').collect();
    let idx = parts[..parts.len().saturating_sub(1)]
        .iter()
        .take_while(|p| !p.contains(['*', '?', '[', '{']))
        .count();
    let rest = parts[idx..].join("/");
    let glob = if rest.is_empty() {
        "**".into()
    } else if rest.ends_with('/') {
        format!("{rest}**")
    } else {
        rest
    };
    (parts[..idx].join("/"), glob)
}
