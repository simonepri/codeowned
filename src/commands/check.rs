use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::thread;

use anyhow::{bail, Context, Result};
use clap::Args;
use serde_json::Value;

use crate::core::config::{Config, ResolvedOwner};
use crate::core::files::{is_ownership_path, OwnershipFiles};
use crate::core::ownership::OwnershipResolver;
use crate::core::validate;
use crate::core::verdict::{
    evaluate, EvaluateInput, OverallStatus, ReviewDecision, ReviewInput, Verdict,
};
use crate::git::{remote_url, validate_git_arg, validate_sha, BareRepo};
use crate::github::{GhReview, GitHubClient, PullRequest};
use crate::report::{format_error_comment, format_verdict_comment, headline_text, COMMENT_MARKER};

/// CLI arguments for `codeowned check`.
#[derive(Args)]
pub struct CheckArgs {
    /// Repository in `owner/name` format.
    #[arg(long)]
    pub repo: Option<String>,
    /// Pull request number.
    #[arg(long)]
    pub pr: Option<u64>,
    /// Commit status context name.
    #[arg(long, default_value = "codeowned")]
    pub status_name: String,
    /// Post commit status checks to GitHub.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub post_status: bool,
    /// Evaluate locally and print verdict and comment without modifying GitHub.
    #[arg(long)]
    pub dry_run: bool,
}

struct PullRequestTarget {
    pull_request: PullRequest,
    base_tip_sha: String,
}

struct PullRequestFacts {
    changed_files: Vec<String>,
    base_files: OwnershipFiles,
    base_config: Config,
    head_files: Option<OwnershipFiles>,
    merge_base_files: Option<OwnershipFiles>,
    reviews: Vec<ReviewInput>,
    reviewed_logins: HashSet<String>,
    self_approval_allowed: bool,
    self_approval_note: Option<String>,
    team_members: BTreeMap<String, Vec<String>>,
    write_access: HashSet<String>,
}

enum EvaluatedPr {
    Skipped,
    Evaluated(Verdict),
    Failed(anyhow::Error),
}

struct BaseAnalysis {
    teams: BTreeSet<(String, String)>,
    author_might_own: bool,
}

struct ParallelLookups {
    team_members: BTreeMap<String, Vec<String>>,
    self_approval_allowed: bool,
    self_approval_note: Option<String>,
    approval_merge_bases: Vec<(String, Option<String>)>,
}

/// Evaluates all open protected-base PRs sharing the target head commit and posts one status.
pub fn run(args: CheckArgs) -> Result<ExitCode> {
    let token = std::env::var("GITHUB_TOKEN").unwrap_or_default();
    if token.is_empty() && !args.dry_run {
        bail!("missing GITHUB_TOKEN environment variable");
    }
    let client = GitHubClient::new(std::env::var("GITHUB_API_URL").ok(), token.clone());
    let (repo, head_sha, all_prs) = find_target_prs(&args, &client)?;
    if all_prs.is_empty() {
        println!("skipping: no matching open pull request found");
        write_output("verdict", "skipped")?;
        return Ok(ExitCode::SUCCESS);
    }

    let targets = filter_protected_prs(&client, &repo, all_prs)?;
    if targets.is_empty() {
        write_output("verdict", "skipped")?;
        return Ok(ExitCode::SUCCESS);
    }
    if args.post_status && !args.dry_run {
        let desc = "Checking code owner approvals";
        client.post_status(&repo, &head_sha, "pending", &args.status_name, desc)?;
    }

    let mut outcomes = Vec::with_capacity(targets.len());
    for target in &targets {
        outcomes.push(process_one_pr(&args, &client, &repo, target, &token));
    }
    publish_combined_status(&args, &client, &repo, &head_sha, outcomes)
}

fn find_target_prs(
    args: &CheckArgs,
    client: &GitHubClient,
) -> Result<(String, String, Vec<PullRequest>)> {
    let mut pr_map: BTreeMap<u64, PullRequest> = BTreeMap::new();
    let event = if let (Some(repo), Some(num)) = (&args.repo, args.pr) {
        let pr = client.get_pr(repo, num)?;
        let head_sha = pr.head.sha.clone();
        let head_ref = extract_head_owner_branch(&pr);
        pr_map.insert(pr.number, pr);
        EventTarget {
            repo: repo.clone(),
            head_sha,
            head_ref,
        }
    } else {
        read_event_targets(args, client, &mut pr_map)?
    };
    validate_sha(&event.head_sha)?;

    for pr in client.list_commit_prs(&event.repo, &event.head_sha)? {
        pr_map.entry(pr.number).or_insert(pr);
    }
    if let Some((head_owner, head_branch)) = event.head_ref {
        for pr in client.find_open_prs_for_commit(
            &event.repo,
            &head_owner,
            &head_branch,
            &event.head_sha,
        )? {
            pr_map.entry(pr.number).or_insert(pr);
        }
    }
    Ok((event.repo, event.head_sha, pr_map.into_values().collect()))
}

