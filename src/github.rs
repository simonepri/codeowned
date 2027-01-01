use std::collections::HashSet;
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use ureq::Agent;

use crate::core::config::Config;
use crate::core::verdict::ReviewDecision;

fn deserialize_lc<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    String::deserialize(d).map(|s| s.to_ascii_lowercase())
}

#[derive(Clone)]
pub struct GitHubClient {
    api_url: String,
    token: String,
    agent: Agent,
}

#[derive(Debug, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    #[serde(default)]
    pub draft: bool,
    pub user: GhUser,
    pub head: GitRef,
    pub base: GitRef,
    #[serde(default)]
    pub requested_reviewers: Vec<GhUser>,
    #[serde(default)]
    pub requested_teams: Vec<GhTeam>,
}

#[derive(Debug, Deserialize)]
pub struct GhUser {
    #[serde(deserialize_with = "deserialize_lc")]
    pub login: String,
}

#[derive(Debug, Deserialize)]
pub struct GhTeam {
    #[serde(deserialize_with = "deserialize_lc")]
    pub slug: String,
}

#[derive(Debug, Deserialize)]
pub struct GitRef {
    #[serde(rename = "ref")]
    pub ref_name: String,
    pub sha: String,
    pub repo: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub struct GhReview {
    pub user: Option<GhUser>,
    pub state: String,
    pub commit_id: Option<String>,
}

impl GhReview {
    pub fn decision(&self) -> Option<ReviewDecision> {
        match self.state.as_str() {
            "APPROVED" => Some(ReviewDecision::Approved),
            "CHANGES_REQUESTED" => Some(ReviewDecision::ChangesRequested),
            "DISMISSED" => Some(ReviewDecision::Dismissed),
            "COMMENTED" => Some(ReviewDecision::Commented),
            _ => None,
        }
    }
}

impl GitHubClient {
    pub fn new(api_url: Option<String>, token: String) -> Self {
        let base = api_url
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "https://api.github.com".into());
        let cfg = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .build();
        Self {
            api_url: base.trim_end_matches('/').into(),
            token,
            agent: Agent::new_with_config(cfg),
        }
    }

    pub fn get_pr(&self, repo: &str, pr_number: u64) -> Result<PullRequest> {
        self.get(&format!("/repos/{repo}/pulls/{pr_number}"))
    }

    pub fn find_open_prs_for_commit(
        &self,
        repo: &str,
        owner: &str,
        branch: &str,
        sha: &str,
    ) -> Result<Vec<PullRequest>> {
        let head = format!("{}:{}", pct_encode(owner), pct_encode(branch));
        let mut prs: Vec<PullRequest> =
            self.get_all(&format!("/repos/{repo}/pulls?state=open&head={head}"))?;
        prs.retain(|p| p.head.sha == sha);
        Ok(prs)
    }

    pub fn get_branch(&self, repo: &str, branch: &str) -> Result<(bool, String)> {
        let v: Value = self.get(&format!("/repos/{repo}/branches/{}", pct_encode(branch)))?;
        let sha = v["commit"]["sha"]
            .as_str()
            .context("branch missing commit.sha")?
            .into();
        Ok((v["protected"].as_bool().unwrap_or(false), sha))
    }

    pub fn compare_merge_base(&self, repo: &str, base: &str, head: &str) -> Result<Option<String>> {
        let path = format!("/repos/{repo}/compare/{base}...{head}");
        let (st, _, body) = self.http("GET", &path, None)?;
        if st == 404 {
            return Ok(None);
        }
        check(st, &body, "compare")?;
        let v: Value = serde_json::from_str(&body)?;
        Ok(v["merge_base_commit"]["sha"].as_str().map(str::to_string))
    }

    pub fn list_reviews(&self, repo: &str, pr: u64) -> Result<Vec<GhReview>> {
        self.get_all(&format!("/repos/{repo}/pulls/{pr}/reviews"))
    }

    pub fn list_write_collaborators(&self, repo: &str) -> Result<HashSet<String>> {
        let users: Vec<GhUser> =
            self.get_all(&format!("/repos/{repo}/collaborators?permission=push"))?;
        Ok(users.into_iter().map(|u| u.login).collect())
    }

