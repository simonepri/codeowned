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
use crate::github::{GitHubClient, PullRequest};
use crate::report::{format_error_comment, format_verdict_comment, headline_text, COMMENT_MARKER};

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

struct Facts {
    changed_files: Vec<String>,
    base_files: OwnershipFiles,
    base_config: Config,
    head_files: Option<OwnershipFiles>,
    merge_base_files: Option<OwnershipFiles>,
    reviews: Vec<ReviewInput>,
    reviewed_logins: HashSet<String>,
    self_ok: bool,
    self_note: Option<String>,
    team_members: BTreeMap<String, Vec<String>>,
    write_access: HashSet<String>,
}

pub fn run(args: CheckArgs) -> Result<ExitCode> {
    let token = std::env::var("GITHUB_TOKEN").unwrap_or_default();
    if token.is_empty() && !args.dry_run {
        bail!("missing GITHUB_TOKEN environment variable");
    }
    let gh = GitHubClient::new(std::env::var("GITHUB_API_URL").ok(), token.clone());
    let targets = find_prs(&args, &gh)?;
    if targets.is_empty() {
        println!("skipping: no matching open pull request found");
        write_output("verdict", "skipped")?;
        return Ok(ExitCode::SUCCESS);
    }
    for (repo, pr) in targets {
        check_one_pr(&args, &gh, &repo, &pr, &token)?;
    }
    Ok(ExitCode::SUCCESS)
}

fn find_prs(args: &CheckArgs, gh: &GitHubClient) -> Result<Vec<(String, PullRequest)>> {
    if let (Some(repo), Some(num)) = (&args.repo, args.pr) {
        return Ok(vec![(repo.clone(), gh.get_pr(repo, num)?)]);
    }
    let ev_name = std::env::var("GITHUB_EVENT_NAME").unwrap_or_default();
    let ev_path =
        std::env::var("GITHUB_EVENT_PATH").context("missing --repo/--pr or GITHUB_EVENT_PATH")?;
    let payload: Value = serde_json::from_str(&fs::read_to_string(&ev_path)?)?;
    let repo = args
        .repo
        .as_deref()
        .or_else(|| payload["repository"]["full_name"].as_str())
        .map(str::to_string)
        .or_else(|| std::env::var("GITHUB_REPOSITORY").ok())
        .context("missing repository name")?;
    if ev_name == "workflow_run" {
        let wr = payload
            .get("workflow_run")
            .context("missing workflow_run")?;
        let head_owner = wr["head_repository"]["full_name"]
            .as_str()
            .and_then(|s| Some(s.split_once('/')?.0));
        let (Some(owner), Some(branch)) = (head_owner, wr["head_branch"].as_str()) else {
            return Ok(Vec::new());
        };
        let sha = wr["head_sha"]
            .as_str()
            .context("workflow_run missing head_sha")?;
        let prs = gh.find_open_prs_for_commit(&repo, owner, branch, sha)?;
        return Ok(prs.into_iter().map(|p| (repo.clone(), p)).collect());
    }
    let num = payload["pull_request"]["number"]
        .as_u64()
        .context("event payload missing pull_request")?;
    Ok(vec![(repo.clone(), gh.get_pr(&repo, num)?)])
}

fn check_one_pr(
    args: &CheckArgs,
    gh: &GitHubClient,
    repo: &str,
    pr: &PullRequest,
    token: &str,
) -> Result<()> {
    validate_git_arg(&pr.base.ref_name, "base branch")?;
    validate_sha(&pr.head.sha)?;
    validate_sha(&pr.base.sha)?;
    let (protected, base_tip) = gh.get_branch(repo, &pr.base.ref_name)?;
    validate_sha(&base_tip)?;
    if !protected {
        println!(
            "skipping PR #{}: base branch '{}' is not protected",
            pr.number, pr.base.ref_name
        );
        return write_output("verdict", "skipped");
    }
    if args.post_status && !args.dry_run {
        gh.post_status(
            repo,
            &pr.head.sha,
            "pending",
            &args.status_name,
            "Checking code owner approvals",
        )?;
    }
    match collect_facts(gh, repo, pr, &base_tip, token)
        .and_then(|f| Ok((decide(&f, &pr.user.login)?, f)))
    {
        Ok((verdict, facts)) => {
            let latest = gh.get_pr(repo, pr.number)?;
            if latest.head.sha != pr.head.sha || latest.base.ref_name != pr.base.ref_name {
                println!(
                    "skipping PR #{}: head or base branch changed during evaluation",
                    pr.number
                );
                return write_output("verdict", "skipped");
            }
            report_verdict(args, gh, repo, pr, &facts, &verdict)
        }
        Err(err) => {
            let msg = format!("{err:#}");
            if args.dry_run {
                println!("verdict=error\n{}", format_error_comment(&msg));
            } else {
                if args.post_status {
                    let _ = gh.post_status(
                        repo,
                        &pr.head.sha,
                        "error",
                        &args.status_name,
                        "Couldn't check ownership",
                    );
                }
                if !pr.draft {
                    let body = format_error_comment(&msg);
                    if let Err(e) = gh.upsert_comment(repo, pr.number, COMMENT_MARKER, &body) {
                        eprintln!("warning: failed to post error comment: {e:#}");
                    }
                }
            }
            let _ = write_output("verdict", "error");
            Err(err)
        }
    }
}

