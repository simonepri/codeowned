//! Works out what each approval covers: the diff the reviewer saw, and what changed since then.
//!
//! This has to survive stacked PRs. When the lower PR merges, GitHub points the upper PR at a new
//! base branch, so the PR's current diff can contain files its reviewers never saw.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::thread;

use anyhow::{Context, Result};

use crate::core::verdict::{ReviewDecision, ReviewInput};
use crate::git::{validate_sha, BareRepo};
use crate::github::{BaseChange, GhReview, GitHubClient, PullRequest};

/// The commits that define what the PR changes right now.
pub struct CurrentDiff<'a> {
    pub base_tip: &'a str,
    pub merge_base: &'a str,
    pub head: &'a str,
}

/// The diff a reviewer saw: from `merge_base` to `commit`.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ReviewedDiff {
    merge_base: String,
    commit: String,
}

#[derive(Clone, Default)]
struct Coverage {
    files: BTreeSet<String>,
    changed_since: BTreeSet<String>,
}

/// Finds the diff behind each approval. `None` means it is unknown, so the approval won't count.
pub fn find_reviewed_diffs(
    client: &GitHubClient,
    repo: &str,
    pr: &PullRequest,
    current: &CurrentDiff<'_>,
    reviews: &[GhReview],
) -> Result<Vec<Option<ReviewedDiff>>> {
    let is_approval = |review: &GhReview| review.decision() == Some(ReviewDecision::Approved);
    if !reviews.iter().any(is_approval) {
        return Ok(vec![None; reviews.len()]);
    }
    let base_changes = client.list_base_changes(repo, pr.number)?;
    thread::scope(|scope| {
        let handles: Vec<_> = reviews
            .iter()
            .map(|review| {
                let base_changes = &base_changes;
                scope.spawn(move || {
                    if !is_approval(review) {
                        return None;
                    }
                    find_reviewed_diff(client, repo, pr, current, base_changes, review)
                        .inspect_err(|err| eprintln!("warning: an approval is ignored: {err:#}"))
                        .ok()
                })
            })
            .collect();
        Ok(handles.into_iter().map(|h| h.join().unwrap()).collect())
    })
}

fn find_reviewed_diff(
    client: &GitHubClient,
    repo: &str,
    pr: &PullRequest,
    current: &CurrentDiff<'_>,
    base_changes: &[BaseChange],
    review: &GhReview,
) -> Result<ReviewedDiff> {
    let commit = review.commit_id.clone().context("it has no commit")?;
    validate_sha(&commit)?;
    let base = base_when_reviewed(client, repo, pr, current, base_changes, review)?;
    let merge_base = if base == current.base_tip && commit == current.head {
        current.merge_base.to_string()
    } else {
        client
            .compare_merge_base(repo, &base, &commit)?
            .with_context(|| format!("commit {commit} is gone"))?
    };
    validate_sha(&merge_base)?;
    Ok(ReviewedDiff { merge_base, commit })
}

/// Returns the commit the base branch pointed to when the review was submitted.
fn base_when_reviewed(
    client: &GitHubClient,
    repo: &str,
    pr: &PullRequest,
    current: &CurrentDiff<'_>,
    base_changes: &[BaseChange],
    review: &GhReview,
) -> Result<String> {
    if base_changes.is_empty() {
        return Ok(current.base_tip.into());
    }
    let submitted_at = review.submitted_at.as_deref().context("it has no date")?;
    let next_change = base_changes
        .iter()
        .find(|change| change.at.as_str() >= submitted_at);
    match next_change {
        // The branches we check only move forward, so its tip gives the same merge base.
        None => Ok(current.base_tip.into()),
        Some(change) if change.previous == pr.base.ref_name => Ok(current.base_tip.into()),
        Some(change) => client
            .branch_commit_before(repo, &change.previous, submitted_at)?
            .with_context(|| format!("no push history for base branch '{}'", change.previous)),
    }
}

/// Combines reviews with the files each approval covers.
pub fn build_review_inputs(
    bare: &BareRepo,
    remote: &str,
    current: &CurrentDiff<'_>,
    changed_files: &[String],
    write_access: &HashSet<String>,
    reviews: &[GhReview],
    reviewed_diffs: &[Option<ReviewedDiff>],
) -> Vec<ReviewInput> {
    let mut known: HashMap<&ReviewedDiff, Option<Coverage>> = HashMap::new();
    let mut inputs = Vec::new();
    for (review, reviewed) in reviews.iter().zip(reviewed_diffs) {
        let (Some(decision), Some(user)) = (review.decision(), &review.user) else {
            continue;
        };
        let coverage = reviewed.as_ref().and_then(|reviewed| {
            known
                .entry(reviewed)
                .or_insert_with(|| {
                    measure_coverage(bare, remote, current, changed_files, reviewed)
                        .inspect_err(|err| eprintln!("warning: an approval is ignored: {err:#}"))
                        .ok()
                })
                .clone()
        });
        let changed_since = coverage.as_ref().map(|c| c.changed_since.clone());
        inputs.push(ReviewInput {
            reviewer: user.login.clone(),
            decision,
            has_write_access: write_access.contains(&user.login),
            files_at_commit: coverage.map(|c| c.files),
            changed_since: changed_since.unwrap_or_default(),
        });
    }
    inputs
}

fn measure_coverage(
    bare: &BareRepo,
    remote: &str,
    current: &CurrentDiff<'_>,
    changed_files: &[String],
    reviewed: &ReviewedDiff,
) -> Result<Coverage> {
    let ReviewedDiff { merge_base, commit } = reviewed;
    bare.fetch_commits(remote, &[commit, merge_base])?;
    let files = BTreeSet::from_iter(bare.diff_tree(merge_base, commit)?);

    // Only files that differ on either side of the diff can have a different change now.
    let mut candidates = BTreeSet::from_iter(bare.diff_tree(commit, current.head)?);
    candidates.extend(bare.diff_tree(merge_base, current.merge_base)?);
    candidates.retain(|path| files.contains(path) && changed_files.contains(path));

    let changed_since = if candidates.is_empty() || merge_base == current.merge_base {
        candidates
    } else {
        // The PR was rebased or has a new base branch. The approval stays for files where it
        // still makes the same change, either since it branched off or compared to the base tip.
        let paths: Vec<String> = candidates.into_iter().collect();
        let seen = bare.file_patches(remote, merge_base, commit, &paths)?;
        let now = bare.file_patches(remote, current.merge_base, current.head, &paths)?;
        let to_tip = bare.file_patches(remote, current.base_tip, current.head, &paths)?;
        let is_different = |path: &String| {
            let patch = seen.get(path);
            patch.is_none() || (patch != now.get(path) && patch != to_tip.get(path))
        };
        paths.into_iter().filter(is_different).collect()
    };
    Ok(Coverage {
        files,
        changed_since,
    })
}
