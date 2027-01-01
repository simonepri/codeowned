use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::rc::Rc;

use anyhow::Result;

use crate::core::config::{Config, ResolvedOwner};
use crate::core::files::{FileEntry, OwnershipFiles};
use crate::core::owners_file::{self, ImportMode, OwnerRef, OwnersFile};
use crate::core::ownership::{resolve_import_path, OwnershipResolver};

/// Validation error reported by [`inspect`] for both `lint` and `check`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Problem {
    pub file: String,
    pub line: Option<usize>,
    pub message: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            Some(line) => write!(f, "{}:{line}: {}", self.file, self.message),
            None => write!(f, "{}: {}", self.file, self.message),
        }
    }
}

/// Extracted `set noparent` rule and the owners remaining beneath it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoParentRule {
    pub file: String,
    pub line: Option<usize>,
    pub owners: Vec<ResolvedOwner>,
}

/// Full static validation output for a set of ownership files and config.
#[derive(Debug, Default)]
pub struct ValidationReport {
    pub problems: Vec<Problem>,
    pub noparent: Vec<NoParentRule>,
    pub warnings: Vec<String>,
}

fn push_problem(
    report: &mut ValidationReport,
    file: &str,
    line: Option<usize>,
    msg: impl Into<String>,
) {
    report.problems.push(Problem {
        file: file.into(),
        line,
        message: msg.into(),
    });
}

/// Validates all `owners.toml` and `OWNERS`-family files in `files`.
pub fn inspect(files: &OwnershipFiles, config: &Config) -> ValidationReport {
    let mut report = ValidationReport::default();
    let mut resolver = OwnershipResolver::new(files, config);
    let parsed_map = parse_all_files(files, config, &mut resolver, &mut report);

    for (path, parsed) in &parsed_map {
        check_imports(path, parsed, files, &mut resolver, &mut report);
        collect_noparent_rules(path, parsed, config, &mut resolver, &mut report);
    }
    report
}

fn parse_all_files(
    files: &OwnershipFiles,
    config: &Config,
    resolver: &mut OwnershipResolver<'_>,
    report: &mut ValidationReport,
) -> BTreeMap<String, Rc<OwnersFile>> {
    let mut parsed_map = BTreeMap::new();
    for (path, entry) in files.iter() {
        match entry {
            FileEntry::NotRegular(kind) => {
                push_problem(report, path, None, format!("ownership file is a {kind}"));
            }
            FileEntry::Regular(text) if path == "owners.toml" => {
                if let Err(err) = Config::parse(text) {
                    push_problem(report, path, None, err.to_string());
                }
            }
            FileEntry::Regular(_) => match resolver.load_owners(path) {
                Ok(Some(parsed)) => {
                    if is_empty_owners(&parsed) {
                        push_problem(report, path, None, "has no rules");
                    }
                    check_owner_and_glob_refs(path, &parsed, config, report);
                    parsed_map.insert(path.clone(), parsed);
                }
                Err(err) => {
                    let msg = err.to_string();
                    let (line, rest) = split_file_line(path, &msg);
                    push_problem(report, path, line, rest);
                }
                Ok(None) => {}
            },
        }
    }
    parsed_map
}

fn is_empty_owners(parsed: &OwnersFile) -> bool {
    !parsed.ignore_parent
        && parsed.imports.is_empty()
        && parsed.global_owners.is_empty()
        && parsed.per_file.is_empty()
}

fn check_owner_and_glob_refs(
    path: &str,
    parsed: &OwnersFile,
    config: &Config,
    report: &mut ValidationReport,
) {
    for global in &parsed.global_owners {
        check_owner_ref(path, global.line, &global.owner, config, report);
    }
    for rule in &parsed.per_file {
        for glob in &rule.globs {
            if glob.as_str().starts_with('/') {
                push_problem(
                    report,
                    path,
                    Some(rule.line),
                    format!("per-file glob {:?} must not start with '/'", glob.as_str()),
                );
            }
        }
        for owner in &rule.owners {
            check_owner_ref(path, rule.line, owner, config, report);
        }
    }
}

fn check_owner_ref(
    path: &str,
    line: usize,
    owner: &OwnerRef,
    config: &Config,
    report: &mut ValidationReport,
) {
    match config.resolve_owner(owner) {
        Ok(ResolvedOwner::UnmappedEmail(email)) => push_problem(
            report,
            path,
            Some(line),
            format!("email '{email}' has no GitHub mapping in owners.toml [identities]"),
        ),
        Err(err) => push_problem(report, path, Some(line), err.to_string()),
        Ok(_) => {}
    }
}