struct EventTarget {
    repo: String,
    head_sha: String,
    head_ref: Option<(String, String)>,
}

fn read_event_targets(
    args: &CheckArgs,
    client: &GitHubClient,
    pr_map: &mut BTreeMap<u64, PullRequest>,
) -> Result<EventTarget> {
    let event_name = std::env::var("GITHUB_EVENT_NAME").unwrap_or_default();
    let event_path =
        std::env::var("GITHUB_EVENT_PATH").context("missing --repo/--pr or GITHUB_EVENT_PATH")?;
    let payload: Value = serde_json::from_str(&fs::read_to_string(&event_path)?)?;
    let repo = args
        .repo
        .as_deref()
        .or_else(|| payload["repository"]["full_name"].as_str())
        .map(str::to_string)
        .or_else(|| std::env::var("GITHUB_REPOSITORY").ok())
        .context("missing repository name")?;

    if event_name == "workflow_run" {
        let workflow_run = payload
            .get("workflow_run")
            .context("missing workflow_run")?;
        let head_sha = workflow_run["head_sha"]
            .as_str()
            .context("workflow_run missing head_sha")?
            .to_string();
        let head_owner = workflow_run["head_repository"]["full_name"]
            .as_str()
            .and_then(|full| Some(full.split_once('/')?.0.to_string()));
        let head_branch = workflow_run["head_branch"].as_str().map(str::to_string);
        return Ok(EventTarget {
            repo,
            head_sha,
            head_ref: head_owner.zip(head_branch),
        });
    }

    let pr_number = payload["pull_request"]["number"]
        .as_u64()
        .context("event payload missing pull_request")?;
    let pr = client.get_pr(&repo, pr_number)?;
    let head_sha = pr.head.sha.clone();
    let head_ref = extract_head_owner_branch(&pr);
    pr_map.insert(pr.number, pr);
    Ok(EventTarget {
        repo,
        head_sha,
        head_ref,
    })
}

fn extract_head_owner_branch(pr: &PullRequest) -> Option<(String, String)> {
    let owner = pr
        .head
        .repo
        .as_ref()
        .and_then(|repo| repo["full_name"].as_str())
        .and_then(|full| Some(full.split_once('/')?.0.to_string()))?;
    Some((owner, pr.head.ref_name.clone()))
}

fn filter_protected_prs(
    client: &GitHubClient,
    repo: &str,
    prs: Vec<PullRequest>,
) -> Result<Vec<PullRequestTarget>> {
    let mut branch_cache: HashMap<String, (bool, String)> = HashMap::new();
    let mut targets = Vec::new();
    for pull_request in prs {
        validate_git_arg(&pull_request.base.ref_name, "base branch")?;
        validate_sha(&pull_request.head.sha)?;
        validate_sha(&pull_request.base.sha)?;
        let (protected, base_tip_sha) =
            if let Some(cached) = branch_cache.get(&pull_request.base.ref_name) {
                cached.clone()
            } else {
                let info = client.get_branch(repo, &pull_request.base.ref_name)?;
                validate_sha(&info.1)?;
                branch_cache.insert(pull_request.base.ref_name.clone(), info.clone());
                info
            };
        if !protected {
            println!(
                "skipping PR #{}: base branch '{}' is not protected",
                pull_request.number, pull_request.base.ref_name
            );
            continue;
        }
        targets.push(PullRequestTarget {
            pull_request,
            base_tip_sha,
        });
    }
    Ok(targets)
}

