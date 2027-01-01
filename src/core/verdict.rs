use std::collections::{BTreeMap, BTreeSet};

use crate::core::config::{Config, RequestReviews, ResolvedOwner, UnownedPolicy};
use crate::core::ownership::{FileOwnership, FileReader, OwnershipResolver};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    Dismissed,
    Commented,
    Pending,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewInput {
    pub reviewer: String,
    pub decision: ReviewDecision,
    pub has_write_access: bool,
    /// Changed files at the commit the review was given on; `None` if that commit could not be fetched.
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDecision {
    pub path: String,
    pub state: FileState,
    pub direct_owners: BTreeSet<String>,
    pub parent_owners: BTreeSet<String>,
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
    pub review_requests: BTreeSet<String>,
    pub warnings: Vec<String>,
    pub self_approval_note: Option<String>,
}

pub struct EvaluateInput<'a, R: FileReader> {
    pub config: &'a Config,
    pub reader: &'a R,
    pub changed_files: &'a [String],
    pub pr_author: &'a str,
    pub self_approval_allowed: bool,
    pub self_approval_note: Option<String>,
    pub reviews: &'a [ReviewInput],
    /// Map of lowercased `"org/slug"` -> member logins. Missing entry for a referenced team fails.
    pub team_members: &'a BTreeMap<String, Vec<String>>,
    /// Map of lowercased login -> whether that user has write/maintain/admin permission.
    pub write_access: &'a BTreeMap<String, bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveReview {
    reviewer_display: String,
    decision: ReviewDecision,
    has_write_access: bool,
    files_at_commit: Option<BTreeSet<String>>,
}

/// Evaluates ownership approvals for a list of changed files without performing any I/O.
pub fn evaluate<R: FileReader>(input: EvaluateInput<'_, R>) -> Result<Verdict, String> {
    let mut resolver = OwnershipResolver::new(input.reader, input.config);
    let latest_reviews = collapse_latest_reviews(input.reviews);

    let mut files = Vec::with_capacity(input.changed_files.len());
    let mut warnings = Vec::new();
    let mut seen_warnings = BTreeSet::new();
    let mut checked_noparent_files = BTreeSet::new();
    let mut review_requests = BTreeSet::new();

    for path in input.changed_files {
        let ownership = resolver.resolve(path).map_err(|e| e.to_string())?;
        for w in ownership.warnings.clone() {
            if seen_warnings.insert(w.clone()) {
                warnings.push(w);
            }
        }

        if let Some(stop) = &ownership.noparent {
            let key = (stop.owners_file.clone(), stop.line);
            if checked_noparent_files.insert(key) {
                if let Some(warn) = check_noparent_health(
                    &mut resolver,
                    &ownership,
                    stop.owners_file.as_str(),
                    stop.line,
                    stop.per_file,
                    input.team_members,
                    input.write_access,
                )? {
                    if seen_warnings.insert(warn.clone()) {
                        warnings.push(warn);
                    }
                }
            }
        }

        let decision = evaluate_file(
            path,
            &ownership,
            input.config,
            input.pr_author,
            input.self_approval_allowed,
            &latest_reviews,
            input.team_members,
            input.write_access,
            &mut warnings,
            &mut seen_warnings,
        )?;

        if !decision.state.is_passing() {
            match input.config.request_reviews {
                RequestReviews::Direct => {
                    for owner in &decision.direct_owners {
                        if !decision.change_requesters.contains(owner) {
                            review_requests.insert(owner.clone());
                        }
                    }
                }
                RequestReviews::All => {
                    for owner in decision
                        .direct_owners
                        .iter()
                        .chain(decision.parent_owners.iter())
                    {
                        if !decision.change_requesters.contains(owner) {
                            review_requests.insert(owner.clone());
                        }
                    }
                }
                RequestReviews::None => {}
            }
        }

        files.push(decision);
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
        review_requests,
        warnings,
        self_approval_note: input.self_approval_note,
    })
}

/// Counts distinct active users (with write access) or wildcard in a single `OWNERS` file
/// for `set noparent` validation on PR edits.
pub fn count_write_owners_for_grants(
    grants: &[crate::core::ownership::OwnerGrant],
    team_members: &BTreeMap<String, Vec<String>>,
    write_access: &BTreeMap<String, bool>,
) -> Result<Option<usize>, String> {
    let mut users = BTreeSet::new();
    for grant in grants {
        match &grant.owner {
            ResolvedOwner::Wildcard => return Ok(None),
            ResolvedOwner::User(login) => {
                if has_write(write_access, login) {
                    users.insert(login.to_ascii_lowercase());
                }
            }
            ResolvedOwner::Team { org, slug } => {
                let members = lookup_team(team_members, org, slug)?;
                for member in members {
                    if has_write(write_access, member) {
                        users.insert(member.to_ascii_lowercase());
                    }
                }
            }
            ResolvedOwner::UnmappedEmail(_) => {}
        }
    }
    Ok(Some(users.len()))
}

