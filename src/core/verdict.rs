use std::collections::{BTreeMap, BTreeSet, HashSet};

use anyhow::Result;

use crate::core::config::{Config, RequestReviews, ResolvedOwner, UnownedPolicy};
use crate::core::files::OwnershipFiles;
use crate::core::ownership::{FileOwnership, OwnershipResolver};
use crate::core::validate;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    Dismissed,
    Commented,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewInput {
    pub reviewer: String,
    pub decision: ReviewDecision,
    pub has_write_access: bool,
    pub files_at_commit: Option<BTreeSet<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileState {
    ChangesRequested,
    NeedsApproval,
    ApprovedParentOnly,
    ApprovedDirect,
}

impl FileState {
    pub fn is_passing(self) -> bool {
        matches!(self, Self::ApprovedParentOnly | Self::ApprovedDirect)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum OwnerTarget {
    User(String),
    Team(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDecision {
    pub path: String,
    pub state: FileState,
    pub direct_owners: BTreeSet<OwnerTarget>,
    pub parent_owners: BTreeSet<OwnerTarget>,
    pub direct_approvers: BTreeSet<String>,
    pub parent_approvers: BTreeSet<String>,
    pub author_approved: bool,
    pub change_requesters: BTreeSet<String>,
    pub wildcard_or_unowned_allowed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverallStatus {
    Approved,
    ApprovedParentOnly,
    Waiting,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub status: OverallStatus,
    pub files: Vec<FileDecision>,
    pub user_requests: BTreeSet<String>,
    pub team_requests: BTreeSet<String>,
    pub warnings: Vec<String>,
    pub self_approval_note: Option<String>,
}

pub struct EvaluateInput<'a> {
    pub config: &'a Config,
    pub files: &'a OwnershipFiles,
    pub changed_files: &'a [String],
    pub pr_author: &'a str,
    pub self_approval_allowed: bool,
    pub self_approval_note: Option<String>,
    pub reviews: &'a [ReviewInput],
    pub team_members: &'a BTreeMap<String, Vec<String>>,
    pub write_access: &'a HashSet<String>,
}

pub fn evaluate(input: EvaluateInput<'_>) -> Result<Verdict> {
    let mut resolver = OwnershipResolver::new(input.files, input.config);
    let validation = validate::inspect(input.files, input.config);
    let mut latest = BTreeMap::new();
    for r in input
        .reviews
        .iter()
        .filter(|r| r.decision != ReviewDecision::Commented)
    {
        latest.insert(r.reviewer.as_str(), r);
    }

    let (mut files, mut warnings, mut checked_np) = (Vec::new(), BTreeSet::new(), BTreeSet::new());
    let (mut user_requests, mut team_requests) = (BTreeSet::new(), BTreeSet::new());

    for path in input.changed_files {
        let fo = resolver.resolve(path)?;
        warnings.extend(fo.warnings.iter().cloned());
        if let Some(stop) = &fo.noparent {
            if checked_np.insert((stop.owners_file.clone(), stop.line)) {
                if let Some(rule) = validation
                    .noparent
                    .iter()
                    .find(|n| n.file == stop.owners_file && n.line == stop.line)
                {
                    if let Some(c) = validate::count_write_owners(
                        &rule.owners,
                        input.team_members,
                        input.write_access,
                    )? {
                        if c < 2 {
                            let loc = stop.line.map_or_else(
                                || stop.owners_file.clone(),
                                |l| format!("{}:{l}", stop.owners_file),
                            );
                            warnings.insert(format!("{loc}: `set noparent` currently has only {c} owner(s) with write access"));
                        }
                    }
                }
            }
        }

        let d = eval_file(path, &fo, &input, &latest, &mut warnings)?;
        if !d.state.is_passing() && input.config.request_reviews != RequestReviews::None {
            let extra = (input.config.request_reviews == RequestReviews::All)
                .then_some(&d.parent_owners)
                .into_iter()
                .flatten();
            for target in d.direct_owners.iter().chain(extra) {
                match target {
                    OwnerTarget::User(u) if !d.change_requesters.contains(u) => {
                        user_requests.insert(u.clone());
                    }
                    OwnerTarget::Team(t) => {
                        team_requests.insert(t.clone());
                    }
                    OwnerTarget::User(_) => {}
                }
            }
        }
        files.push(d);
    }

    let status = if files.iter().any(|f| !f.state.is_passing()) {
        OverallStatus::Waiting
    } else if files
        .iter()
        .any(|f| f.state == FileState::ApprovedParentOnly)
    {
        OverallStatus::ApprovedParentOnly
    } else {
        OverallStatus::Approved
    };
    Ok(Verdict {
        status,
        files,
        user_requests,
        team_requests,
        warnings: warnings.into_iter().collect(),
        self_approval_note: input.self_approval_note,
    })
}

fn eval_file(
    path: &str,
    fo: &FileOwnership,
    input: &EvaluateInput<'_>,
    latest: &BTreeMap<&str, &ReviewInput>,
    warnings: &mut BTreeSet<String>,
) -> Result<FileDecision> {
    let mut fd = FileDecision {
        path: path.into(),
        state: FileState::NeedsApproval,
        direct_owners: BTreeSet::new(),
        parent_owners: BTreeSet::new(),
        direct_approvers: BTreeSet::new(),
        parent_approvers: BTreeSet::new(),
        author_approved: false,
        change_requesters: BTreeSet::new(),
        wildcard_or_unowned_allowed: false,
    };
    if fo.has_wildcard() || !fo.is_covered() {
        let allow = fo.has_wildcard() || input.config.unowned == UnownedPolicy::Allow;
        fd.wildcard_or_unowned_allowed = allow;
        if allow {
            fd.state = FileState::ApprovedDirect;
        }
        return Ok(fd);
    }

    let mut by_layer: BTreeMap<usize, BTreeSet<OwnerTarget>> = BTreeMap::new();
    let mut author_is_owner = false;
    for g in &fo.grants {
        match &g.owner {
            ResolvedOwner::Wildcard | ResolvedOwner::UnmappedEmail(_) => {}
            ResolvedOwner::User(u) if !input.write_access.contains(u) => {
                warnings.insert(format!(
                    "{}:{}: owner '@{u}' has no write access and was ignored",
                    g.owners_file, g.line
                ));
            }
            ResolvedOwner::User(u) if u == input.pr_author => author_is_owner = true,
            ResolvedOwner::User(u) => {
                by_layer
                    .entry(g.layer_index)
                    .or_default()
                    .insert(OwnerTarget::User(u.clone()));
            }
            ResolvedOwner::Team { org, slug } => {
                let key = format!("{org}/{slug}");
                let members = input.team_members.get(&key).ok_or_else(|| {
                    anyhow::anyhow!("could not read members of GitHub team '@{key}'; ensure token has organization Members: read permission")
                })?;
                let mut active = false;
                for m in members {
                    if !input.write_access.contains(m) {
                        warnings.insert(format!(
                            "{}:{}: team '@{key}' member '@{m}' has no write access",
                            g.owners_file, g.line
                        ));
                    } else if m == input.pr_author {
                        author_is_owner = true;
                    } else {
                        active = true;
                    }
                }
                if active {
                    by_layer
                        .entry(g.layer_index)
                        .or_default()
                        .insert(OwnerTarget::Team(key));
                }
            }
        }
    }

    let mut layers = by_layer.into_values();
    fd.direct_owners = layers.next().unwrap_or_default();
    fd.parent_owners = layers
        .flatten()
        .filter(|o| !fd.direct_owners.contains(o))
        .collect();

    for (owners, approvers) in [
        (&fd.direct_owners, &mut fd.direct_approvers),
        (&fd.parent_owners, &mut fd.parent_approvers),
    ] {
        for target in owners {
            let logins: &[String] = match target {
                OwnerTarget::User(u) => std::slice::from_ref(u),
                OwnerTarget::Team(t) => input.team_members.get(t).map_or(&[], Vec::as_slice),
            };
            for login in logins {
                let Some(rev) = latest.get(login.as_str()).filter(|r| r.has_write_access) else {
                    continue;
                };
                match rev.decision {
                    ReviewDecision::Approved
                        if rev
                            .files_at_commit
                            .as_ref()
                            .is_some_and(|fs| fs.contains(path)) =>
                    {
                        approvers.insert(login.clone());
                    }
                    ReviewDecision::ChangesRequested => {
                        fd.change_requesters.insert(login.clone());
                    }
                    _ => {}
                }
            }
        }
    }

    let author_can = input.self_approval_allowed && author_is_owner;
    fd.state = if !fd.direct_approvers.is_empty() {
        fd.author_approved = author_can;
        FileState::ApprovedDirect
    } else if author_can && fd.change_requesters.is_empty() {
        fd.author_approved = true;
        FileState::ApprovedDirect
    } else if !fd.parent_approvers.is_empty() {
        FileState::ApprovedParentOnly
    } else if !fd.change_requesters.is_empty() {
        FileState::ChangesRequested
    } else {
        FileState::NeedsApproval
    };
    Ok(fd)
}

#[cfg(test)]
#[path = "verdict_test.rs"]
mod tests;