    pub fn list_team_members(&self, org: &str, slug: &str) -> Result<Vec<String>> {
        let path = format!(
            "/orgs/{}/teams/{}/members",
            pct_encode(org),
            pct_encode(slug)
        );
        let users: Vec<GhUser> = self
            .get_all(&path)
            .with_context(|| format!("team @{org}/{slug}"))?;
        Ok(users.into_iter().map(|u| u.login).collect())
    }

    /// Reads push activity newest-first until `branch_creation`, retrying ~5 s on lag.
    pub fn verify_branch_pushers(
        &self,
        head_repo: &str,
        branch: &str,
        head_sha: &str,
        pr_author: &str,
        cfg: &Config,
    ) -> Result<(bool, Option<String>)> {
        let delays = [500u64, 1000, 1000, 1000, 1500];
        let full_ref = format!("refs/heads/{branch}");
        let start = format!(
            "/repos/{head_repo}/activity?ref={}&per_page=100",
            pct_encode(&full_ref)
        );
        for (idx, delay) in delays.iter().enumerate() {
            let (mut items, mut next) = (Vec::new(), Some(start.clone()));
            while let Some(url) = next {
                let (st, link, body) = self.http("GET", &url, None)?;
                if matches!(st, 403 | 404 | 422) {
                    return Ok((
                        false,
                        Some(format!(
                            "could not read branch push activity (HTTP {st}: {body})"
                        )),
                    ));
                }
                check(st, &body, "activity")?;
                let page: Vec<Value> = serde_json::from_str(&body)?;
                next = if page.iter().any(|e| e["activity_type"] == "branch_creation") {
                    None
                } else {
                    link
                };
                items.extend(page);
            }
            if items.first().and_then(|e| e["after"].as_str()) == Some(head_sha)
                || idx + 1 == delays.len()
            {
                return Ok(check_push_events(&items, head_sha, pr_author, cfg));
            }
            thread::sleep(Duration::from_millis(*delay));
        }
        unreachable!()
    }

    pub fn post_status(
        &self,
        repo: &str,
        sha: &str,
        state: &str,
        ctx: &str,
        desc: &str,
    ) -> Result<()> {
        let payload = json!({ "state": state, "context": ctx, "description": desc }).to_string();
        let (st, _, resp) = self.http(
            "POST",
            &format!("/repos/{repo}/statuses/{sha}"),
            Some(&payload),
        )?;
        check(st, &resp, "post status")
    }

    pub fn upsert_comment(&self, repo: &str, pr: u64, marker: &str, body: &str) -> Result<()> {
        let me = self.get::<GhUser>("/user").ok().map(|u| u.login);
        let comments: Vec<Value> = self.get_all(&format!("/repos/{repo}/issues/{pr}/comments"))?;
        let payload = json!({ "body": body }).to_string();
        for c in comments.iter().rev() {
            if !c["body"].as_str().is_some_and(|b| b.contains(marker)) {
                continue;
            }
            let ours = match &me {
                Some(login) => c["user"]["login"]
                    .as_str()
                    .is_some_and(|l| l.eq_ignore_ascii_case(login)),
                None => !c["performed_via_github_app"].is_null(),
            };
            if ours {
                if let Some(id) = c["id"].as_u64() {
                    let path = format!("/repos/{repo}/issues/comments/{id}");
                    let (st, _, resp) = self.http("PATCH", &path, Some(&payload))?;
                    if st < 400 {
                        return Ok(());
                    }
                    if !matches!(st, 403 | 404) {
                        bail!("update PR comment ({st}): {resp}");
                    }
                }
            }
        }
        let path = format!("/repos/{repo}/issues/{pr}/comments");
        let (st, _, resp) = self.http("POST", &path, Some(&payload))?;
        check(st, &resp, "create comment")
    }

    pub fn request_reviewers(
        &self,
        repo: &str,
        pr: u64,
        users: &[String],
        teams: &[String],
    ) -> Result<()> {
        if users.is_empty() && teams.is_empty() {
            return Ok(());
        }
        let path = format!("/repos/{repo}/pulls/{pr}/requested_reviewers");
        let body = json!({ "reviewers": users, "team_reviewers": teams }).to_string();
        let (st, _, resp) = self.http("POST", &path, Some(&body))?;
        check(st, &resp, "request reviewers")
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let (st, _, body) = self.http("GET", path, None)?;
        check(st, &body, path)?;
        Ok(serde_json::from_str(&body)?)
    }