#[allow(clippy::too_many_arguments)]
fn evaluate_file(
    path: &str,
    ownership: &FileOwnership,
    config: &Config,
    pr_author: &str,
    self_approval_allowed: bool,
    latest_reviews: &BTreeMap<String, ActiveReview>,
    team_members: &BTreeMap<String, Vec<String>>,
    write_access: &BTreeMap<String, bool>,
    warnings: &mut Vec<String>,
    seen_warnings: &mut BTreeSet<String>,
) -> Result<FileDecision, String> {
    if ownership.has_wildcard() {
        return Ok(FileDecision {
            path: path.to_string(),
            state: FileState::ApprovedDirect,
            direct_owners: BTreeSet::new(),
            parent_owners: BTreeSet::new(),
            direct_approvers: BTreeSet::new(),
            parent_approvers: BTreeSet::new(),
            author_approved: false,
            change_requesters: BTreeSet::new(),
            wildcard_or_unowned_allowed: true,
        });
    }

    if !ownership.is_covered() {
        let state = match config.unowned {
            UnownedPolicy::Allow => FileState::ApprovedDirect,
            UnownedPolicy::Deny => FileState::NeedsApproval,
        };
        return Ok(FileDecision {
            path: path.to_string(),
            state,
            direct_owners: BTreeSet::new(),
            parent_owners: BTreeSet::new(),
            direct_approvers: BTreeSet::new(),
            parent_approvers: BTreeSet::new(),
            author_approved: false,
            change_requesters: BTreeSet::new(),
            wildcard_or_unowned_allowed: config.unowned == UnownedPolicy::Allow,
        });
    }

    let author_lower = pr_author.to_ascii_lowercase();
    let mut by_layer: BTreeMap<usize, BTreeMap<String, String>> = BTreeMap::new();
    let mut author_is_owner = false;

    for grant in &ownership.grants {
        match &grant.owner {
            ResolvedOwner::Wildcard => {}
            ResolvedOwner::UnmappedEmail(_) => {}
            ResolvedOwner::User(login) => {
                if has_write(write_access, login) {
                    let lower = login.to_ascii_lowercase();
                    if lower == author_lower {
                        author_is_owner = true;
                    } else {
                        by_layer
                            .entry(grant.layer_index)
                            .or_default()
                            .entry(lower)
                            .or_insert_with(|| login.clone());
                    }
                } else {
                    let msg = format!(
                        "{}:{}: owner '@{}' has no write access and was ignored",
                        grant.owners_file, grant.line, login
                    );
                    if seen_warnings.insert(msg.clone()) {
                        warnings.push(msg);
                    }
                }
            }
            ResolvedOwner::Team { org, slug } => {
                let members = lookup_team(team_members, org, slug)?;
                for member in members {
                    if has_write(write_access, member) {
                        let lower = member.to_ascii_lowercase();
                        if lower == author_lower {
                            author_is_owner = true;
                        } else {
                            by_layer
                                .entry(grant.layer_index)
                                .or_default()
                                .entry(lower)
                                .or_insert_with(|| member.clone());
                        }
                    } else {
                        let msg = format!(
                            "{}:{}: team '@{}/{}' member '@{}' has no write access and was ignored",
                            grant.owners_file, grant.line, org, slug, member
                        );
                        if seen_warnings.insert(msg.clone()) {
                            warnings.push(msg);
                        }
                    }
                }
            }
        }
    }

    let mut direct_owners = BTreeSet::new();
    let mut parent_owners = BTreeSet::new();
    let mut layer_iter = by_layer.into_iter();
    if let Some((_, first_layer)) = layer_iter.next() {
        for (_, login) in first_layer {
            direct_owners.insert(login);
        }
        for (_, upper_layer) in layer_iter {
            for (_, login) in upper_layer {
                if !direct_owners.contains(&login) {
                    parent_owners.insert(login);
                }
            }
        }
    }

    let mut direct_approvers = BTreeSet::new();
    let mut parent_approvers = BTreeSet::new();
    let mut change_requesters = BTreeSet::new();

    for owner in &direct_owners {
        let lower = owner.to_ascii_lowercase();
        if let Some(review) = latest_reviews.get(&lower) {
            if review.has_write_access {
                match review.decision {
                    ReviewDecision::Approved => {
                        if review
                            .files_at_commit
                            .as_ref()
                            .is_some_and(|files| files.contains(path))
                        {
                            direct_approvers.insert(review.reviewer_display.clone());
                        }
                    }
                    ReviewDecision::ChangesRequested => {
                        change_requesters.insert(review.reviewer_display.clone());
                    }
                    _ => {}
                }
            }
        }
    }

    for owner in &parent_owners {
        let lower = owner.to_ascii_lowercase();
        if let Some(review) = latest_reviews.get(&lower) {
            if review.has_write_access {
                match review.decision {
                    ReviewDecision::Approved => {
                        if review
                            .files_at_commit
                            .as_ref()
                            .is_some_and(|files| files.contains(path))
                        {
                            parent_approvers.insert(review.reviewer_display.clone());
                        }
                    }
                    ReviewDecision::ChangesRequested => {
                        change_requesters.insert(review.reviewer_display.clone());
                    }
                    _ => {}
                }
            }
        }
    }

    let author_can_approve = self_approval_allowed && author_is_owner;
    let mut author_approved = false;

    let state = if !direct_approvers.is_empty() {
        if author_can_approve {
            author_approved = true;
        }
        FileState::ApprovedDirect
    } else if author_can_approve && change_requesters.is_empty() {
        author_approved = true;
        FileState::ApprovedDirect
    } else if !parent_approvers.is_empty() {
        FileState::ApprovedParentOnly
    } else if !change_requesters.is_empty() {
        FileState::ChangesRequested
    } else {
        FileState::NeedsApproval
    };

    Ok(FileDecision {
        path: path.to_string(),
        state,
        direct_owners,
        parent_owners,
        direct_approvers,
        parent_approvers,
        author_approved,
        change_requesters,
        wildcard_or_unowned_allowed: false,
    })
}