fn collect_facts(
    gh: &GitHubClient,
    repo: &str,
    pr: &PullRequest,
    base_tip: &str,
    token: &str,
) -> Result<Facts> {
    let remote = remote_url(repo)?;
    let (pr_mb, gh_reviews, write_access) = thread::scope(|s| {
        let mb = s.spawn(|| gh.compare_merge_base(repo, base_tip, &pr.head.sha));
        let rev = s.spawn(|| gh.list_reviews(repo, pr.number));
        let col = s.spawn(|| gh.list_write_collaborators(repo));
        let mb_sha = mb
            .join()
            .unwrap()?
            .context("could not compute PR merge base")?;
        Ok::<_, anyhow::Error>((mb_sha, rev.join().unwrap()?, col.join().unwrap()?))
    })?;
    validate_sha(&pr_mb)?;

    let bare = BareRepo::init(token)?;
    bare.fetch_commits(&remote, &[base_tip, &pr_mb, &pr.head.sha])?;
    let changed_files = bare.diff_tree(&pr_mb, &pr.head.sha)?;
    let base_files = bare.load_from_commit(&remote, base_tip)?;
    let base_config = parse_config(&base_files)?;

    let (merge_base_files, head_files) = if changed_files.iter().any(|p| is_ownership_path(p)) {
        (
            Some(bare.load_from_commit(&remote, &pr_mb)?),
            Some(bare.load_from_commit(&remote, &pr.head.sha)?),
        )
    } else {
        (None, None)
    };

    let mut teams = BTreeSet::new();
    let mut resolver = OwnershipResolver::new(&base_files, &base_config);
    for p in &changed_files {
        for g in &resolver.resolve(p)?.grants {
            if let ResolvedOwner::Team { org, slug } = &g.owner {
                teams.insert((org.clone(), slug.clone()));
            }
        }
    }
    if let Some(hf) = &head_files {
        for np in validate::inspect(hf, &parse_config(hf)?).noparent {
            for o in np.owners {
                if let ResolvedOwner::Team { org, slug } = o {
                    teams.insert((org, slug));
                }
            }
        }
    }

    let (mut app_shas, mut reviewed_logins) = (BTreeSet::new(), HashSet::new());
    for r in &gh_reviews {
        if let Some(u) = &r.user {
            reviewed_logins.insert(u.login.clone());
        }
        if r.decision() == Some(ReviewDecision::Approved) {
            if let Some(sha) = r.commit_id.as_deref() {
                if sha != pr.head.sha && validate_sha(sha).is_ok() {
                    app_shas.insert(sha);
                }
            }
        }
    }

    let (team_members, (self_ok, self_note), app_mbs) = thread::scope(|s| {
        let th: Vec<_> = teams
            .iter()
            .map(|(o, sl)| {
                s.spawn(move || Ok::<_, anyhow::Error>((o, sl, gh.list_team_members(o, sl)?)))
            })
            .collect();
        let ah = s.spawn(|| -> Result<(bool, Option<String>)> {
            if !base_config.self_approval {
                return Ok((false, None));
            }
            let Some(hrepo) = pr.head.repo.as_ref().and_then(|r| r["full_name"].as_str()) else {
                return Ok((
                    false,
                    Some("head repository is unavailable; cannot verify who pushed".into()),
                ));
            };
            gh.verify_branch_pushers(
                hrepo,
                &pr.head.ref_name,
                &pr.head.sha,
                &pr.user.login,
                &base_config,
            )
        });
        let mh: Vec<_> = app_shas
            .iter()
            .map(|&sha| {
                s.spawn(move || {
                    (
                        sha,
                        gh.compare_merge_base(repo, base_tip, sha).ok().flatten(),
                    )
                })
            })
            .collect();

        let mut tm = BTreeMap::new();
        for h in th {
            let (o, sl, members) = h.join().unwrap()?;
            tm.insert(format!("{o}/{sl}"), members);
        }
        let act = ah.join().unwrap()?;
        let mut mbs = Vec::new();
        for h in mh {
            mbs.push(h.join().unwrap());
        }
        Ok::<_, anyhow::Error>((tm, act, mbs))
    })?;

    let head_set: BTreeSet<String> = changed_files.iter().cloned().collect();
    let mut commit_files = HashMap::from([(pr.head.sha.as_str(), head_set)]);
    for (sha, mb_opt) in app_mbs {
        let Some(mb) = mb_opt else { continue };
        if validate_sha(&mb).is_ok() && bare.fetch_commits(&remote, &[sha, &mb]).is_ok() {
            if let Ok(list) = bare.diff_tree(&mb, sha) {
                commit_files.insert(sha, list.into_iter().collect());
            }
        }
    }

    let mut reviews = Vec::new();
    for r in &gh_reviews {
        let (Some(decision), Some(user)) = (r.decision(), &r.user) else {
            continue;
        };
        let files_at_commit = r
            .commit_id
            .as_deref()
            .and_then(|s| commit_files.get(s).cloned());
        reviews.push(ReviewInput {
            reviewer: user.login.clone(),
            decision,
            has_write_access: write_access.contains(&user.login),
            files_at_commit,
        });
    }

    Ok(Facts {
        changed_files,
        base_files,
        base_config,
        head_files,
        merge_base_files,
        reviews,
        reviewed_logins,
        self_ok,
        self_note,
        team_members,
        write_access,
    })
}