    fn get_all<T: DeserializeOwned>(&self, path: &str) -> Result<Vec<T>> {
        let sep = if path.contains('?') { '&' } else { '?' };
        let (mut next, mut items) = (Some(format!("{path}{sep}per_page=100")), Vec::new());
        while let Some(url) = next {
            let (st, link, body) = self.http("GET", &url, None)?;
            check(st, &body, path)?;
            items.extend(serde_json::from_str::<Vec<T>>(&body)?);
            next = link;
        }
        Ok(items)
    }

    fn http(
        &self,
        method: &str,
        target: &str,
        body: Option<&str>,
    ) -> Result<(u16, Option<String>, String)> {
        let url = if target.starts_with("http") {
            target.into()
        } else {
            format!("{}{target}", self.api_url)
        };
        for attempt in 1..=4 {
            let mut b = ureq::http::Request::builder()
                .method(method)
                .uri(&url)
                .header("Accept", "application/vnd.github+json")
                .header("User-Agent", "codeowned")
                .header("X-GitHub-Api-Version", "2022-11-28");
            if !self.token.is_empty() {
                b = b.header("Authorization", format!("Bearer {}", self.token));
            }
            let res = if let Some(json_str) = body {
                self.agent.run(
                    b.header("Content-Type", "application/json")
                        .body(json_str)?,
                )
            } else {
                self.agent.run(b.body(())?)
            };
            match res {
                Ok(mut resp) => {
                    let st = resp.status().as_u16();
                    let hdr = |n: &str| {
                        resp.headers()
                            .get(n)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string)
                    };
                    let link = parse_next_link(hdr("link").as_deref());
                    let wait = hdr("retry-after").and_then(|v| v.parse::<u64>().ok());
                    let rl0 = hdr("x-ratelimit-remaining").as_deref() == Some("0");
                    let text = resp.body_mut().read_to_string()?;
                    let sec = text.to_ascii_lowercase().contains("secondary rate limit");
                    let retry =
                        st >= 500 || st == 429 || (st == 403 && (wait.is_some() || rl0 || sec));
                    if retry && attempt <= 3 {
                        let d = wait
                            .map(|s| Duration::from_secs(s.min(5)))
                            .unwrap_or_else(|| Duration::from_millis(250 << (attempt - 1)));
                        thread::sleep(d);
                        continue;
                    }
                    return Ok((st, link, text));
                }
                Err(_) if attempt <= 3 => {
                    thread::sleep(Duration::from_millis(250 << (attempt - 1)))
                }
                Err(e) => return Err(e.into()),
            }
        }
        unreachable!()
    }
}

fn check_push_events(
    events: &[Value],
    head_sha: &str,
    pr_author: &str,
    cfg: &Config,
) -> (bool, Option<String>) {
    let Some(first) = events.first() else {
        return (false, Some("branch push activity is empty".into()));
    };
    if first["after"].as_str() != Some(head_sha) {
        return (
            false,
            Some("branch push activity does not match the PR head commit".into()),
        );
    }
    for ev in events {
        let Some(actor) = ev["actor"]["login"].as_str().map(str::to_ascii_lowercase) else {
            return (
                false,
                Some("a push to the PR branch has an unknown actor".into()),
            );
        };
        if actor != pr_author && !cfg.is_trusted_pusher(&actor) {
            return (
                false,
                Some(format!("another user ({actor}) pushed to the PR branch")),
            );
        }
        if ev["activity_type"].as_str() == Some("branch_creation") {
            return (true, None);
        }
    }
    (
        false,
        Some("branch push activity did not reach branch creation".into()),
    )
}

fn check(status: u16, body: &str, what: &str) -> Result<()> {
    if status >= 400 {
        bail!("GitHub API {what} failed ({status}): {body}");
    }
    Ok(())
}

fn parse_next_link(header: Option<&str>) -> Option<String> {
    for part in header?.split(',') {
        let mut segs = part.split(';');
        let url = segs.next()?.trim();
        if segs.any(|s| s.trim() == r#"rel="next""#) {
            return url.strip_prefix('<')?.strip_suffix('>').map(str::to_string);
        }
    }
    None
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
