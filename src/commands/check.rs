use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::thread;

use anyhow::{bail, Context, Result};
use clap::Args;
use serde_json::Value;

use crate::approvals::{build_review_inputs, find_reviewed_diffs, CurrentDiff, ReviewedDiff};
use crate::core::config::{Config, ResolvedOwner};
use crate::core::files::{is_ownership_path, OwnershipFiles};
use crate::core::ownership::OwnershipResolver;
use crate::core::validate;
use crate::core::verdict::{evaluate, EvaluateInput, OverallStatus, ReviewInput, Verdict};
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

enum Outcome {
    /// The PR changed while it was being checked. The newer event has its own run.
    Superseded,
    Decided(Box<PullRequestFacts>, Verdict),
    Failed(anyhow::Error),
}

/// The one result that all PRs with the same head commit share.
struct CombinedResult {
    verdict: &'static str,
    state: &'static str,
    description: String,
}

struct BaseAnalysis {
    teams: BTreeSet<(String, String)>,
    author_might_own: bool,
}

struct ParallelLookups {
    team_members: BTreeMap<String, Vec<String>>,
    self_approval_allowed: bool,
    self_approval_note: Option<String>,
    reviewed_diffs: Vec<Option<ReviewedDiff>>,
}

/// Evaluates all covered open PRs sharing the target head commit and posts one status.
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

    let targets = select_covered_prs(&client, &repo, all_prs)?;
    if targets.is_empty() {
        write_output("verdict", "skipped")?;
        return Ok(ExitCode::SUCCESS);
    }
    let outcomes = thread::scope(|scope| {
        let pending = scope.spawn(|| {
            if args.dry_run || !args.post_status {
                return Ok(());
            }
            let desc = "Checking code owner approvals";
            client.post_status(&repo, &head_sha, "pending", &args.status_name, desc)
        });
        let evaluations = targets
            .iter()
            .map(|target| evaluate_pr(&client, &repo, target, &token));
        let outcomes: Vec<Outcome> = evaluations.collect();
        // Wait, so that "pending" can't replace the result posted below.
        pending.join().unwrap()?;
        anyhow::Ok(outcomes)
    })?;
    if outcomes.iter().any(|o| matches!(o, Outcome::Superseded)) {
        println!("skipping: a pull request changed during evaluation");
        write_output("verdict", "skipped")?;
        return Ok(ExitCode::SUCCESS);
    }

    // The status comes first: merging depends on it, and comments may fail.
    let result = combine(&outcomes);
    if args.dry_run {
        println!("verdict={}", result.verdict);
    } else if args.post_status {
        let name = &args.status_name;
        client.post_status(&repo, &head_sha, result.state, name, &result.description)?;
    }
    write_output("verdict", result.verdict)?;
    write_output("head-sha", &head_sha)?;

    let mut first_error = None;
    for (target, outcome) in targets.iter().zip(outcomes) {
        report_outcome(&args, &client, &repo, &target.pull_request, &outcome);
        if let Outcome::Failed(err) = outcome {
            first_error.get_or_insert(err);
        }
    }
    first_error.map_or(Ok(ExitCode::SUCCESS), Err)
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

    let (repo, sha) = (&event.repo, &event.head_sha);
    let (by_commit, by_branch) = thread::scope(|scope| {
        let by_commit = scope.spawn(|| client.list_commit_prs(repo, sha));
        let by_branch = match &event.head_ref {
            Some((owner, branch)) => client.find_open_prs_for_commit(repo, owner, branch, sha),
            None => Ok(Vec::new()),
        };
        (by_commit.join().unwrap(), by_branch)
    });
    for pr in by_commit?.into_iter().chain(by_branch?) {
        pr_map.entry(pr.number).or_insert(pr);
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

/// Keeps the PRs into the default branch or into a protected branch listed in `branches`.
fn select_covered_prs(
    client: &GitHubClient,
    repo: &str,
    prs: Vec<PullRequest>,
) -> Result<Vec<PullRequestTarget>> {
    // `branches` always comes from the default branch, so a PR can't change what is checked.
    let mut default_config: Option<Config> = None;
    let mut branch_cache: HashMap<String, (bool, String)> = HashMap::new();
    let mut targets = Vec::new();
    for pull_request in prs {
        let (number, branch) = (pull_request.number, &pull_request.base.ref_name);
        validate_git_arg(branch, "base branch")?;
        validate_sha(&pull_request.head.sha)?;
        validate_sha(&pull_request.base.sha)?;

        let is_default = pull_request.targets_default_branch()?;
        if !is_default {
            if default_config.is_none() {
                let text = client.read_default_branch_file(repo, "owners.toml")?;
                default_config = Some(Config::parse(&text.unwrap_or_default())?);
            }
            if !default_config
                .as_ref()
                .is_some_and(|config| config.lists_branch(branch))
            {
                println!("skipping PR #{number}: '{branch}' is not in `branches` in owners.toml");
                continue;
            }
        }

        if !branch_cache.contains_key(branch) {
            branch_cache.insert(branch.clone(), client.get_branch(repo, branch)?);
        }
        let (protected, base_tip_sha) = branch_cache[branch].clone();
        validate_sha(&base_tip_sha)?;
        if !protected && !is_default {
            // Anyone who can push could create this branch with their own OWNERS files, and the
            // status would also count for a PR with the same commit into another branch.
            eprintln!("warning: skipping PR #{number}: branch '{branch}' is not protected");
            continue;
        }
        if !protected {
            eprintln!("warning: '{branch}' is not protected, so GitHub won't block merging");
        }
        targets.push(PullRequestTarget {
            pull_request,
            base_tip_sha,
        });
    }
    Ok(targets)
}

fn evaluate_pr(
    client: &GitHubClient,
    repo: &str,
    target: &PullRequestTarget,
    token: &str,
) -> Outcome {
    let pr = &target.pull_request;
    let evaluate = || {
        let facts = collect_facts(client, repo, pr, &target.base_tip_sha, token)?;
        let verdict = decide(&facts, &pr.user.login)?;
        Ok((facts, verdict))
    };
    let evaluation: Result<_> = evaluate();
    match client.get_pr(repo, pr.number) {
        Ok(latest)
            if latest.head.sha != pr.head.sha || latest.base.ref_name != pr.base.ref_name =>
        {
            Outcome::Superseded
        }
        Ok(_) => match evaluation {
            Ok((facts, verdict)) => Outcome::Decided(Box::new(facts), verdict),
            Err(err) => Outcome::Failed(err),
        },
        Err(err) => Outcome::Failed(err),
    }
}

/// Returns the worst result: a failure, then a PR that waits for approval, then success.
fn combine(outcomes: &[Outcome]) -> CombinedResult {
    if outcomes.iter().any(|o| matches!(o, Outcome::Failed(_))) {
        return CombinedResult {
            verdict: "error",
            state: "error",
            description: "Couldn't check ownership".into(),
        };
    }
    let verdicts = || {
        outcomes.iter().filter_map(|outcome| match outcome {
            Outcome::Decided(_, verdict) => Some(verdict),
            _ => None,
        })
    };
    if let Some(waiting) = verdicts().find(|v| v.status == OverallStatus::Waiting) {
        return CombinedResult {
            verdict: "waiting",
            state: "pending",
            description: headline_text(waiting),
        };
    }
    CombinedResult {
        verdict: "approved",
        state: "success",
        description: verdicts().next().map(headline_text).unwrap_or_default(),
    }
}

/// Comments and requests reviews. Failures here are warnings, since the verdict is already out.
fn report_outcome(
    args: &CheckArgs,
    client: &GitHubClient,
    repo: &str,
    pr: &PullRequest,
    outcome: &Outcome,
) {
    let comment = match outcome {
        Outcome::Superseded => return,
        Outcome::Decided(_, verdict) => format_verdict_comment(verdict, &pr.user.login),
        Outcome::Failed(err) => format_error_comment(&format!("{err:#}")),
    };
    if args.dry_run {
        println!("{comment}");
        return;
    }
    if pr.draft {
        return;
    }
    if let Err(err) = client.upsert_comment(repo, pr.number, COMMENT_MARKER, &comment) {
        eprintln!("warning: failed to comment on PR #{}: {err:#}", pr.number);
    }
    if let Outcome::Decided(facts, verdict) = outcome {
        if let Err(err) = request_reviews(client, repo, pr, facts, verdict) {
            eprintln!("warning: failed to request reviewers: {err:#}");
        }
    }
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
    let mut changed_files = bare.diff_tree(&pr_merge_base, &pr.head.sha)?;
    // A file that is already identical on the base branch needs no approval. In a stacked PR
    // these are the files of a lower PR that was squashed into the base branch.
    let differs_from_base = BTreeSet::from_iter(bare.diff_tree(base_tip_sha, &pr.head.sha)?);
    changed_files.retain(|path| differs_from_base.contains(path));
    let base_files = bare.load_from_commit(&remote, base_tip_sha)?;
    let base_config = parse_config(&base_files)?;

    let (merge_base_files, head_files) =
        load_touched_ownership_trees(&bare, &remote, &changed_files, &pr_merge_base, &pr.head.sha)?;

    let mut analysis =
        analyze_base_ownership(&base_files, &base_config, &changed_files, &pr.user.login)?;
    if let Some(head_tree) = &head_files {
        collect_head_noparent_teams(head_tree, &mut analysis.teams)?;
    }

    let current = CurrentDiff {
        base_tip: base_tip_sha,
        merge_base: &pr_merge_base,
        head: &pr.head.sha,
    };
    let lookups = run_lookups(
        client,
        repo,
        pr,
        &base_config,
        &analysis,
        &current,
        &gh_reviews,
    )?;
    let reviews = build_review_inputs(
        &bare,
        &remote,
        &current,
        &changed_files,
        &write_access,
        &gh_reviews,
        &lookups.reviewed_diffs,
    );
    let reviewers = gh_reviews.iter().filter_map(|review| review.user.as_ref());
    let reviewed_logins = reviewers.map(|user| user.login.clone()).collect();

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
        let mut grants = resolver.resolve(path)?.grants;
        if validate::is_folder_owners(path) {
            // Needed if the PR adds `set noparent` there.
            grants.extend(resolver.resolve_above(path)?.grants);
        }
        for grant in &grants {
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

fn run_lookups(
    client: &GitHubClient,
    repo: &str,
    pr: &PullRequest,
    base_config: &Config,
    analysis: &BaseAnalysis,
    current: &CurrentDiff<'_>,
    reviews: &[GhReview],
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

        let reviewed_diffs_handle =
            scope.spawn(|| find_reviewed_diffs(client, repo, pr, current, reviews));

        let mut team_members = BTreeMap::new();
        for handle in team_handles {
            let (org, slug, members) = handle.join().unwrap()?;
            team_members.insert(format!("{org}/{slug}"), members);
        }
        let (self_approval_allowed, self_approval_note) = activity_handle.join().unwrap()?;
        let reviewed_diffs = reviewed_diffs_handle.join().unwrap()?;
        Ok(ParallelLookups {
            team_members,
            self_approval_allowed,
            self_approval_note,
            reviewed_diffs,
        })
    })
}

fn decide(facts: &PullRequestFacts, pr_author: &str) -> Result<Verdict> {
    let mut added_noparent = BTreeSet::new();
    if let (Some(head_files), Some(merge_base_files)) = (&facts.head_files, &facts.merge_base_files)
    {
        validate_head_changes(
            head_files,
            merge_base_files,
            &facts.team_members,
            &facts.write_access,
        )?;
        added_noparent = find_added_noparent(facts, head_files, merge_base_files)?;
    }

    evaluate(EvaluateInput {
        config: &facts.base_config,
        files: &facts.base_files,
        changed_files: &facts.changed_files,
        added_noparent: &added_noparent,
        pr_author,
        self_approval_allowed: facts.self_approval_allowed,
        self_approval_note: facts.self_approval_note.clone(),
        reviews: &facts.reviews,
        team_members: &facts.team_members,
        write_access: &facts.write_access,
    })
}

/// Lists the `OWNERS` files where this PR adds `set noparent`.
fn find_added_noparent(
    facts: &PullRequestFacts,
    head_files: &OwnershipFiles,
    merge_base_files: &OwnershipFiles,
) -> Result<BTreeSet<String>> {
    let head = (head_files, &parse_config(head_files)?);
    let merge_base = (merge_base_files, &parse_config(merge_base_files)?);
    let base_tip = (&facts.base_files, &facts.base_config);
    // Not what the branch already had, nor what is on the base branch by now.
    let added =
        &validate::added_noparent(merge_base, head) & &validate::added_noparent(base_tip, head);
    if let Some(path) = added
        .iter()
        .find(|path| !facts.changed_files.contains(path))
    {
        bail!(
            "{path}: a file it includes adds `set noparent`; add it to {path} instead, so that owners from parent folders can approve it"
        );
    }
    Ok(added)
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

/// Requests the owners the verdict names, except people and teams that were already asked.
fn request_reviews(
    client: &GitHubClient,
    repo: &str,
    pr: &PullRequest,
    facts: &PullRequestFacts,
    verdict: &Verdict,
) -> Result<()> {
    let must_reapprove = |login: &String| {
        let mut files = verdict.files.iter();
        files.any(|file| file.outdated_approvers.contains(login))
    };
    let already_asked = |login: &String| {
        let requested = pr
            .requested_reviewers
            .iter()
            .any(|user| user.login == *login);
        // GitHub drops people from `requested_reviewers` once they review.
        requested || (facts.reviewed_logins.contains(login) && !must_reapprove(login))
    };
    let users: Vec<String> = verdict
        .user_requests
        .iter()
        .filter(|login| !already_asked(login))
        .cloned()
        .collect();

    // GitHub only accepts teams of the organization that owns the repository.
    let organization = repo.split('/').next().unwrap_or_default();
    let teams: Vec<String> = verdict
        .team_requests
        .iter()
        .filter_map(|team| team.split_once('/'))
        .filter(|(org, _)| org.eq_ignore_ascii_case(organization))
        .map(|(_, slug)| slug.to_string())
        .filter(|slug| !pr.requested_teams.iter().any(|team| team.slug == *slug))
        .collect();
    client.request_reviewers(repo, pr.number, &users, &teams)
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