fn check_noparent_health<R: FileReader>(
    resolver: &mut OwnershipResolver<'_, R>,
    ownership: &FileOwnership,
    owners_file: &str,
    line: Option<usize>,
    per_file: bool,
    team_members: &BTreeMap<String, Vec<String>>,
    write_access: &BTreeMap<String, bool>,
) -> Result<Option<String>, String> {
    let grants: Vec<_> = if per_file {
        ownership
            .grants
            .iter()
            .filter(|g| g.layer_index == 0)
            .cloned()
            .collect()
    } else {
        let (g, _) = resolver
            .resolve_file_only_global(owners_file)
            .map_err(|e| e.to_string())?;
        g
    };

    if let Some(count) = count_write_owners_for_grants(&grants, team_members, write_access)? {
        if count < 2 {
            let loc = match line {
                Some(l) => format!("{owners_file}:{l}"),
                None => owners_file.to_string(),
            };
            return Ok(Some(format!(
                "`{loc}` uses `set noparent` but currently has only {count} owner(s) with write access (at least 2 recommended)"
            )));
        }
    }
    Ok(None)
}

fn collapse_latest_reviews(reviews: &[ReviewInput]) -> BTreeMap<String, ActiveReview> {
    let mut map = BTreeMap::new();
    for r in reviews {
        match r.decision {
            ReviewDecision::Approved
            | ReviewDecision::ChangesRequested
            | ReviewDecision::Dismissed => {
                map.insert(
                    r.reviewer.to_ascii_lowercase(),
                    ActiveReview {
                        reviewer_display: r.reviewer.clone(),
                        decision: r.decision,
                        has_write_access: r.has_write_access,
                        files_at_commit: r.files_at_commit.clone(),
                    },
                );
            }
            ReviewDecision::Commented | ReviewDecision::Pending => {}
        }
    }
    map
}

fn lookup_team<'a>(
    team_members: &'a BTreeMap<String, Vec<String>>,
    org: &str,
    slug: &str,
) -> Result<&'a Vec<String>, String> {
    let key = format!("{}/{}", org.to_ascii_lowercase(), slug.to_ascii_lowercase());
    team_members.get(&key).ok_or_else(|| {
        format!("could not read members of GitHub team '@{org}/{slug}'; ensure the token has organization Members: read permission")
    })
}

fn has_write(write_access: &BTreeMap<String, bool>, login: &str) -> bool {
    write_access
        .get(&login.to_ascii_lowercase())
        .copied()
        .unwrap_or(false)
}

#[cfg(test)]
#[path = "verdict_test.rs"]
mod tests;
