use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::thread;

use anyhow::{bail, Context, Result};
use clap::Args;
use serde::Deserialize;

use crate::core::config::{Config, ResolvedOwner};
use crate::core::owners_file::{self, is_valid_owners_filename};
use crate::core::ownership::{
    ancestor_dirs, resolve_import_path, FileOwnership, FileRead, FileReader, OwnershipResolver,
};
use crate::core::verdict::{
    count_write_owners_for_grants, evaluate, EvaluateInput, OverallStatus, ReviewDecision,
    ReviewInput,
};
use crate::git::{validate_git_arg, validate_sha, BareRepo, GitTreeReader};
use crate::github::{ActivityError, ActivityEvent, GhReview, GitHubClient, PullRequest};
use crate::report::{
    format_error_comment, format_verdict_comment, status_description, COMMENT_MARKER,
};

#[derive(Args)]
pub struct CheckArgs {
    /// Repository in `owner/name` format.
    #[arg(long)]
    pub repo: Option<String>,
    /// Pull request number.
    #[arg(long)]
    pub pr: Option<u64>,
    /// GitHub API token (falls back to GITHUB_TOKEN).
    #[arg(long)]
    pub token: Option<String>,
    /// Commit status context name.
    #[arg(long, default_value = "codeowned")]
    pub status_name: String,
    /// Post commit status checks to GitHub.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub post_status: bool,
    /// Evaluate locally and print verdict and comment without modifying GitHub.
    #[arg(long)]
    pub dry_run: bool,
    /// Override GitHub event name (defaults to GITHUB_EVENT_NAME).
    #[arg(long)]
    pub event_name: Option<String>,
    /// Override GitHub event JSON path (defaults to GITHUB_EVENT_PATH).
    #[arg(long)]
    pub event_path: Option<String>,
}

#[derive(Deserialize)]
struct PrEventPayload {
    repository: Option<EventRepo>,
    pull_request: Option<EventPr>,
    workflow_run: Option<EventWorkflowRun>,
}

#[derive(Deserialize)]
struct EventRepo {
    full_name: String,
}

#[derive(Deserialize)]
struct EventPr {
    number: u64,
}

#[derive(Deserialize)]
struct EventWorkflowRun {
    head_branch: Option<String>,
    head_sha: String,
    head_repository: Option<EventRepo>,
    #[serde(default)]
    pull_requests: Vec<EventPr>,
}

struct TargetPr {
    repo: String,
    pr_number: u64,
}