fn process_one_pr(
    args: &CheckArgs,
    client: &GitHubClient,
    repo: &str,
    target: &PullRequestTarget,
    token: &str,
) -> EvaluatedPr {
    let pr = &target.pull_request;
    let evaluation = collect_facts(client, repo, pr, &target.base_tip_sha, token)
        .and_then(|facts| Ok((decide(&facts, &pr.user.login)?, facts)));

    match evaluation {
        Ok((verdict, facts)) => match client.get_pr(repo, pr.number) {
            Ok(latest)
                if latest.head.sha != pr.head.sha || latest.base.ref_name != pr.base.ref_name =>
            {
                println!(
                    "skipping PR #{}: head or base branch changed during evaluation",
                    pr.number
                );
                EvaluatedPr::Skipped
            }
            Ok(_) => {
                if let Err(err) = notify_pr_verdict(args, client, repo, pr, &facts, &verdict) {
                    return handle_pr_error(args, client, repo, pr, err);
                }
                EvaluatedPr::Evaluated(verdict)
            }
            Err(err) => handle_pr_error(args, client, repo, pr, err),
        },
        Err(err) => handle_pr_error(args, client, repo, pr, err),
    }
}

fn handle_pr_error(
    args: &CheckArgs,
    client: &GitHubClient,
    repo: &str,
    pr: &PullRequest,
    err: anyhow::Error,
) -> EvaluatedPr {
    let msg = format!("{err:#}");
    if args.dry_run {
        println!("{}", format_error_comment(&msg));
    } else if !pr.draft {
        let body = format_error_comment(&msg);
        if let Err(comment_err) = client.upsert_comment(repo, pr.number, COMMENT_MARKER, &body) {
            eprintln!(
                "warning: failed to post error comment on PR #{}: {comment_err:#}",
                pr.number
            );
        }
    }
    EvaluatedPr::Failed(err)
}

fn collect_facts(
    client: &GitHubClient,
    repo: &str,
    pr: &PullRequest,
    base_tip_sha: &str,
    token: &str,
) -> Result<PullRequestFacts> {
    let remote = remote_url(repo)?;
    let (pr_merge_base, gh_reviews, write_access) =
        fetch_pr_metadata(client, repo, pr, base_tip_sha)?;
    validate_sha(&pr_merge_base)?;

    let bare = BareRepo::init(token)?;
    bare.fetch_commits(&remote, &[base_tip_sha, &pr_merge_base, &pr.head.sha])?;
    let changed_files = bare.diff_tree(&pr_merge_base, &pr.head.sha)?;
    let base_files = bare.load_from_commit(&remote, base_tip_sha)?;
    let base_config = parse_config(&base_files)?;

    let (merge_base_files, head_files) =
        load_touched_ownership_trees(&bare, &remote, &changed_files, &pr_merge_base, &pr.head.sha)?;

    let mut analysis =
        analyze_base_ownership(&base_files, &base_config, &changed_files, &pr.user.login)?;
    if let Some(head_tree) = &head_files {
        collect_head_noparent_teams(head_tree, &mut analysis.teams)?;
    }

    let (approval_shas, reviewed_logins) = partition_reviews(&gh_reviews, &pr.head.sha);
    let lookups = fetch_teams_activity_and_bases(
        client,
        repo,
        pr,
        base_tip_sha,
        &base_config,
        &analysis,
        &approval_shas,
    )?;

    let commit_files = diff_approval_commits(
        &bare,
        &remote,
        &pr.head.sha,
        &changed_files,
        lookups.approval_merge_bases,
    );
    let reviews = build_review_inputs(&gh_reviews, &write_access, &commit_files);

    Ok(PullRequestFacts {
        changed_files,
        base_files,
        base_config,
        head_files,
        merge_base_files,
        reviews,
        reviewed_logins,
        self_approval_allowed: lookups.self_approval_allowed,
        self_approval_note: lookups.self_approval_note,
        team_members: lookups.team_members,
        write_access,
    })
}

fn fetch_pr_metadata(
    client: &GitHubClient,
    repo: &str,
    pr: &PullRequest,
    base_tip_sha: &str,
) -> Result<(String, Vec<GhReview>, HashSet<String>)> {
    thread::scope(|scope| {
        let merge_base_handle =
            scope.spawn(|| client.compare_merge_base(repo, base_tip_sha, &pr.head.sha));
        let reviews_handle = scope.spawn(|| client.list_reviews(repo, pr.number));
        let collabs_handle = scope.spawn(|| client.list_write_collaborators(repo));

        let merge_base = merge_base_handle
            .join()
            .unwrap()?
            .context("could not compute PR merge base")?;
        let reviews = reviews_handle.join().unwrap()?;
        let write_access = collabs_handle.join().unwrap()?;
        Ok((merge_base, reviews, write_access))
    })
}

