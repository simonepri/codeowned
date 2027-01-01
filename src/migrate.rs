use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{bail, Result};
use serde::Deserialize;

use crate::core::config::{Config, UnownedPolicy};
use crate::core::files::OwnershipFiles;
use crate::core::glob::Glob;
use crate::core::ownership::OwnershipResolver;

/// Files, warnings, and pre-migration approver map produced by `init --from`.
pub struct GeneratedMigration {
    pub config_toml: String,
    pub owners_files: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    pub before: BTreeMap<String, Option<BTreeSet<String>>>,
    pub second_approval_dropped: Vec<String>,
}

/// Grouped approver differences between an old tool and generated `OWNERS` rules.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComparisonReport {
    pub same_count: usize,
    pub more_approvers: BTreeMap<(String, String), Vec<String>>,
    pub fewer_approvers: BTreeMap<(String, String), Vec<String>>,
    pub second_approval_dropped: Vec<String>,
}

#[derive(Default)]
struct DirRules {
    globals: BTreeSet<String>,
    per_file: Vec<(String, Vec<String>)>,
}

#[derive(Default)]
struct CopDirRules {
    fallback: Option<Vec<String>>,
    owner_tests: Vec<(String, Glob, Vec<String>)>,
    additional_tests: Vec<(String, Glob)>,
}

#[derive(Default, Deserialize)]
struct CopConfig {
    #[serde(default)]
    ignore: Vec<String>,
    #[serde(default)]
    allow_self_approval: bool,
    #[serde(default)]
    unskippable_reviewers: Vec<String>,
}

enum CodeownersMatcher {
    MatchAll,
    AnchoredPrefix(String),
    AnchoredExactOrPrefix(String),
    Glob(Glob),
}

impl CodeownersMatcher {
    fn matches(&self, path: &str) -> bool {
        match self {
            Self::MatchAll => true,
            Self::AnchoredPrefix(prefix) => path.starts_with(prefix),
            Self::AnchoredExactOrPrefix(prefix) => {
                path == prefix
                    || (path.len() > prefix.len()
                        && path.starts_with(prefix)
                        && path.as_bytes()[prefix.len()] == b'/')
            }
            Self::Glob(glob) => glob.matches(path),
        }
    }
}

enum IgnoreMatcher {
    RawPrefix(String),
    RootGlob(Glob),
}

impl IgnoreMatcher {
    fn matches(&self, path: &str) -> bool {
        match self {
            Self::RawPrefix(prefix) => !prefix.is_empty() && path.starts_with(prefix),
            Self::RootGlob(glob) => glob.matches(path),
        }
    }
}

enum RulePlacement {
    Global { dir: String },
    PerFile { dir: String, glob: String },
}

