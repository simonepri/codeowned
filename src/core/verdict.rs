use std::collections::{BTreeMap, BTreeSet, HashSet};

use anyhow::Result;

use crate::core::config::{Config, RequestReviews, ResolvedOwner, UnownedPolicy};
use crate::core::files::OwnershipFiles;
use crate::core::ownership::{FileOwnership, OwnershipResolver};
use crate::core::validate::{self, ValidationReport};

/// Parsed GitHub PR review state relevant to ownership checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    Dismissed,
    Commented,
}

/// Review input for one reviewer decision on a PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewInput {
    pub reviewer: String,
    pub decision: ReviewDecision,
    pub has_write_access: bool,
    /// Files the PR changed when it was reviewed, if known.
    pub files_at_commit: Option<BTreeSet<String>>,
    /// Files where the PR makes a different change now than the one reviewed.
    pub changed_since: BTreeSet<String>,
}

/// Per-file approval state ordered from blocking to fully approved.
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

/// Review request target (GitHub user login or `org/team` slug).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum OwnerTarget {
    User(String),
    Team(String),
}

/// Ownership evaluation result for a single changed file.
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
    /// Owners whose approval no longer counts because the file changed afterwards.
    pub outdated_approvers: BTreeSet<String>,
    pub wildcard_or_unowned_allowed: bool,
    /// The file adds `set noparent`, so only owners from parent folders can approve it.
    pub needs_parent: bool,
}

/// Combined ownership status across all changed files in a PR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverallStatus {
    Approved,
    ApprovedParentOnly,
    Waiting,
}

/// Full evaluation verdict for a PR, including review requests and warnings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub status: OverallStatus,
    pub files: Vec<FileDecision>,
    pub user_requests: BTreeSet<String>,
    pub team_requests: BTreeSet<String>,
    pub warnings: Vec<String>,
    pub self_approval_note: Option<String>,
}

/// All inputs required to evaluate ownership for one PR.
pub struct EvaluateInput<'a> {
    pub config: &'a Config,
    pub files: &'a OwnershipFiles,
    pub changed_files: &'a [String],
    /// Changed `OWNERS` files that add `set noparent`.
    pub added_noparent: &'a BTreeSet<String>,
    pub pr_author: &'a str,
    pub self_approval_allowed: bool,
    pub self_approval_note: Option<String>,
    pub reviews: &'a [ReviewInput],
    pub team_members: &'a BTreeMap<String, Vec<String>>,
    pub write_access: &'a HashSet<String>,
}