fn load_touched_ownership_trees(
    bare: &BareRepo,
    remote: &str,
    changed_files: &[String],
    merge_base_sha: &str,
    head_sha: &str,
) -> Result<(Option<OwnershipFiles>, Option<OwnershipFiles>)> {
    if !changed_files.iter().any(|path| is_ownership_path(path)) {
        return Ok((None, None));
    }
    let merge_base_files = bare.load_from_commit(remote, merge_base_sha)?;
    let head_files = bare.load_from_commit(remote, head_sha)?;
    Ok((Some(merge_base_files), Some(head_files)))
}

fn analyze_base_ownership(
    base_files: &OwnershipFiles,
    base_config: &Config,
    changed_files: &[String],
    pr_author: &str,
) -> Result<BaseAnalysis> {
    let mut teams = BTreeSet::new();
    let mut author_might_own = false;
    let mut resolver = OwnershipResolver::new(base_files, base_config);
    for path in changed_files {
        for grant in &resolver.resolve(path)?.grants {
            match &grant.owner {
                ResolvedOwner::Team { org, slug } => {
                    teams.insert((org.clone(), slug.clone()));
                    author_might_own = true;
                }
                ResolvedOwner::User(login) if login == pr_author => {
                    author_might_own = true;
                }
                _ => {}
            }
        }
    }
    Ok(BaseAnalysis {
        teams,
        author_might_own,
    })
}

fn collect_head_noparent_teams(
    head_files: &OwnershipFiles,
    teams: &mut BTreeSet<(String, String)>,
) -> Result<()> {
    for noparent_rule in validate::inspect(head_files, &parse_config(head_files)?).noparent {
        for owner in noparent_rule.owners {
            if let ResolvedOwner::Team { org, slug } = owner {
                teams.insert((org, slug));
            }
        }
    }
    Ok(())
}

fn partition_reviews<'a>(
    reviews: &'a [GhReview],
    head_sha: &str,
) -> (BTreeSet<&'a str>, HashSet<String>) {
    let mut approval_shas = BTreeSet::new();
    let mut reviewed_logins = HashSet::new();
    for review in reviews {
        if let Some(user) = &review.user {
            reviewed_logins.insert(user.login.clone());
        }
        if review.decision() == Some(ReviewDecision::Approved) {
            if let Some(sha) = review.commit_id.as_deref() {
                if sha != head_sha && validate_sha(sha).is_ok() {
                    approval_shas.insert(sha);
                }
            }
        }
    }
    (approval_shas, reviewed_logins)
}

fn fetch_teams_activity_and_bases(
    client: &GitHubClient,
    repo: &str,
    pr: &PullRequest,
    base_tip_sha: &str,
    base_config: &Config,
    analysis: &BaseAnalysis,
    approval_shas: &BTreeSet<&str>,
) -> Result<ParallelLookups> {
    thread::scope(|scope| {
        let team_handles: Vec<_> = analysis
            .teams
            .iter()
            .map(|(org, slug)| {
                scope.spawn(move || {
                    Ok::<_, anyhow::Error>((org, slug, client.list_team_members(org, slug)?))
                })
            })
            .collect();

        let activity_handle = scope.spawn(|| -> Result<(bool, Option<String>)> {
            if !base_config.self_approval || !analysis.author_might_own {
                return Ok((false, None));
            }
            let Some(head_repo) = pr.head.repo.as_ref().and_then(|r| r["full_name"].as_str())
            else {
                return Ok((
                    false,
                    Some("head repository is unavailable; cannot verify who pushed".into()),
                ));
            };
            client.verify_branch_pushers(
                head_repo,
                &pr.head.ref_name,
                &pr.head.sha,
                &pr.user.login,
                base_config,
            )
        });

        let merge_base_handles: Vec<_> = approval_shas
            .iter()
            .map(|&sha| {
                scope.spawn(move || {
                    (
                        sha.to_string(),
                        client
                            .compare_merge_base(repo, base_tip_sha, sha)
                            .ok()
                            .flatten(),
                    )
                })
            })
            .collect();

        let mut team_members = BTreeMap::new();
        for handle in team_handles {
            let (org, slug, members) = handle.join().unwrap()?;
            team_members.insert(format!("{org}/{slug}"), members);
        }
        let (self_approval_allowed, self_approval_note) = activity_handle.join().unwrap()?;
        let mut approval_merge_bases = Vec::new();
        for handle in merge_base_handles {
            approval_merge_bases.push(handle.join().unwrap());
        }
        Ok(ParallelLookups {
            team_members,
            self_approval_allowed,
            self_approval_note,
            approval_merge_bases,
        })
    })
}