/// Writes generated `owners.toml` and `OWNERS` files to `repo_root`.
pub fn write_generated_files(
    repo_root: &Path,
    migration: &GeneratedMigration,
    force: bool,
) -> Result<()> {
    let mut paths = vec!["owners.toml"];
    paths.extend(migration.owners_files.keys().map(String::as_str));
    if !force {
        for rel in paths {
            let full = repo_root.join(rel);
            if full.exists() {
                bail!(
                    "{} already exists (pass --force to overwrite)",
                    full.display()
                );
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
    Ok(())
}

/// Compares pre-migration approvers against generated `OWNERS` resolution for every tracked file.
pub fn compare_approvers(
    tracked: &[String],
    migration: &GeneratedMigration,
) -> Result<ComparisonReport> {
    let config = Config::parse(&migration.config_toml)?;
    let mut files = OwnershipFiles::default();
    files.insert_regular("owners.toml", migration.config_toml.clone());
    for (path, content) in &migration.owners_files {
        files.insert_regular(path.clone(), content.clone());
    }

    let mut resolver = OwnershipResolver::new(&files, &config);
    let mut report = ComparisonReport {
        second_approval_dropped: migration.second_approval_dropped.clone(),
        ..ComparisonReport::default()
    };

    for file in tracked {
        let before = migration
            .before
            .get(file)
            .cloned()
            .unwrap_or(Some(BTreeSet::new()));
        let resolved = resolver.resolve(file)?;
        let after = if resolved.has_wildcard()
            || (!resolved.is_covered() && config.unowned == UnownedPolicy::Allow)
        {
            None
        } else {
            Some(
                resolved
                    .grants
                    .iter()
                    .map(|grant| grant.owner.to_string())
                    .collect(),
            )
        };
        if before == after {
            report.same_count += 1;
            continue;
        }
        let delta = (format_owner_set(&before), format_owner_set(&after));
        let fewer = match (&before, &after) {
            (Some(prev), Some(next)) => !prev.is_subset(next),
            (None, Some(_)) => true,
            _ => false,
        };
        if fewer {
            report
                .fewer_approvers
                .entry(delta)
                .or_default()
                .push(file.clone());
        } else {
            report
                .more_approvers
                .entry(delta)
                .or_default()
                .push(file.clone());
        }
    }
    Ok(report)
}

/// Renders a grouped migration comparison report.
pub fn format_comparison_report(report: &ComparisonReport) -> String {
    let mut out = format!("{} files: same approvers\n", report.same_count);
    append_delta_section(&mut out, "more people can approve", &report.more_approvers);
    append_delta_section(
        &mut out,
        "fewer people can approve",
        &report.fewer_approvers,
    );
    if !report.second_approval_dropped.is_empty() {
        out.push_str(&format!(
            "{} files: a second required approval is dropped:\n",
            report.second_approval_dropped.len()
        ));
        for file in &report.second_approval_dropped {
            out.push_str(&format!("  {file}\n"));
        }
    }
    out
}

fn append_delta_section(
    out: &mut String,
    label: &str,
    groups: &BTreeMap<(String, String), Vec<String>>,
) {
    if groups.is_empty() {
        return;
    }
    let total: usize = groups.values().map(Vec::len).sum();
    out.push_str(&format!("{total} files: {label}:\n"));
    for ((before, after), files) in groups {
        out.push_str(&format!("  {} files: {before} -> {after}\n", files.len()));
        for file in files {
            out.push_str(&format!("    {file}\n"));
        }
    }
}

/// Converts a repository's `CODEOWNERS` file into `owners.toml` and `OWNERS` files.
pub fn convert_from_codeowners(repo_root: &Path, tracked: &[String]) -> Result<GeneratedMigration> {
    let (source_rel, content) = find_codeowners(repo_root)?;
    let (rules, warnings) = parse_codeowners(source_rel, &content)?;
    let before = compute_codeowners_before(tracked, &rules);

    let mut tree: BTreeMap<String, DirRules> = BTreeMap::new();
    for (pattern, _, owners) in &rules {
        let trimmed = pattern.trim();
        let anchored = trimmed.starts_with('/') || trimmed.trim_matches('/').contains('/');
        let placement = place_rule("", trimmed, anchored, false, tracked);
        insert_placement(&mut tree, placement, owners);
    }

    let config_toml =
        "unowned = \"allow\"\nself_approval = false\nrequest_reviews = \"direct\"\n".into();
    Ok(GeneratedMigration {
        config_toml,
        owners_files: render_tree(tree),
        warnings,
        before,
        second_approval_dropped: Vec::new(),
    })
}

fn find_codeowners(repo_root: &Path) -> Result<(&'static str, String)> {
    for candidate in [".github/CODEOWNERS", "CODEOWNERS", "docs/CODEOWNERS"] {
        if let Some(content) = read_optional_file(&repo_root.join(candidate))? {
            return Ok((candidate, content));
        }
    }
    bail!("no CODEOWNERS file found")
}

#[allow(clippy::type_complexity)]
fn parse_codeowners(
    source_rel: &str,
    content: &str,
) -> Result<(
    Vec<(String, Vec<CodeownersMatcher>, Vec<String>)>,
    Vec<String>,
)> {
    let (mut rules, mut warnings) = (Vec::new(), Vec::new());
    for (idx, raw) in content.lines().enumerate() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') || line.starts_with("^[") {
            warnings.push(format!(
                "{source_rel}:{}: CODEOWNERS section header {line:?} has no equivalent in OWNERS",
                idx + 1
            ));
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(pattern) = parts.next() else {
            continue;
        };
        let owners: Vec<_> = parts.map(normalize_owner).collect();
        rules.push((pattern.to_string(), codeowners_matchers(pattern)?, owners));
    }
    Ok((rules, warnings))
}

fn compute_codeowners_before(
    tracked: &[String],
    rules: &[(String, Vec<CodeownersMatcher>, Vec<String>)],
) -> BTreeMap<String, Option<BTreeSet<String>>> {
    let mut before = BTreeMap::new();
    for file in tracked {
        let hit = rules
            .iter()
            .rfind(|(_, matchers, _)| matchers.iter().any(|matcher| matcher.matches(file)));
        let set = match hit {
            Some((_, _, owners)) if !owners.is_empty() && !owners.iter().any(|o| o == "*") => {
                Some(owners.iter().cloned().collect())
            }
            _ => None,
        };
        before.insert(file.clone(), set);
    }
    before
}

/// Converts Codeowners Plus (`codeowners.toml` + `.codeowners`) into `owners.toml` and `OWNERS`.
pub fn convert_from_codeowners_plus(
    repo_root: &Path,
    tracked: &[String],
) -> Result<GeneratedMigration> {
    let mut warnings = Vec::new();
    let cfg = load_cop_config(repo_root, &mut warnings)?;
    let ignore_matchers = compile_ignore_matchers(&cfg.ignore)?;
    let cop_dirs = load_cop_dirs(repo_root, tracked, &mut warnings)?;

    let mut before = BTreeMap::new();
    let mut second_approval_dropped = Vec::new();
    for file in tracked {
        let ignored = ignore_matchers.iter().any(|matcher| matcher.matches(file));
        if ignored {
            before.insert(file.clone(), None);
            continue;
        }
        let (owners, has_additional) = eval_cop_file(file, &cop_dirs);
        before.insert(file.clone(), owners);
        if has_additional {
            second_approval_dropped.push(file.clone());
        }
    }

    let mut tree = build_cop_owners_tree(&cop_dirs, tracked);
    apply_cop_ignores(&mut tree, &cfg.ignore, tracked);

    let self_approval = cfg.allow_self_approval;
    let config_toml = format!(
        "unowned = \"allow\"\nself_approval = {self_approval}\nrequest_reviews = \"direct\"\n"
    );
    Ok(GeneratedMigration {
        config_toml,
        owners_files: render_tree(tree),
        warnings,
        before,
        second_approval_dropped,
    })
}

fn load_cop_config(repo_root: &Path, warnings: &mut Vec<String>) -> Result<CopConfig> {
    let raw_cfg = read_optional_file(&repo_root.join("codeowners.toml"))?;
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
    Ok(cfg)
}

fn compile_ignore_matchers(ignores: &[String]) -> Result<Vec<IgnoreMatcher>> {
    let mut matchers = Vec::with_capacity(ignores.len());
    for raw in ignores {
        let pat = raw.trim_start_matches('/');
        if pat.is_empty() {
            continue;
        }
        if contains_glob_meta(pat) {
            let normalized = if pat.ends_with('/') {
                format!("{pat}**")
            } else {
                pat.to_string()
            };
            matchers.push(IgnoreMatcher::RootGlob(Glob::parse_root(&normalized)?));
        } else {
            // Codeowners Plus matches non-glob `ignore` entries via raw prefix (`git/diff.go`).
            matchers.push(IgnoreMatcher::RawPrefix(pat.to_string()));
        }
    }
    Ok(matchers)
}

fn load_cop_dirs(
    repo_root: &Path,
    tracked: &[String],
    warnings: &mut Vec<String>,
) -> Result<BTreeMap<String, CopDirRules>> {
    let mut dirs = BTreeSet::from([String::new()]);
    for file in tracked {
        let mut current = file.rsplit_once('/').map_or("", |(dir, _)| dir);
        while !current.is_empty() {
            dirs.insert(current.into());
            current = current.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }

    let mut cop_dirs = BTreeMap::new();
    for dir in dirs {
        let rel = if dir.is_empty() {
            ".codeowners".into()
        } else {
            format!("{dir}/.codeowners")
        };
        let Some(content) = read_optional_file(&repo_root.join(&rel))? else {
            continue;
        };
        let rules = parse_cop_file(&rel, &content, warnings)?;
        cop_dirs.insert(dir, rules);
    }
    Ok(cop_dirs)
}

fn parse_cop_file(rel: &str, content: &str, warnings: &mut Vec<String>) -> Result<CopDirRules> {
    let mut rules = CopDirRules::default();
    for (idx, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('?') {
            warnings.push(format!(
                "{rel}:{}: rule {line:?} uses `?`, which has no equivalent in OWNERS",
                idx + 1
            ));
            continue;
        }
        if let Some(after_amp) = line.strip_prefix('&') {
            warnings.push(format!(
                "{rel}:{}: rule {line:?} uses `&`, which has no equivalent in OWNERS",
                idx + 1
            ));
            let parts: Vec<&str> = after_amp.split_whitespace().collect();
            if parts.len() < 2 {
                warnings.push(format!(
                    "{rel}:{}: invalid .codeowners line {line:?}",
                    idx + 1
                ));
                continue;
            }
            let pat = normalize_cop_pattern(parts[0], true);
            rules
                .additional_tests
                .push((pat.clone(), Glob::parse_root(&pat)?));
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
        let raw_pat = parts[0].trim_start_matches('/');
        let owners: Vec<_> = parts[1..].iter().map(|s| normalize_owner(s)).collect();
        if raw_pat == "*" {
            rules.fallback = Some(owners);
        } else {
            let pat = normalize_cop_pattern(parts[0], false);
            rules
                .owner_tests
                .push((pat.clone(), Glob::parse_root(&pat)?, owners));
        }
    }
    sort_cop_tests(&mut rules.owner_tests);
    sort_cop_additional(&mut rules.additional_tests);
    Ok(rules)
}

fn normalize_cop_pattern(raw: &str, star_to_any: bool) -> String {
    let mut pat = raw.trim_start_matches('/').to_string();
    if pat.ends_with('/') {
        pat.push_str("**");
    } else if star_to_any && pat == "*" {
        pat = "**/*".into();
    }
    pat
}

fn sort_cop_tests(tests: &mut [(String, Glob, Vec<String>)]) {
    tests.reverse();
    tests.sort_by_key(|(pat, _, _)| {
        (
            pat.contains("**/") || pat.contains("/**"),
            pat.contains('*'),
        )
    });
}

fn sort_cop_additional(tests: &mut [(String, Glob)]) {
    tests.reverse();
    tests.sort_by_key(|(pat, _)| {
        (
            pat.contains("**/") || pat.contains("/**"),
            pat.contains('*'),
        )
    });
}

fn eval_cop_file(
    file: &str,
    cop_dirs: &BTreeMap<String, CopDirRules>,
) -> (Option<BTreeSet<String>>, bool) {
    let mut dirs = Vec::new();
    let mut current = file.rsplit_once('/').map_or("", |(dir, _)| dir);
    loop {
        dirs.push(current);
        if current.is_empty() {
            break;
        }
        current = current.rsplit_once('/').map_or("", |(parent, _)| parent);
    }

    let has_additional = eval_cop_additional(file, &dirs, cop_dirs);
    let mut rel_path = String::new();
    for (idx, dir) in dirs.iter().enumerate() {
        rel_path = next_rel_path(file, &dirs, idx, &rel_path);
        if let Some(dir_rules) = cop_dirs.get(*dir) {
            for (_, matcher, owners) in &dir_rules.owner_tests {
                if matcher.matches(&rel_path) {
                    return (owners_to_set(owners), has_additional);
                }
            }
        }
    }
    for dir in &dirs {
        if let Some(fallback) = cop_dirs.get(*dir).and_then(|r| r.fallback.as_ref()) {
            return (owners_to_set(fallback), has_additional);
        }
    }
    // Unmatched files in Codeowners Plus require no owner review (`*`), not `(none)`.
    (None, has_additional)
}

fn eval_cop_additional(
    file: &str,
    dirs: &[&str],
    cop_dirs: &BTreeMap<String, CopDirRules>,
) -> bool {
    let mut rel_path = String::new();
    for (idx, dir) in dirs.iter().enumerate() {
        rel_path = next_rel_path(file, dirs, idx, &rel_path);
        if let Some(dir_rules) = cop_dirs.get(*dir) {
            if dir_rules
                .additional_tests
                .iter()
                .any(|(_, matcher)| matcher.matches(&rel_path))
            {
                return true;
            }
        }
    }
    false
}

fn next_rel_path(file: &str, dirs: &[&str], idx: usize, prev: &str) -> String {
    if idx == 0 {
        file.rsplit_once('/').map_or(file, |(_, name)| name).into()
    } else {
        let child = dirs[idx - 1]
            .rsplit_once('/')
            .map_or(dirs[idx - 1], |(_, name)| name);
        format!("{child}/{prev}")
    }
}

fn build_cop_owners_tree(
    cop_dirs: &BTreeMap<String, CopDirRules>,
    tracked: &[String],
) -> BTreeMap<String, DirRules> {
    let mut tree: BTreeMap<String, DirRules> = BTreeMap::new();
    for (dir, dir_rules) in cop_dirs {
        if let Some(fallback) = &dir_rules.fallback {
            let entry = tree.entry(dir.clone()).or_default();
            entry.globals.extend(fallback.iter().cloned());
        }
        for (pat, _, owners) in dir_rules.owner_tests.iter().rev() {
            let placement = place_rule(dir, pat, true, true, tracked);
            insert_placement(&mut tree, placement, owners);
        }
    }
    tree
}

fn apply_cop_ignores(
    tree: &mut BTreeMap<String, DirRules>,
    ignores: &[String],
    tracked: &[String],
) {
    let wildcard = vec!["*".to_string()];
    for raw in ignores {
        let trimmed = raw.trim_start_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        if !contains_glob_meta(trimmed) {
            let clean = trimmed.trim_end_matches('/');
            let is_exact_file = tracked.iter().any(|f| f == clean)
                && !tracked.iter().any(|f| f.starts_with(&format!("{clean}/")));
            if is_exact_file {
                let (dir, name) = clean.rsplit_once('/').unwrap_or(("", clean));
                tree.entry(dir.to_string())
                    .or_default()
                    .per_file
                    .push((name.to_string(), wildcard.clone()));
            } else {
                tree.entry(clean.to_string())
                    .or_default()
                    .globals
                    .insert("*".into());
            }
            continue;
        }
        let placement = place_rule("", trimmed, true, true, tracked);
        insert_placement(tree, placement, &wildcard);
    }
}

fn insert_placement(
    tree: &mut BTreeMap<String, DirRules>,
    placement: RulePlacement,
    owners: &[String],
) {
    match placement {
        RulePlacement::Global { dir } => {
            let globals = &mut tree.entry(dir).or_default().globals;
            if owners.is_empty() {
                globals.insert("*".into());
            } else {
                globals.extend(owners.iter().cloned());
            }
        }
        RulePlacement::PerFile { dir, glob } => {
            tree.entry(dir)
                .or_default()
                .per_file
                .push((glob, owners.to_vec()));
        }
    }
}

fn place_rule(
    base_dir: &str,
    raw_pattern: &str,
    anchored: bool,
    is_cop: bool,
    tracked: &[String],
) -> RulePlacement {
    let pat = raw_pattern.trim();
    if matches!(pat, "*" | "/**" | "**") {
        return RulePlacement::Global {
            dir: base_dir.into(),
        };
    }
    if !anchored {
        let glob = if let Some(dir) = pat.strip_suffix('/') {
            format!("{dir}/**")
        } else {
            normalize_migrated_glob(pat)
        };
        return RulePlacement::PerFile {
            dir: base_dir.into(),
            glob,
        };
    }

    let trimmed = pat.trim_start_matches('/');
    if let Some(dir_part) = trimmed.strip_suffix('/') {
        return place_dir_glob(base_dir, dir_part);
    }
    if let Some(prefix) = trimmed.strip_suffix("/**") {
        if !contains_glob_meta(prefix) {
            return RulePlacement::Global {
                dir: join_dir(base_dir, prefix),
            };
        }
    }
    if !contains_glob_meta(trimmed) {
        if !is_cop && has_tracked_descendants(base_dir, trimmed, tracked) {
            return RulePlacement::Global {
                dir: join_dir(base_dir, trimmed),
            };
        }
        let (parent, name) = trimmed.rsplit_once('/').unwrap_or(("", trimmed));
        return RulePlacement::PerFile {
            dir: join_dir(base_dir, parent),
            glob: name.to_string(),
        };
    }

    let parts: Vec<&str> = trimmed.split('/').collect();
    let static_len = parts[..parts.len().saturating_sub(1)]
        .iter()
        .take_while(|seg| !contains_glob_meta(seg))
        .count();
    let sub_dir = parts[..static_len].join("/");
    let tail = parts[static_len..].join("/");
    RulePlacement::PerFile {
        dir: join_dir(base_dir, &sub_dir),
        glob: normalize_migrated_glob(&tail),
    }
}

fn place_dir_glob(base_dir: &str, dir_part: &str) -> RulePlacement {
    if !contains_glob_meta(dir_part) {
        return RulePlacement::Global {
            dir: join_dir(base_dir, dir_part),
        };
    }
    let parts: Vec<&str> = dir_part.split('/').collect();
    let static_len = parts
        .iter()
        .take_while(|seg| !contains_glob_meta(seg))
        .count();
    let sub_dir = parts[..static_len].join("/");
    let tail = format!("{}/**", parts[static_len..].join("/"));
    RulePlacement::PerFile {
        dir: join_dir(base_dir, &sub_dir),
        glob: normalize_migrated_glob(&tail),
    }
}

fn has_tracked_descendants(base_dir: &str, sub: &str, tracked: &[String]) -> bool {
    let full = join_dir(base_dir, sub);
    let prefix = format!("{full}/");
    tracked.iter().any(|path| path.starts_with(&prefix))
}

fn join_dir(base: &str, sub: &str) -> String {
    match (base.is_empty(), sub.is_empty()) {
        (true, true) => String::new(),
        (true, false) => sub.to_string(),
        (false, true) => base.to_string(),
        (false, false) => format!("{base}/{sub}"),
    }
}

fn contains_glob_meta(pattern: &str) -> bool {
    pattern.contains(['*', '?', '[', '{'])
}

/// Converts `**/` globs so find-owners `per-file` patterns match zero or more nested directories.
fn normalize_migrated_glob(glob: &str) -> String {
    let mut trimmed = glob;
    while let Some(rest) = trimmed.strip_prefix("**/") {
        trimmed = rest;
    }
    trimmed.replace("**/", "{**/,}")
}

fn render_tree(tree: BTreeMap<String, DirRules>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (dir, rules) in tree {
        if rules.globals.is_empty() && rules.per_file.is_empty() {
            continue;
        }
        let path = if dir.is_empty() {
            "OWNERS".into()
        } else {
            format!("{dir}/OWNERS")
        };
        let mut text = String::new();
        for owner in rules.globals {
            text.push_str(&format!("{owner}\n"));
        }
        for (glob, owners) in rules.per_file {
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

fn read_optional_file(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(anyhow::Error::new(err).context(format!("reading {}", path.display()))),
    }
}

fn owners_to_set(owners: &[String]) -> Option<BTreeSet<String>> {
    (!owners.iter().any(|o| o == "*")).then(|| owners.iter().cloned().collect())
}

fn format_owner_set(set: &Option<BTreeSet<String>>) -> String {
    match set {
        None => "*".into(),
        Some(owners) if owners.is_empty() => "(none)".into(),
        Some(owners) => owners.iter().cloned().collect::<Vec<_>>().join(", "),
    }
}

fn normalize_owner(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower == "*" || lower.starts_with('@') || lower.contains('@') {
        lower
    } else {
        format!("@{lower}")
    }
}

fn strip_comment(line: &str) -> &str {
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '#' {
            return &line[..idx];
        }
    }
    line
}

fn codeowners_matchers(pattern: &str) -> Result<Vec<CodeownersMatcher>> {
    let pat = pattern.trim();
    if pat == "*" || pat == "/**" || pat == "**" {
        return Ok(vec![CodeownersMatcher::MatchAll]);
    }
    let (leading_slash, trailing_slash) = (pat.starts_with('/'), pat.ends_with('/'));
    let core = pat.trim_matches('/');
    let anchored = leading_slash || core.contains('/');

    if anchored && !contains_glob_meta(core) {
        if trailing_slash {
            return Ok(vec![CodeownersMatcher::AnchoredPrefix(format!("{core}/"))]);
        }
        return Ok(vec![CodeownersMatcher::AnchoredExactOrPrefix(
            core.to_string(),
        )]);
    }
    if anchored {
        if let Some(prefix) = core.strip_suffix("/**") {
            if !contains_glob_meta(prefix) {
                return Ok(vec![CodeownersMatcher::AnchoredPrefix(format!(
                    "{prefix}/"
                ))]);
            }
        }
    }

    let parse = if anchored {
        Glob::parse_root
    } else {
        Glob::parse_find_owners
    };
    if trailing_slash {
        return Ok(vec![CodeownersMatcher::Glob(parse(&format!("{core}/**"))?)]);
    }
    if !contains_glob_meta(core) {
        return Ok(vec![
            CodeownersMatcher::Glob(parse(core)?),
            CodeownersMatcher::Glob(parse(&format!("{core}/**"))?),
        ]);
    }
    Ok(vec![CodeownersMatcher::Glob(parse(core)?)])
}