/// Evaluates all `changed_files` against base ownership rules and reviews.
pub fn evaluate(input: EvaluateInput<'_>) -> Result<Verdict> {
    let mut resolver = OwnershipResolver::new(input.files, input.config);
    let validation = validate::inspect(input.files, input.config);
    let mut latest_reviews = BTreeMap::new();
    for review in input
        .reviews
        .iter()
        .filter(|review| review.decision != ReviewDecision::Commented)
    {
        latest_reviews.insert(review.reviewer.as_str(), review);
    }

    let mut files = Vec::with_capacity(input.changed_files.len());
    let mut warnings = BTreeSet::new();
    let mut checked_noparent = BTreeSet::new();
    let mut user_requests = BTreeSet::new();
    let mut team_requests = BTreeSet::new();

    for path in input.changed_files {
        // Parent owners decide whether to give up their say. Without any, the usual owners do.
        let mut needs_parent = input.added_noparent.contains(path);
        let mut ownership = resolver.resolve(path)?;
        if needs_parent {
            let above = resolver.resolve_above(path)?;
            needs_parent = above.is_covered();
            if needs_parent {
                ownership = above;
            }
        }
        warnings.extend(ownership.warnings.iter().cloned());
        warn_if_low_noparent_owners(
            &ownership,
            &validation,
            &input,
            &mut checked_noparent,
            &mut warnings,
        );

        let mut decision = evaluate_file(path, &ownership, &input, &latest_reviews, &mut warnings)?;
        decision.needs_parent = needs_parent;
        collect_review_requests(
            input.config.request_reviews,
            &decision,
            &mut user_requests,
            &mut team_requests,
        );
        files.push(decision);
    }

    let status = if files.iter().any(|file| !file.state.is_passing()) {
        OverallStatus::Waiting
    } else if files
        .iter()
        .any(|file| file.state == FileState::ApprovedParentOnly)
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

fn warn_if_low_noparent_owners(
    ownership: &FileOwnership,
    validation: &ValidationReport,
    input: &EvaluateInput<'_>,
    checked_noparent: &mut BTreeSet<(String, Option<usize>)>,
    warnings: &mut BTreeSet<String>,
) {
    let Some(stop) = &ownership.noparent else {
        return;
    };
    if !checked_noparent.insert((stop.owners_file.clone(), stop.line)) {
        return;
    }
    let Some(rule) = validation
        .noparent
        .iter()
        .find(|rule| rule.file == stop.owners_file && rule.line == stop.line)
    else {
        return;
    };
    // Skip advisory warning if a team in another rule could not be loaded (never fail check).
    if let Some(count) =
        validate::count_write_owners(&rule.owners, input.team_members, input.write_access)
            .ok()
            .flatten()
    {
        if count < 2 {
            let location = stop.line.map_or_else(
                || stop.owners_file.clone(),
                |l| format!("{}:{l}", stop.owners_file),
            );
            warnings.insert(format!(
                "{location}: `set noparent` currently has only {count} owner(s) with write access"
            ));
        }
    }
}

fn collect_review_requests(
    policy: RequestReviews,
    decision: &FileDecision,
    user_requests: &mut BTreeSet<String>,
    team_requests: &mut BTreeSet<String>,
) {
    if decision.state.is_passing() || policy == RequestReviews::None {
        return;
    }
    let extra_parents = (policy == RequestReviews::All)
        .then_some(&decision.parent_owners)
        .into_iter()
        .flatten();
    for target in decision.direct_owners.iter().chain(extra_parents) {
        match target {
            OwnerTarget::User(login) if !decision.change_requesters.contains(login) => {
                user_requests.insert(login.clone());
            }
            OwnerTarget::Team(slug) => {
                team_requests.insert(slug.clone());
            }
            OwnerTarget::User(_) => {}
        }
    }
}

fn evaluate_file(
    path: &str,
    ownership: &FileOwnership,
    input: &EvaluateInput<'_>,
    latest_reviews: &BTreeMap<&str, &ReviewInput>,
    warnings: &mut BTreeSet<String>,
) -> Result<FileDecision> {
    let mut decision = FileDecision {
        path: path.into(),
        state: FileState::NeedsApproval,
        direct_owners: BTreeSet::new(),
        parent_owners: BTreeSet::new(),
        direct_approvers: BTreeSet::new(),
        parent_approvers: BTreeSet::new(),
        author_approved: false,
        change_requesters: BTreeSet::new(),
        outdated_approvers: BTreeSet::new(),
        wildcard_or_unowned_allowed: false,
        needs_parent: false,
    };
    if ownership.has_wildcard() || !ownership.is_covered() {
        let allow = ownership.has_wildcard() || input.config.unowned == UnownedPolicy::Allow;
        decision.wildcard_or_unowned_allowed = allow;
        if allow {
            decision.state = FileState::ApprovedDirect;
        }
        return Ok(decision);
    }

    let (direct_owners, parent_owners, author_is_owner) =
        collect_file_owners(ownership, input, warnings)?;
    decision.direct_owners = direct_owners;
    decision.parent_owners = parent_owners;

    // Otherwise `set noparent` could be added after an owner approved something harmless.
    let needs_reapproval =
        input.config.reapprove_changed_files || input.added_noparent.contains(path);
    record_reviewer_votes(
        path,
        needs_reapproval,
        input.team_members,
        latest_reviews,
        &mut decision,
    );

    let author_can_approve = input.self_approval_allowed && author_is_owner;
    decision.state = if !decision.direct_approvers.is_empty() {
        decision.author_approved = author_can_approve;
        FileState::ApprovedDirect
    } else if author_can_approve && decision.change_requesters.is_empty() {
        decision.author_approved = true;
        FileState::ApprovedDirect
    } else if !decision.parent_approvers.is_empty() {
        FileState::ApprovedParentOnly
    } else if !decision.change_requesters.is_empty() {
        FileState::ChangesRequested
    } else {
        FileState::NeedsApproval
    };
    Ok(decision)
}

fn collect_file_owners(
    ownership: &FileOwnership,
    input: &EvaluateInput<'_>,
    warnings: &mut BTreeSet<String>,
) -> Result<(BTreeSet<OwnerTarget>, BTreeSet<OwnerTarget>, bool)> {
    let mut by_layer: BTreeMap<usize, BTreeSet<OwnerTarget>> = BTreeMap::new();
    let mut author_is_owner = false;
    for grant in &ownership.grants {
        match &grant.owner {
            ResolvedOwner::Wildcard | ResolvedOwner::UnmappedEmail(_) => {}
            ResolvedOwner::User(login) if !input.write_access.contains(login) => {
                warnings.insert(format!(
                    "{}:{}: owner '@{login}' has no write access and was ignored",
                    grant.owners_file, grant.line
                ));
            }
            ResolvedOwner::User(login) if login == input.pr_author => author_is_owner = true,
            ResolvedOwner::User(login) => {
                by_layer
                    .entry(grant.layer_index)
                    .or_default()
                    .insert(OwnerTarget::User(login.clone()));
            }
            ResolvedOwner::Team { org, slug } => {
                let key = format!("{org}/{slug}");
                let members = input.team_members.get(&key).ok_or_else(|| {
                    anyhow::anyhow!(
                        "could not read members of GitHub team '@{key}'; ensure token has organization Members: read permission"
                    )
                })?;
                let mut active = false;
                for member in members {
                    if !input.write_access.contains(member) {
                        warnings.insert(format!(
                            "{}:{}: team '@{key}' member '@{member}' has no write access",
                            grant.owners_file, grant.line
                        ));
                    } else if member == input.pr_author {
                        author_is_owner = true;
                    } else {
                        active = true;
                    }
                }
                if active {
                    by_layer
                        .entry(grant.layer_index)
                        .or_default()
                        .insert(OwnerTarget::Team(key));
                }
            }
        }
    }
    let mut layers = by_layer.into_values();
    let direct_owners = layers.next().unwrap_or_default();
    let parent_owners = layers
        .flatten()
        .filter(|owner| !direct_owners.contains(owner))
        .collect();
    Ok((direct_owners, parent_owners, author_is_owner))
}

fn record_reviewer_votes(
    path: &str,
    needs_reapproval: bool,
    team_members: &BTreeMap<String, Vec<String>>,
    latest_reviews: &BTreeMap<&str, &ReviewInput>,
    decision: &mut FileDecision,
) {
    for (owners, approvers) in [
        (&decision.direct_owners, &mut decision.direct_approvers),
        (&decision.parent_owners, &mut decision.parent_approvers),
    ] {
        for target in owners {
            let logins: &[String] = match target {
                OwnerTarget::User(login) => std::slice::from_ref(login),
                OwnerTarget::Team(slug) => team_members.get(slug).map_or(&[], Vec::as_slice),
            };
            for login in logins {
                let Some(review) = latest_reviews
                    .get(login.as_str())
                    .filter(|review| review.has_write_access)
                else {
                    continue;
                };
                match review.decision {
                    ReviewDecision::Approved
                        if review
                            .files_at_commit
                            .as_ref()
                            .is_some_and(|files| files.contains(path)) =>
                    {
                        if needs_reapproval && review.changed_since.contains(path) {
                            decision.outdated_approvers.insert(login.clone());
                        } else {
                            approvers.insert(login.clone());
                        }
                    }
                    ReviewDecision::ChangesRequested => {
                        decision.change_requesters.insert(login.clone());
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "verdict_test.rs"]
mod tests;
