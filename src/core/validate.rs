use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

use anyhow::Result;

use crate::core::config::{Config, IdentityMode, ResolvedOwner};
use crate::core::files::{FileEntry, OwnershipFiles};
use crate::core::owners_file::{ImportMode, OwnerRef, OwnersFile};
use crate::core::ownership::{resolve_import_path, OwnershipResolver};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Problem {
    pub file: String,
    pub line: Option<usize>,
    pub message: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            Some(l) => write!(f, "{}:{l}: {}", self.file, self.message),
            None => write!(f, "{}: {}", self.file, self.message),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoParentRule {
    pub file: String,
    pub line: Option<usize>,
    pub owners: Vec<ResolvedOwner>,
}

#[derive(Debug, Default)]
pub struct ValidationReport {
    pub problems: Vec<Problem>,
    pub noparent: Vec<NoParentRule>,
    pub warnings: Vec<String>,
}

fn push_prob(rpt: &mut ValidationReport, file: &str, line: Option<usize>, msg: impl Into<String>) {
    rpt.problems.push(Problem {
        file: file.into(),
        line,
        message: msg.into(),
    });
}

pub fn inspect(files: &OwnershipFiles, config: &Config) -> ValidationReport {
    let mut rpt = ValidationReport::default();
    for (i, r) in config.restricted.iter().enumerate() {
        match files.get(&r.owners) {
            None => push_prob(
                &mut rpt,
                "owners.toml",
                None,
                format!("restricted[{i}].owners '{}' does not exist", r.owners),
            ),
            Some(FileEntry::NotRegular(k)) => push_prob(
                &mut rpt,
                &r.owners,
                None,
                format!("restricted owners file is a {k}"),
            ),
            Some(FileEntry::Regular(_)) => {}
        }
    }

    let mut resolver = OwnershipResolver::new(files, config);
    let mut parsed_map = BTreeMap::new();
    for (path, entry) in files.iter() {
        match entry {
            FileEntry::NotRegular(k) => {
                push_prob(&mut rpt, path, None, format!("ownership file is a {k}"))
            }
            FileEntry::Regular(text) if path == "owners.toml" => {
                if let Err(err) = Config::parse(text) {
                    push_prob(&mut rpt, path, None, err.to_string());
                }
            }
            FileEntry::Regular(_) => match resolver.load_owners(path) {
                Ok(Some(p)) => {
                    check_refs(path, &p, config, &mut rpt);
                    parsed_map.insert(path.clone(), p);
                }
                Err(err) => {
                    let msg = err.to_string();
                    let (line, rest) = split_file_line(path, &msg);
                    push_prob(&mut rpt, path, line, rest);
                }
                Ok(None) => {}
            },
        }
    }

    for (path, parsed) in &parsed_map {
        check_imports(path, parsed, files, &mut resolver, &mut rpt);
        if parsed.ignore_parent {
            if let Ok(grants) = resolver.resolve_file_global(path) {
                let owners = grants.into_iter().map(|g| g.owner).collect();
                rpt.noparent.push(NoParentRule {
                    file: path.clone(),
                    line: None,
                    owners,
                });
            }
        }
        if !parsed.per_file.iter().any(|r| r.ignore_parent) {
            continue;
        }
        let Ok(rules) = resolver.collect_included_per_file(path, parsed) else {
            continue;
        };
        for rule in parsed.per_file.iter().filter(|r| r.ignore_parent) {
            let mut owners = Vec::new();
            for g in &rule.globs {
                for (src, cand) in &rules {
                    if !cand
                        .globs
                        .iter()
                        .any(|cg| cg.as_str() == g.as_str() || cg.matches(g.as_str()))
                    {
                        continue;
                    }
                    owners.extend(
                        cand.owners
                            .iter()
                            .filter_map(|o| config.resolve_owner(o).ok()),
                    );
                    for imp in &cand.imports {
                        if let Ok(Ok(grants)) = resolve_import_path(src, &imp.path)
                            .map(|t| resolver.resolve_file_global(&t))
                        {
                            owners.extend(grants.into_iter().map(|gr| gr.owner));
                        }
                    }
                }
            }
            rpt.noparent.push(NoParentRule {
                file: path.clone(),
                line: Some(rule.line),
                owners,
            });
        }
    }
    rpt
}

pub fn problems(files: &OwnershipFiles, config: &Config) -> Vec<Problem> {
    inspect(files, config).problems
}

pub fn count_write_owners(
    owners: &[ResolvedOwner],
    team_members: &BTreeMap<String, Vec<String>>,
    write_access: &HashSet<String>,
) -> Result<Option<usize>> {
    let mut users = BTreeSet::new();
    for owner in owners {
        match owner {
            ResolvedOwner::Wildcard => return Ok(None),
            ResolvedOwner::User(u) if write_access.contains(u) => {
                users.insert(u.clone());
            }
            ResolvedOwner::Team { org, slug } => {
                let key = format!("{org}/{slug}");
                let members = team_members.get(&key).ok_or_else(|| {
                    anyhow::anyhow!("could not read members of GitHub team '@{key}'; ensure token has organization Members: read permission")
                })?;
                for m in members {
                    if write_access.contains(m) {
                        users.insert(m.clone());
                    }
                }
            }
            _ => {}
        }
    }
    Ok(Some(users.len()))
}

fn check_refs(path: &str, parsed: &OwnersFile, config: &Config, rpt: &mut ValidationReport) {
    let mut check = |line: usize, owner: &OwnerRef| match config.resolve_owner(owner) {
        Ok(ResolvedOwner::UnmappedEmail(e)) if config.identity == IdentityMode::Github => {
            rpt.problems.push(Problem {
                file: path.into(),
                line: Some(line),
                message: format!("email '{e}' has no GitHub mapping in owners.toml [identities]"),
            });
        }
        Err(e) => rpt.problems.push(Problem {
            file: path.into(),
            line: Some(line),
            message: e.to_string(),
        }),
        Ok(_) => {}
    };
    for g in &parsed.global_owners {
        check(g.line, &g.owner);
    }
    for r in &parsed.per_file {
        for o in &r.owners {
            check(r.line, o);
        }
    }
    for r in &parsed.per_file {
        for g in &r.globs {
            if g.as_str().contains('/') {
                rpt.warnings.push(format!(
                    "{path}:{}: glob {:?} contains '/'; consider a nested OWNERS file",
                    r.line,
                    g.as_str()
                ));
            }
        }
    }
}

fn check_imports(
    root: &str,
    parsed: &OwnersFile,
    files: &OwnershipFiles,
    resolver: &mut OwnershipResolver<'_>,
    rpt: &mut ValidationReport,
) {
    let mut visited = HashSet::from([(root.to_string(), ImportMode::All)]);
    let mut q = VecDeque::new();
    for i in parsed
        .imports
        .iter()
        .chain(parsed.per_file.iter().flat_map(|r| &r.imports))
    {
        q.push_back((root.to_string(), i.mode, i.path.clone(), i.line));
    }
    while let Some((from, mode, raw, line)) = q.pop_front() {
        let resolved = match resolve_import_path(&from, &raw) {
            Ok(p) => p,
            Err(msg) => {
                push_prob(rpt, &from, Some(line), msg);
                continue;
            }
        };
        if resolved == root {
            rpt.warnings
                .push(format!("{from}:{line}: import cycle back to '{root}'"));
            continue;
        }
        if !visited.insert((resolved.clone(), mode)) {
            continue;
        }
        match files.get(&resolved) {
            None => push_prob(
                rpt,
                &from,
                Some(line),
                format!("imported file '{resolved}' does not exist"),
            ),
            Some(FileEntry::NotRegular(k)) => push_prob(
                rpt,
                &from,
                Some(line),
                format!("imported file '{resolved}' is a {k}"),
            ),
            Some(FileEntry::Regular(_)) => {
                if let Ok(Some(p)) = resolver.load_owners(&resolved) {
                    for i in &p.imports {
                        let nm = if mode == ImportMode::GlobalOnly {
                            ImportMode::GlobalOnly
                        } else {
                            i.mode
                        };
                        q.push_back((resolved.clone(), nm, i.path.clone(), i.line));
                    }
                    if mode == ImportMode::All {
                        for i in p.per_file.iter().flat_map(|r| &r.imports) {
                            q.push_back((
                                resolved.clone(),
                                ImportMode::GlobalOnly,
                                i.path.clone(),
                                i.line,
                            ));
                        }
                    }
                }
            }
        }
    }
}

fn split_file_line(path: &str, msg: &str) -> (Option<usize>, String) {
    if let Some((l, tail)) = msg
        .strip_prefix(&format!("{path}:"))
        .and_then(|r| r.split_once(": "))
    {
        if let Ok(num) = l.parse::<usize>() {
            return (Some(num), tail.into());
        }
    }
    (None, msg.into())
}