fn decide(facts: &Facts, pr_author: &str) -> Result<Verdict> {
    if let (Some(hf), Some(mbf)) = (&facts.head_files, &facts.merge_base_files) {
        let head_rpt = validate::inspect(hf, &parse_config(hf)?);
        let mb_rpt = validate::inspect(mbf, &parse_config(mbf)?);
        let mb_probs: HashSet<_> = mb_rpt
            .problems
            .iter()
            .map(|p| (&p.file, &p.message))
            .collect();
        if let Some(p) = head_rpt
            .problems
            .iter()
            .find(|p| !mb_probs.contains(&(&p.file, &p.message)))
        {
            bail!("{p}");
        }
        let mut mb_bad = HashSet::new();
        for np in &mb_rpt.noparent {
            if matches!(validate::count_write_owners(&np.owners, &facts.team_members, &facts.write_access), Ok(Some(c)) if c < 2)
            {
                mb_bad.insert((&np.file, &np.owners));
            }
        }
        for np in &head_rpt.noparent {
            if let Some(c) =
                validate::count_write_owners(&np.owners, &facts.team_members, &facts.write_access)?
            {
                if c < 2 && !mb_bad.contains(&(&np.file, &np.owners)) {
                    let loc = np
                        .line
                        .map_or_else(|| np.file.clone(), |l| format!("{}:{l}", np.file));
                    bail!("{loc}: `set noparent` must leave at least 2 owners with write access (found {c})");
                }
            }
        }
    }

    evaluate(EvaluateInput {
        config: &facts.base_config,
        files: &facts.base_files,
        changed_files: &facts.changed_files,
        pr_author,
        self_approval_allowed: facts.self_ok,
        self_approval_note: facts.self_note.clone(),
        reviews: &facts.reviews,
        team_members: &facts.team_members,
        write_access: &facts.write_access,
    })
}

fn report_verdict(
    args: &CheckArgs,
    gh: &GitHubClient,
    repo: &str,
    pr: &PullRequest,
    facts: &Facts,
    verdict: &Verdict,
) -> Result<()> {
    let (label, state) = match verdict.status {
        OverallStatus::Approved | OverallStatus::ApprovedParentOnly => ("approved", "success"),
        OverallStatus::Waiting => ("waiting", "pending"),
    };
    let (desc, comment) = (
        headline_text(verdict),
        format_verdict_comment(verdict, &pr.user.login),
    );
    if args.dry_run {
        println!("verdict={label}\n{comment}");
        return write_output("verdict", label);
    }
    if args.post_status {
        gh.post_status(repo, &pr.head.sha, state, &args.status_name, &desc)?;
    }
    if !pr.draft {
        if let Err(err) = gh.upsert_comment(repo, pr.number, COMMENT_MARKER, &comment) {
            eprintln!("warning: failed to post PR comment: {err:#}");
        }
        let mut skip_u: HashSet<&str> = facts.reviewed_logins.iter().map(String::as_str).collect();
        skip_u.extend(pr.requested_reviewers.iter().map(|u| u.login.as_str()));
        let u_reqs: Vec<_> = verdict
            .user_requests
            .iter()
            .filter(|u| !skip_u.contains(u.as_str()))
            .cloned()
            .collect();
        let skip_t: HashSet<&str> = pr.requested_teams.iter().map(|t| t.slug.as_str()).collect();
        let org_lc = repo.split_once('/').map(|(o, _)| o.to_ascii_lowercase());
        let mut t_reqs = Vec::new();
        for t in &verdict.team_requests {
            if let Some((org, slug)) = t.split_once('/') {
                if org_lc.as_deref() == Some(org) && !skip_t.contains(slug) {
                    t_reqs.push(slug.to_string());
                }
            }
        }
        if !u_reqs.is_empty() || !t_reqs.is_empty() {
            if let Err(err) = gh.request_reviewers(repo, pr.number, &u_reqs, &t_reqs) {
                eprintln!("warning: failed to request reviewers: {err:#}");
            }
        }
    }
    write_output("verdict", label)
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