fn diff_approval_commits(
    bare: &BareRepo,
    remote: &str,
    head_sha: &str,
    changed_files: &[String],
    approval_merge_bases: Vec<(String, Option<String>)>,
) -> HashMap<String, BTreeSet<String>> {
    let head_set: BTreeSet<String> = changed_files.iter().cloned().collect();
    let mut commit_files = HashMap::from([(head_sha.to_string(), head_set)]);
    for (commit_sha, merge_base_opt) in approval_merge_bases {
        let Some(merge_base) = merge_base_opt else {
            continue;
        };
        if validate_sha(&merge_base).is_ok()
            && bare
                .fetch_commits(remote, &[&commit_sha, &merge_base])
                .is_ok()
        {
            if let Ok(paths) = bare.diff_tree(&merge_base, &commit_sha) {
                commit_files.insert(commit_sha, paths.into_iter().collect());
            }
        }
    }
    commit_files
}

fn build_review_inputs(
    gh_reviews: &[GhReview],
    write_access: &HashSet<String>,
    commit_files: &HashMap<String, BTreeSet<String>>,
) -> Vec<ReviewInput> {
    let mut reviews = Vec::new();
    for review in gh_reviews {
        let (Some(decision), Some(user)) = (review.decision(), &review.user) else {
            continue;
        };
        let files_at_commit = review
            .commit_id
            .as_ref()
            .and_then(|sha| commit_files.get(sha).cloned());
        reviews.push(ReviewInput {
            reviewer: user.login.clone(),
            decision,
            has_write_access: write_access.contains(&user.login),
            files_at_commit,
        });
    }
    reviews
}

fn decide(facts: &PullRequestFacts, pr_author: &str) -> Result<Verdict> {
    if let (Some(head_files), Some(merge_base_files)) = (&facts.head_files, &facts.merge_base_files)
    {
        validate_head_changes(
            head_files,
            merge_base_files,
            &facts.team_members,
            &facts.write_access,
        )?;
    }

    evaluate(EvaluateInput {
        config: &facts.base_config,
        files: &facts.base_files,
        changed_files: &facts.changed_files,
        pr_author,
        self_approval_allowed: facts.self_approval_allowed,
        self_approval_note: facts.self_approval_note.clone(),
        reviews: &facts.reviews,
        team_members: &facts.team_members,
        write_access: &facts.write_access,
    })
}

fn validate_head_changes(
    head_files: &OwnershipFiles,
    merge_base_files: &OwnershipFiles,
    team_members: &BTreeMap<String, Vec<String>>,
    write_access: &HashSet<String>,
) -> Result<()> {
    let head_report = validate::inspect(head_files, &parse_config(head_files)?);
    let merge_base_report = validate::inspect(merge_base_files, &parse_config(merge_base_files)?);
    let base_problems: HashSet<_> = merge_base_report
        .problems
        .iter()
        .map(|prob| (&prob.file, &prob.message))
        .collect();
    if let Some(new_problem) = head_report
        .problems
        .iter()
        .find(|prob| !base_problems.contains(&(&prob.file, &prob.message)))
    {
        bail!("{new_problem}");
    }

    let mut base_bad_noparent = HashSet::new();
    for rule in &merge_base_report.noparent {
        if matches!(
            validate::count_write_owners(&rule.owners, team_members, write_access),
            Ok(Some(count)) if count < 2
        ) {
            base_bad_noparent.insert((&rule.file, &rule.owners));
        }
    }
    for rule in &head_report.noparent {
        if let Some(count) = validate::count_write_owners(&rule.owners, team_members, write_access)?
        {
            if count < 2 && !base_bad_noparent.contains(&(&rule.file, &rule.owners)) {
                let loc = rule
                    .line
                    .map_or_else(|| rule.file.clone(), |line| format!("{}:{line}", rule.file));
                bail!("{loc}: `set noparent` must leave at least 2 owners with write access (found {count})");
            }
        }
    }
    Ok(())
}