// Separate from `OwnershipResolver::resolve_layer` because `inspect` walks every `OWNERS` file
// (including non-matching `per-file` imports), collects cycle warnings, and accumulates all errors
// rather than failing fast during resolution of one changed file.
fn check_imports(
    root: &str,
    parsed: &OwnersFile,
    files: &OwnershipFiles,
    resolver: &mut OwnershipResolver<'_>,
    report: &mut ValidationReport,
) {
    let mut visited = HashSet::from([(root.to_string(), ImportMode::All)]);
    let mut queue = VecDeque::new();
    for imp in parsed
        .imports
        .iter()
        .chain(parsed.per_file.iter().flat_map(|rule| &rule.imports))
    {
        queue.push_back((root.to_string(), imp.mode, imp.path.clone(), imp.line));
    }
    while let Some((from_path, mode, raw_target, line)) = queue.pop_front() {
        let resolved = match resolve_import_path(&from_path, &raw_target) {
            Ok(path) => path,
            Err(msg) => {
                push_problem(report, &from_path, Some(line), msg);
                continue;
            }
        };
        if resolved == root {
            report
                .warnings
                .push(format!("{from_path}:{line}: import cycle back to '{root}'"));
            continue;
        }
        if !visited.insert((resolved.clone(), mode)) {
            continue;
        }
        match files.get(&resolved) {
            None => push_problem(
                report,
                &from_path,
                Some(line),
                format!("imported file '{resolved}' does not exist"),
            ),
            Some(FileEntry::NotRegular(kind)) => push_problem(
                report,
                &from_path,
                Some(line),
                format!("imported file '{resolved}' is a {kind}"),
            ),
            Some(FileEntry::Regular(_)) => {
                if let Ok(Some(imported)) = resolver.load_owners(&resolved) {
                    enqueue_transitive_imports(&resolved, mode, &imported, &mut queue);
                }
            }
        }
    }
}

fn enqueue_transitive_imports(
    resolved: &str,
    mode: ImportMode,
    imported: &OwnersFile,
    queue: &mut VecDeque<(String, ImportMode, String, usize)>,
) {
    for imp in &imported.imports {
        let next_mode = if mode == ImportMode::GlobalOnly {
            ImportMode::GlobalOnly
        } else {
            imp.mode
        };
        queue.push_back((resolved.into(), next_mode, imp.path.clone(), imp.line));
    }
    if mode == ImportMode::All {
        for imp in imported.per_file.iter().flat_map(|rule| &rule.imports) {
            queue.push_back((
                resolved.into(),
                ImportMode::GlobalOnly,
                imp.path.clone(),
                imp.line,
            ));
        }
    }
}

fn collect_noparent_rules(
    path: &str,
    parsed: &Rc<OwnersFile>,
    config: &Config,
    resolver: &mut OwnershipResolver<'_>,
    report: &mut ValidationReport,
) {
    if parsed.ignore_parent {
        if let Ok(grants) = resolver.resolve_file_global(path) {
            report.noparent.push(NoParentRule {
                file: path.into(),
                line: None,
                owners: grants.into_iter().map(|grant| grant.owner).collect(),
            });
        }
    }
    if !parsed.per_file.iter().any(|rule| rule.ignore_parent) {
        return;
    }
    let Ok(included) = resolver.collect_included(path, parsed) else {
        return;
    };
    let all_rules: Vec<_> = included
        .iter()
        .flat_map(|(file, parsed)| parsed.per_file.iter().map(move |rule| (file, rule)))
        .collect();
    for rule in parsed.per_file.iter().filter(|rule| rule.ignore_parent) {
        let mut owners = Vec::new();
        for glob in &rule.globs {
            for (source_file, candidate) in &all_rules {
                let covers_glob = candidate
                    .globs
                    .iter()
                    .any(|cand| cand.as_str() == glob.as_str() || cand.matches(glob.as_str()));
                if !covers_glob {
                    continue;
                }
                owners.extend(
                    candidate
                        .owners
                        .iter()
                        .filter_map(|owner| config.resolve_owner(owner).ok()),
                );
                for imp in &candidate.imports {
                    if let Ok(target) = resolve_import_path(source_file, &imp.path) {
                        if let Ok(grants) = resolver.resolve_file_global(&target) {
                            owners.extend(grants.into_iter().map(|grant| grant.owner));
                        }
                    }
                }
            }
        }
        report.noparent.push(NoParentRule {
            file: path.into(),
            line: Some(rule.line),
            owners,
        });
    }
}

/// Lists the folders' `OWNERS` files where `set noparent` covers more in `head` than in `before`.
pub fn added_noparent(
    before: (&OwnershipFiles, &Config),
    head: (&OwnershipFiles, &Config),
) -> BTreeSet<String> {
    let mut old = OwnershipResolver::new(before.0, before.1);
    let mut new = OwnershipResolver::new(head.0, head.1);
    let paths = head.0.iter().map(|(path, _)| path);
    paths
        .filter(|path| is_folder_owners(path))
        .filter(|path| {
            // An unreadable file has no scopes here. It fails the check elsewhere.
            let old_scopes = old.noparent_scopes(path).unwrap_or_default();
            let new_scopes = new.noparent_scopes(path).unwrap_or_default();
            !old_scopes.contains("") && !new_scopes.is_subset(&old_scopes)
        })
        .cloned()
        .collect()
}