pub fn run(args: CheckArgs) -> Result<ExitCode> {
    let token = args
        .token
        .clone()
        .or_else(|| std::env::var("GITHUB_TOKEN").ok())
        .unwrap_or_default();
    if token.is_empty() && !args.dry_run {
        bail!("missing GitHub token (pass --token or set GITHUB_TOKEN)");
    }

    let gh = GitHubClient::new(std::env::var("GITHUB_API_URL").ok(), token.clone());

    let Some(target) = resolve_target_pr(&args, &gh)? else {
        println!("skipping: no open pull request found for event");
        write_github_output("verdict", "skipped")?;
        return Ok(ExitCode::SUCCESS);
    };

    let pr = gh.get_pr(&target.repo, target.pr_number)?;
    validate_git_arg(&pr.base.ref_name, "base branch")?;
    validate_sha(&pr.head.sha)?;
    validate_sha(&pr.base.sha)?;

    let branch = gh.get_branch(&target.repo, &pr.base.ref_name)?;
    validate_sha(&branch.commit.sha)?;

    if !branch.protected {
        println!(
            "skipping PR #{}: base branch '{}' is not protected",
            pr.number, pr.base.ref_name
        );
        write_github_output("verdict", "skipped")?;
        return Ok(ExitCode::SUCCESS);
    }

    if args.post_status && !args.dry_run {
        gh.post_status(
            &target.repo,
            &pr.head.sha,
            "pending",
            &args.status_name,
            "Checking code owner approvals",
        )?;
    }

    match run_check_inner(&args, &gh, &target.repo, &pr, &branch.commit.sha, &token) {
        Ok(outcome) => {
            if args.dry_run {
                println!("verdict={}", outcome.verdict_label);
                println!("{}", outcome.comment);
            } else {
                if args.post_status {
                    gh.post_status(
                        &target.repo,
                        &pr.head.sha,
                        outcome.status_state,
                        &args.status_name,
                        outcome.status_desc,
                    )?;
                }
                if !pr.draft {
                    if let Err(err) =
                        gh.upsert_comment(&target.repo, pr.number, COMMENT_MARKER, &outcome.comment)
                    {
                        eprintln!("warning: failed to post PR comment: {err:#}");
                    }
                    if !outcome.new_review_requests.is_empty() {
                        if let Err(err) = gh.request_reviewers(
                            &target.repo,
                            pr.number,
                            &outcome.new_review_requests,
                        ) {
                            eprintln!("warning: failed to request reviewers: {err:#}");
                        }
                    }
                }
            }
            write_github_output("verdict", outcome.verdict_label)?;
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => {
            let msg = format!("{err:#}");
            if args.dry_run {
                println!("verdict=error");
                println!("{}", format_error_comment(&msg));
            } else {
                if args.post_status {
                    let _ = gh.post_status(
                        &target.repo,
                        &pr.head.sha,
                        "failure",
                        &args.status_name,
                        "Couldn't check ownership",
                    );
                }
                if !pr.draft {
                    let err_comment = format_error_comment(&msg);
                    if let Err(c_err) =
                        gh.upsert_comment(&target.repo, pr.number, COMMENT_MARKER, &err_comment)
                    {
                        eprintln!("warning: failed to post error comment: {c_err:#}");
                    }
                }
            }
            let _ = write_github_output("verdict", "error");
            Err(err)
        }
    }
}

struct CheckOutcome {
    verdict_label: &'static str,
    status_state: &'static str,
    status_desc: &'static str,
    comment: String,
    new_review_requests: Vec<String>,
}

fn run_check_inner(
    _args: &CheckArgs,
    gh: &GitHubClient,
    repo: &str,
    pr: &PullRequest,
    base_tip_sha: &str,
    token: &str,
) -> Result<CheckOutcome> {
    let base_clone_url = clone_url_for(gh, pr.base.repo.as_ref(), repo)?;
    let head_clone_url = match &pr.head.repo {
        Some(r) => clone_url_for(gh, Some(r), &r.full_name)?,
        None => base_clone_url.clone(),
    };

    let (pr_merge_base, reviews, pr_commits) = thread::scope(|s| {
        let mb_h = s.spawn(|| gh.compare_merge_base(repo, base_tip_sha, &pr.head.sha));
        let rev_h = s.spawn(|| gh.list_reviews(repo, pr.number));
        let com_h = s.spawn(|| gh.list_pr_commits(repo, pr.number));

        let mb = mb_h
            .join()
            .map_err(|_| anyhow::anyhow!("compare thread panicked"))??
            .context("could not compute merge base for PR head")?;
        let revs = rev_h
            .join()
            .map_err(|_| anyhow::anyhow!("reviews thread panicked"))??;
        let coms = com_h
            .join()
            .map_err(|_| anyhow::anyhow!("commits thread panicked"))??;
        Ok::<_, anyhow::Error>((mb, revs, coms))
    })?;

    validate_sha(&pr_merge_base)?;

    let bare = BareRepo::init(token)?;
    if head_clone_url == base_clone_url {
        bare.fetch_commits(
            &base_clone_url,
            &[base_tip_sha, &pr_merge_base, &pr.head.sha],
        )?;
    } else {
        bare.fetch_commits(&base_clone_url, &[base_tip_sha, &pr_merge_base])?;
        bare.fetch_commits(&head_clone_url, &[&pr.head.sha])?;
    }

    let changed_files = bare.diff_tree(&pr_merge_base, &pr.head.sha)?;

    let base_reader = GitTreeReader::new(&bare, &base_clone_url, base_tip_sha)?;
    let base_config = load_config_from_reader(&base_reader, true)?;

    // Batch-fetch all candidate OWNERS files along changed file ancestors and restrictions.
    let mut prefetch_paths: Vec<String> = Vec::new();
    for file in &changed_files {
        for dir in ancestor_dirs(file) {
            if dir.is_empty() {
                prefetch_paths.push("OWNERS".to_string());
            } else {
                prefetch_paths.push(format!("{dir}/OWNERS"));
            }
        }
    }
    for r in &base_config.restricted {
        prefetch_paths.push(r.owners_path.clone());
    }
    base_reader
        .prefetch(&prefetch_paths)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    // Resolve ownership graph from base branch once; this also loads and validates imports.
    let mut resolver = OwnershipResolver::new(&base_reader, &base_config);
    let mut resolved_ownerships: Vec<FileOwnership> = Vec::with_capacity(changed_files.len());
    for path in &changed_files {
        resolved_ownerships.push(resolver.resolve(path).map_err(|e| anyhow::anyhow!("{e}"))?);
    }

    // Validate PR-head edits to `owners.toml` and any `OWNERS` / imported files.
    let head_reader = GitTreeReader::new(&bare, &head_clone_url, &pr.head.sha)?;
    let head_owners_edits =
        validate_head_ownership_changes(&bare, &head_reader, &changed_files, &base_config)?;

    // Collect every team and user login needed for permission / membership lookups.
    let mut teams_needed: BTreeSet<(String, String)> = BTreeSet::new();
    let mut users_needed: BTreeSet<String> = BTreeSet::new();
    for fo in &resolved_ownerships {
        collect_owners_from_grants(&fo.grants, &mut teams_needed, &mut users_needed);
    }
    for edit in &head_owners_edits {
        collect_owners_from_grants(&edit.grants, &mut teams_needed, &mut users_needed);
    }
    for r in &reviews {
        if let Some(u) = &r.user {
            users_needed.insert(u.login.clone());
        }
    }

    // Identify distinct approval commits whose trees we need to diff.
    let approval_commits: BTreeSet<String> = reviews
        .iter()
        .filter(|r| r.decision() == Some(ReviewDecision::Approved))
        .filter_map(|r| r.commit_id.clone())
        .filter(|sha| sha != &pr.head.sha && validate_sha(sha).is_ok())
        .collect();

    // Fetch teams, activity, and approval-commit merge bases in parallel.
    let (team_members, activity_result, approval_merge_bases) = thread::scope(|s| {
        let team_handles: Vec<_> = teams_needed
            .iter()
            .map(|(org, slug)| {
                let org = org.clone();
                let slug = slug.clone();
                s.spawn(move || {
                    let members = gh.list_team_members(&org, &slug)?;
                    Ok::<_, anyhow::Error>((org, slug, members))
                })
            })
            .collect();

        let activity_handle = s.spawn(|| {
            if !base_config.self_approval {
                return Ok((false, None));
            }
            let Some(head_repo) = &pr.head.repo else {
                return Ok((
                    false,
                    Some("head repository is unavailable; cannot verify who pushed".to_string()),
                ));
            };
            match gh.list_branch_activity(&head_repo.full_name, &pr.head.ref_name) {
                Ok(events) => Ok(verify_all_pushers(
                    &events,
                    &pr_commits,
                    &pr.head.sha,
                    &pr.user.login,
                    &base_config,
                )),
                Err(ActivityError::Unreadable(reason)) => Ok((
                    false,
                    Some(format!("could not read branch push activity ({reason})")),
                )),
                Err(ActivityError::Other(err)) => Err(err),
            }
        });

        let mb_handles: Vec<_> = approval_commits
            .iter()
            .map(|sha| {
                let sha = sha.clone();
                s.spawn(move || {
                    let mb = gh
                        .compare_merge_base(repo, base_tip_sha, &sha)
                        .ok()
                        .flatten();
                    (sha, mb)
                })
            })
            .collect();

        let mut teams_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for h in team_handles {
            let (org, slug, members) = h
                .join()
                .map_err(|_| anyhow::anyhow!("team thread panicked"))??;
            teams_map.insert(
                format!("{}/{}", org.to_ascii_lowercase(), slug.to_ascii_lowercase()),
                members,
            );
        }

        let act = activity_handle
            .join()
            .map_err(|_| anyhow::anyhow!("activity thread panicked"))??;

        let mut mbs = HashMap::new();
        for h in mb_handles {
            let (sha, mb) = h
                .join()
                .map_err(|_| anyhow::anyhow!("compare thread panicked"))?;
            mbs.insert(sha, mb);
        }

        Ok::<_, anyhow::Error>((teams_map, act, mbs))
    })?;

    for members in team_members.values() {
        for m in members {
            users_needed.insert(m.clone());
        }
    }

    // Deduplicate user logins case-insensitively before querying write permissions.
    let mut unique_users_by_lower: BTreeMap<String, String> = BTreeMap::new();
    for u in users_needed {
        unique_users_by_lower
            .entry(u.to_ascii_lowercase())
            .or_insert(u);
    }

    let write_access: BTreeMap<String, bool> = thread::scope(|s| {
        let handles: Vec<_> = unique_users_by_lower
            .into_iter()
            .map(|(lower, display)| {
                s.spawn(move || {
                    let ok = gh.has_write_permission(repo, &display)?;
                    Ok::<_, anyhow::Error>((lower, ok))
                })
            })
            .collect();

        let mut map = BTreeMap::new();
        for h in handles {
            let (lower, ok) = h
                .join()
                .map_err(|_| anyhow::anyhow!("permission thread panicked"))??;
            map.insert(lower, ok);
        }
        Ok::<_, anyhow::Error>(map)
    })?;

    // Compute changed files at each approval commit.
    let mut commit_files: HashMap<String, Option<BTreeSet<String>>> = HashMap::new();
    commit_files.insert(
        pr.head.sha.clone(),
        Some(changed_files.iter().cloned().collect()),
    );
    for (commit_sha, mb_opt) in approval_merge_bases {
        let files = match mb_opt {
            Some(mb_sha) => {
                if validate_sha(&mb_sha).is_ok()
                    && bare
                        .fetch_commits(&head_clone_url, &[&commit_sha, &mb_sha])
                        .is_ok()
                {
                    bare.diff_tree(&mb_sha, &commit_sha)
                        .ok()
                        .map(|list| list.into_iter().collect())
                } else {
                    None
                }
            }
            None => None,
        };
        commit_files.insert(commit_sha, files);
    }

    let review_inputs = build_review_inputs(&reviews, &write_access, &commit_files);
    let (self_approval_allowed, self_approval_note) = activity_result;

    let mut verdict = evaluate(EvaluateInput {
        config: &base_config,
        reader: &base_reader,
        changed_files: &changed_files,
        pr_author: &pr.user.login,
        self_approval_allowed,
        self_approval_note,
        reviews: &review_inputs,
        team_members: &team_members,
        write_access: &write_access,
    })
    .map_err(|e| anyhow::anyhow!("{e}"))?;

    if base_reader.read_file("owners.toml").ok() == Some(FileRead::Missing) {
        verdict.warnings.push(
            "owners.toml is missing on base branch; using defaults (unowned = \"deny\")"
                .to_string(),
        );
    }

    // Enforce >= 2 write-access owners on any `set noparent` rule touched/added by the PR.
    for edit in &head_owners_edits {
        if let Some(count) =
            count_write_owners_for_grants(&edit.grants, &team_members, &write_access)
                .map_err(|e| anyhow::anyhow!("{e}"))?
        {
            if count < 2 {
                bail!(
                    "{}: `set noparent` must leave at least 2 owners with write access (found {count})",
                    edit.label
                );
            }
        }
    }

    // Re-read PR head and base to avoid reporting success on stale evaluation.
    let latest_pr = gh.get_pr(repo, pr.number)?;
    if latest_pr.head.sha != pr.head.sha
        || latest_pr.base.ref_name != pr.base.ref_name
        || latest_pr.base.sha != pr.base.sha
    {
        bail!(
            "PR #{} head or base changed during evaluation ({} -> {}); refusing to report stale result",
            pr.number,
            pr.head.sha,
            latest_pr.head.sha
        );
    }

    let already_requested: HashSet<String> = pr
        .requested_reviewers
        .iter()
        .map(|u| u.login.to_ascii_lowercase())
        .collect();
    let new_review_requests: Vec<String> = verdict
        .review_requests
        .iter()
        .filter(|u| !already_requested.contains(&u.to_ascii_lowercase()))
        .cloned()
        .collect();

    let comment = format_verdict_comment(&verdict, &pr.user.login);
    let status_desc = status_description(&verdict);
    let (verdict_label, status_state) = match verdict.status {
        OverallStatus::Approved | OverallStatus::ApprovedParentOnly => ("approved", "success"),
        OverallStatus::Waiting => ("waiting", "pending"),
    };

    Ok(CheckOutcome {
        verdict_label,
        status_state,
        status_desc,
        comment,
        new_review_requests,
    })
}

struct HeadNoParentCheck {
    label: String,
    grants: Vec<crate::core::ownership::OwnerGrant>,
}

fn validate_head_ownership_changes(
    bare: &BareRepo,
    head_reader: &GitTreeReader<'_>,
    changed_files: &[String],
    base_config: &Config,
) -> Result<Vec<HeadNoParentCheck>> {
    let touched_config = changed_files.iter().any(|p| p == "owners.toml");
    let touched_owners: Vec<String> = changed_files
        .iter()
        .filter(|p| is_valid_owners_filename(p))
        .cloned()
        .collect();

    if !touched_config && touched_owners.is_empty() {
        return Ok(Vec::new());
    }

    let head_config = if touched_config {
        load_config_from_reader(head_reader, false)?
    } else {
        base_config.clone()
    };

    let mut head_prefetch = Vec::new();
    for p in &touched_owners {
        head_prefetch.push(p.clone());
    }
    for r in &head_config.restricted {
        head_prefetch.push(r.owners_path.clone());
    }

    head_reader
        .prefetch(&head_prefetch)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let mut head_resolver = OwnershipResolver::new(head_reader, &head_config);
    let mut checks = Vec::new();
    let mut checked_deletions = false;

    for path in &touched_owners {
        match head_reader
            .read_file(path)
            .map_err(|e| anyhow::anyhow!("{e}"))?
        {
            FileRead::Missing => {
                // File was deleted; verify no remaining OWNERS file in the tree imports it.
                if !checked_deletions {
                    checked_deletions = true;
                    let tree_paths = bare.list_all_tree_paths(head_reader.commit_sha())?;
                    let owners_paths: Vec<String> = tree_paths
                        .into_iter()
                        .filter(|p| is_valid_owners_filename(p))
                        .collect();
                    head_reader
                        .prefetch(&owners_paths)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    for remaining in owners_paths {
                        if let FileRead::Found(text) = head_reader
                            .read_file(&remaining)
                            .map_err(|e| anyhow::anyhow!("{e}"))?
                        {
                            let parsed = owners_file::parse(&remaining, &text)?;
                            for imp in parsed
                                .imports
                                .iter()
                                .chain(parsed.per_file.iter().flat_map(|r| r.imports.iter()))
                            {
                                let target =
                                    resolve_import_path(&remaining, &imp.path).map_err(|m| {
                                        anyhow::anyhow!("{remaining}:{}: {m}", imp.line)
                                    })?;
                                if touched_owners.contains(&target)
                                    && matches!(
                                        head_reader.read_file(&target),
                                        Ok(FileRead::Missing)
                                    )
                                {
                                    bail!(
                                        "cannot delete '{target}': still imported by '{remaining}:{}'",
                                        imp.line
                                    );
                                }
                            }
                        }
                    }
                }
            }
            FileRead::NotRegularFile { kind } => {
                bail!("{path}: OWNERS file is a {kind}, expected a regular file");
            }
            FileRead::Found(text) => {
                let parsed = owners_file::parse(path, &text)?;
                if parsed.ignore_parent {
                    let (grants, _) = head_resolver
                        .resolve_file_only_global(path)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    checks.push(HeadNoParentCheck {
                        label: path.clone(),
                        grants,
                    });
                } else {
                    // Validate imports even when not `set noparent`.
                    let _ = head_resolver
                        .resolve_file_only_global(path)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                }

                let dir_prefix = match path.rsplit_once('/') {
                    Some((d, _)) => format!("{d}/"),
                    None => String::new(),
                };
                for rule in &parsed.per_file {
                    if rule.ignore_parent {
                        for g in &rule.globs {
                            let sample =
                                format!("{dir_prefix}{}", sample_path_for_glob(g.as_str()));
                            let fo = head_resolver
                                .resolve(&sample)
                                .map_err(|e| anyhow::anyhow!("{e}"))?;
                            let layer0: Vec<_> = fo
                                .grants
                                .into_iter()
                                .filter(|gr| gr.layer_index == 0)
                                .collect();
                            checks.push(HeadNoParentCheck {
                                label: format!("{path}:{}", rule.line),
                                grants: layer0,
                            });
                        }
                    } else if !rule.imports.is_empty() {
                        for g in &rule.globs {
                            let sample =
                                format!("{dir_prefix}{}", sample_path_for_glob(g.as_str()));
                            let _ = head_resolver
                                .resolve(&sample)
                                .map_err(|e| anyhow::anyhow!("{e}"))?;
                        }
                    }
                }
            }
        }
    }

    Ok(checks)
}

fn load_config_from_reader<R: FileReader>(reader: &R, allow_missing: bool) -> Result<Config> {
    match reader
        .read_file("owners.toml")
        .map_err(|e| anyhow::anyhow!("{e}"))?
    {
        FileRead::Found(text) => Config::parse(&text).map_err(|e| anyhow::anyhow!("{e}")),
        FileRead::Missing if allow_missing => Ok(Config::default()),
        FileRead::Missing => Ok(Config::default()),
        FileRead::NotRegularFile { kind } => {
            bail!("owners.toml is a {kind}, expected a regular file")
        }
    }
}

fn collect_owners_from_grants(
    grants: &[crate::core::ownership::OwnerGrant],
    teams: &mut BTreeSet<(String, String)>,
    users: &mut BTreeSet<String>,
) {
    for g in grants {
        match &g.owner {
            ResolvedOwner::User(login) => {
                users.insert(login.clone());
            }
            ResolvedOwner::Team { org, slug } => {
                teams.insert((org.clone(), slug.clone()));
            }
            ResolvedOwner::UnmappedEmail(_) | ResolvedOwner::Wildcard => {}
        }
    }
}

fn build_review_inputs(
    reviews: &[GhReview],
    write_access: &BTreeMap<String, bool>,
    commit_files: &HashMap<String, Option<BTreeSet<String>>>,
) -> Vec<ReviewInput> {
    let mut out = Vec::new();
    for r in reviews {
        let Some(decision) = r.decision() else {
            continue;
        };
        let Some(user) = &r.user else {
            continue;
        };
        let has_write_access = write_access
            .get(&user.login.to_ascii_lowercase())
            .copied()
            .unwrap_or(false);
        let files_at_commit = r
            .commit_id
            .as_ref()
            .and_then(|sha| commit_files.get(sha).cloned().flatten());
        out.push(ReviewInput {
            reviewer: user.login.clone(),
            decision,
            has_write_access,
            files_at_commit,
        });
    }
    out
}

fn verify_all_pushers(
    events: &[ActivityEvent],
    pr_commits: &[String],
    head_sha: &str,
    pr_author: &str,
    config: &Config,
) -> (bool, Option<String>) {
    let pr_commit_set: HashSet<&str> = pr_commits.iter().map(String::as_str).collect();
    let by_after: HashMap<&str, &ActivityEvent> =
        events.iter().map(|e| (e.after.as_str(), e)).collect();

    let mut cur = head_sha;
    let mut visited = HashSet::new();
    let mut saw_head = false;

    loop {
        if !visited.insert(cur) {
            return (
                false,
                Some("branch push activity contains a loop".to_string()),
            );
        }
        let Some(ev) = by_after.get(cur) else {
            if !saw_head || pr_commit_set.contains(cur) {
                return (
                    false,
                    Some("branch push activity does not account for all PR commits".to_string()),
                );
            }
            break;
        };
        saw_head = true;

        let Some(actor) = &ev.actor else {
            return (
                false,
                Some("a push to the PR branch has an unknown actor".to_string()),
            );
        };
        let is_author = actor.login.eq_ignore_ascii_case(pr_author);
        if !is_author && !config.is_trusted_pusher(&actor.login) {
            return (
                false,
                Some(format!(
                    "another user ({}) pushed to the PR branch",
                    actor.login
                )),
            );
        }

        if !pr_commit_set.contains(ev.before.as_str()) {
            break;
        }
        cur = ev.before.as_str();
    }

    (true, None)
}

fn resolve_target_pr(args: &CheckArgs, gh: &GitHubClient) -> Result<Option<TargetPr>> {
    if let (Some(repo), Some(pr)) = (&args.repo, args.pr) {
        return Ok(Some(TargetPr {
            repo: repo.clone(),
            pr_number: pr,
        }));
    }

    let event_name = args
        .event_name
        .clone()
        .or_else(|| std::env::var("GITHUB_EVENT_NAME").ok())
        .unwrap_or_default();
    let event_path = args
        .event_path
        .clone()
        .or_else(|| std::env::var("GITHUB_EVENT_PATH").ok())
        .context("missing --repo/--pr or GITHUB_EVENT_PATH")?;

    let raw = fs::read_to_string(&event_path)
        .with_context(|| format!("failed to read event payload {event_path}"))?;
    let payload: PrEventPayload =
        serde_json::from_str(&raw).context("failed to parse GitHub event payload")?;

    let repo = args
        .repo
        .clone()
        .or_else(|| payload.repository.map(|r| r.full_name))
        .or_else(|| std::env::var("GITHUB_REPOSITORY").ok())
        .context("missing repository name")?;

    match event_name.as_str() {
        "workflow_run" => {
            let wr = payload
                .workflow_run
                .context("workflow_run payload missing workflow_run object")?;
            if let Some(pr) = wr.pull_requests.first() {
                return Ok(Some(TargetPr {
                    repo,
                    pr_number: pr.number,
                }));
            }
            let head_repo = wr.head_repository.as_ref().map(|r| r.full_name.as_str());
            let pr = gh.find_open_pr_for_commit(
                &repo,
                head_repo,
                wr.head_branch.as_deref(),
                &wr.head_sha,
            )?;
            Ok(pr.map(|p| TargetPr {
                repo,
                pr_number: p.number,
            }))
        }
        _ => {
            let pr = payload
                .pull_request
                .context("event payload missing pull_request")?;
            Ok(Some(TargetPr {
                repo,
                pr_number: pr.number,
            }))
        }
    }
}

fn clone_url_for(
    gh: &GitHubClient,
    repo_obj: Option<&crate::github::GhRepo>,
    full_name: &str,
) -> Result<String> {
    if gh.is_default_github() {
        validate_git_arg(full_name, "repository name")?;
        return Ok(format!("https://github.com/{full_name}.git"));
    }
    if let Some(r) = repo_obj {
        validate_git_arg(&r.clone_url, "clone URL")?;
        return Ok(r.clone_url.clone());
    }
    bail!("missing clone_url for {full_name}")
}

fn sample_path_for_glob(glob: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = glob.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' if i + 1 < chars.len() => {
                out.push(chars[i + 1]);
                i += 2;
            }
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    out.push_str("a/b");
                    while i < chars.len() && chars[i] == '*' {
                        i += 1;
                    }
                } else {
                    out.push('x');
                    i += 1;
                }
            }
            '?' => {
                out.push('x');
                i += 1;
            }
            '{' => {
                // Pick the first alternative inside `{a,b}`.
                i += 1;
                let mut alt = String::new();
                let mut depth = 1usize;
                let mut took = false;
                while i < chars.len() && depth > 0 {
                    match chars[i] {
                        '{' => {
                            depth += 1;
                            if !took {
                                alt.push('{');
                            }
                        }
                        '}' => {
                            depth -= 1;
                            if depth > 0 && !took {
                                alt.push('}');
                            }
                        }
                        ',' if depth == 1 => {
                            took = true;
                        }
                        c if !took => alt.push(c),
                        _ => {}
                    }
                    i += 1;
                }
                out.push_str(&sample_path_for_glob(&alt));
            }
            '[' => {
                i += 1;
                let mut negate = false;
                if i < chars.len() && chars[i] == '!' {
                    negate = true;
                    i += 1;
                }
                let first = chars.get(i).copied().unwrap_or('x');
                while i < chars.len() && chars[i] != ']' {
                    i += 1;
                }
                if i < chars.len() {
                    i += 1;
                }
                out.push(if negate { 'z' } else { first });
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

fn write_github_output(key: &str, value: &str) -> Result<()> {
    let Ok(path) = std::env::var("GITHUB_OUTPUT") else {
        return Ok(());
    };
    if path.trim().is_empty() {
        return Ok(());
    }
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(Path::new(&path))
        .with_context(|| format!("failed to open GITHUB_OUTPUT at {path}"))?;
    writeln!(f, "{key}={value}")?;
    Ok(())
}