fn notify_pr_verdict(
    args: &CheckArgs,
    client: &GitHubClient,
    repo: &str,
    pr: &PullRequest,
    facts: &PullRequestFacts,
    verdict: &Verdict,
) -> Result<()> {
    let comment = format_verdict_comment(verdict, &pr.user.login);
    if args.dry_run {
        println!("{comment}");
        return Ok(());
    }
    if pr.draft {
        return Ok(());
    }
    if let Err(err) = client.upsert_comment(repo, pr.number, COMMENT_MARKER, &comment) {
        eprintln!("warning: failed to post PR comment: {err:#}");
    }

    let mut skip_users: HashSet<&str> = facts.reviewed_logins.iter().map(String::as_str).collect();
    skip_users.extend(
        pr.requested_reviewers
            .iter()
            .map(|user| user.login.as_str()),
    );
    let user_requests: Vec<String> = verdict
        .user_requests
        .iter()
        .filter(|login| !skip_users.contains(login.as_str()))
        .cloned()
        .collect();

    let skip_teams: HashSet<&str> = pr
        .requested_teams
        .iter()
        .map(|team| team.slug.as_str())
        .collect();
    let repo_org = repo
        .split_once('/')
        .map(|(org, _)| org.to_ascii_lowercase());
    let team_requests: Vec<String> = verdict
        .team_requests
        .iter()
        .filter_map(|team_key| {
            let (org, slug) = team_key.split_once('/')?;
            (repo_org.as_deref() == Some(org) && !skip_teams.contains(slug))
                .then(|| slug.to_string())
        })
        .collect();

    if !user_requests.is_empty() || !team_requests.is_empty() {
        if let Err(err) = client.request_reviewers(repo, pr.number, &user_requests, &team_requests)
        {
            eprintln!("warning: failed to request reviewers: {err:#}");
        }
    }
    Ok(())
}

fn publish_combined_status(
    args: &CheckArgs,
    client: &GitHubClient,
    repo: &str,
    head_sha: &str,
    outcomes: Vec<EvaluatedPr>,
) -> Result<ExitCode> {
    let mut first_error: Option<anyhow::Error> = None;
    let mut waiting_verdicts = Vec::new();
    let mut passed_verdicts = Vec::new();

    for outcome in outcomes {
        match outcome {
            EvaluatedPr::Skipped => {}
            EvaluatedPr::Failed(err) => {
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
            EvaluatedPr::Evaluated(verdict) => match verdict.status {
                OverallStatus::Waiting => waiting_verdicts.push(verdict),
                OverallStatus::Approved | OverallStatus::ApprovedParentOnly => {
                    passed_verdicts.push(verdict);
                }
            },
        }
    }

    if let Some(err) = first_error {
        if args.dry_run {
            println!("verdict=error");
        } else if args.post_status {
            let _ = client.post_status(
                repo,
                head_sha,
                "error",
                &args.status_name,
                "Couldn't check ownership",
            );
        }
        let _ = write_output("verdict", "error");
        return Err(err);
    }

    if waiting_verdicts.is_empty() && passed_verdicts.is_empty() {
        write_output("verdict", "skipped")?;
        return Ok(ExitCode::SUCCESS);
    }

    let (label, state, description) = if !waiting_verdicts.is_empty() {
        let desc = if waiting_verdicts.len() == 1 {
            headline_text(&waiting_verdicts[0])
        } else {
            format!(
                "Waiting on owner approval across {} pull requests",
                waiting_verdicts.len()
            )
        };
        ("waiting", "pending", desc)
    } else {
        let desc = if passed_verdicts.len() == 1 {
            headline_text(&passed_verdicts[0])
        } else {
            "Approved by owners".into()
        };
        ("approved", "success", desc)
    };

    if args.dry_run {
        println!("verdict={label}");
    } else if args.post_status {
        client.post_status(repo, head_sha, state, &args.status_name, &description)?;
    }
    write_output("verdict", label)?;
    Ok(ExitCode::SUCCESS)
}

fn parse_config(files: &OwnershipFiles) -> Result<Config> {
    match files.read_regular("owners.toml")? {
        Some(text) => Config::parse(text),
        None => Ok(Config::default()),
    }
}

fn write_output(key: &str, value: &str) -> Result<()> {
    if let Ok(path) = std::env::var("GITHUB_OUTPUT") {
        if !path.trim().is_empty() {
            writeln!(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(Path::new(&path))?,
                "{key}={value}"
            )?;
        }
    }
    Ok(())
}