/// Returns the closest `OWNERS` file above `path` if it has the same rules. Then `path` changes
/// nothing and can be removed.
pub fn same_rules_above(files: &OwnershipFiles, path: &str) -> Option<String> {
    let mut folder = path.strip_suffix("/OWNERS")?;
    let above = loop {
        folder = folder.rsplit_once('/').map_or("", |(parent, _)| parent);
        let candidate = match folder {
            "" => "OWNERS".to_string(),
            folder => format!("{folder}/OWNERS"),
        };
        if files.get(&candidate).is_some() {
            break candidate;
        }
        if folder.is_empty() {
            return None;
        }
    };
    let text = files.read_regular(path).ok()??;
    let rules = |text: &str| -> BTreeSet<String> {
        let code = text
            .lines()
            .map(|line| line.split('#').next().unwrap_or(""));
        let rules = code.map(|code| code.split_whitespace().collect::<String>());
        rules.filter(|rule| !rule.is_empty()).collect()
    };
    if rules(text) != rules(files.read_regular(&above).ok()??) {
        return None;
    }
    // The same text means something else here if it names paths relative to the folder.
    let parsed = owners_file::parse(path, text).ok()?;
    let mut globs = parsed.per_file.iter().flat_map(|rule| &rule.globs);
    let mut imports = parsed
        .imports
        .iter()
        .chain(parsed.per_file.iter().flat_map(|rule| &rule.imports));
    let is_relative = globs.any(|glob| glob.as_str().contains('/'))
        || imports.any(|import| !import.path.starts_with('/'));
    (!is_relative).then_some(above)
}

/// Whether `path` sets the owners of its folder, unlike `X_OWNERS`, which only others import.
pub fn is_folder_owners(path: &str) -> bool {
    path == "OWNERS" || path.ends_with("/OWNERS")
}

/// Counts unique repository collaborators with write access across `owners`.
/// Returns `Ok(None)` when wildcard `*` is present.
pub fn count_write_owners(
    owners: &[ResolvedOwner],
    team_members: &BTreeMap<String, Vec<String>>,
    write_access: &HashSet<String>,
) -> Result<Option<usize>> {
    let mut users = BTreeSet::new();
    for owner in owners {
        match owner {
            ResolvedOwner::Wildcard => return Ok(None),
            ResolvedOwner::User(login) if write_access.contains(login) => {
                users.insert(login.clone());
            }
            ResolvedOwner::Team { org, slug } => {
                let key = format!("{org}/{slug}");
                let members = team_members.get(&key).ok_or_else(|| {
                    anyhow::anyhow!(
                        "could not read members of GitHub team '@{key}'; ensure token has organization Members: read permission"
                    )
                })?;
                for member in members {
                    if write_access.contains(member) {
                        users.insert(member.clone());
                    }
                }
            }
            _ => {}
        }
    }
    Ok(Some(users.len()))
}

fn split_file_line(path: &str, msg: &str) -> (Option<usize>, String) {
    if let Some((line_str, tail)) = msg
        .strip_prefix(&format!("{path}:"))
        .and_then(|rest| rest.split_once(": "))
    {
        if let Ok(line_num) = line_str.parse::<usize>() {
            return (Some(line_num), tail.into());
        }
    }
    (None, msg.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_owners_and_leading_slash_globs_are_problems() {
        let mut files = OwnershipFiles::default();
        files.insert_regular("OWNERS", "# comment only\n");
        files.insert_regular("sub/OWNERS", "per-file /a/*.rs=@alice\n");

        let report = inspect(&files, &Config::default());
        assert!(report
            .problems
            .iter()
            .any(|p| p.file == "OWNERS" && p.message.contains("has no rules")));
        assert!(report
            .problems
            .iter()
            .any(|p| p.file == "sub/OWNERS" && p.message.contains("must not start with '/'")));
    }

    #[test]
    fn unmapped_email_is_always_a_problem() {
        let mut files = OwnershipFiles::default();
        files.insert_regular("OWNERS", "unknown@example.com\n");
        let report = inspect(&files, &Config::default());
        assert!(report
            .problems
            .iter()
            .any(|p| p.file == "OWNERS" && p.message.contains("unknown@example.com")));
    }

    #[test]
    fn set_noparent_with_wildcard_passes_two_owner_check() {
        let mut files = OwnershipFiles::default();
        files.insert_regular("OWNERS", "@root1\n@root2\n");
        files.insert_regular("open/OWNERS", "set noparent\n*\n");
        let report = inspect(&files, &Config::default());
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        let rule = report
            .noparent
            .iter()
            .find(|r| r.file == "open/OWNERS")
            .unwrap();
        let count = count_write_owners(&rule.owners, &BTreeMap::new(), &HashSet::new()).unwrap();
        assert_eq!(count, None);
    }
}
