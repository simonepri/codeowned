use std::thread;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use ureq::Agent;

use crate::core::verdict::ReviewDecision;

const DEFAULT_API_URL: &str = "https://api.github.com";
const MAX_RETRIES: usize = 3;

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
}

#[derive(Debug, Deserialize)]
pub struct GhUser {
    pub login: String,
}

#[derive(Debug, Deserialize)]
pub struct GitRef {
    #[serde(rename = "ref")]
    pub ref_name: String,
    pub sha: String,
    pub repo: Option<GhRepo>,
}

#[derive(Debug, Deserialize)]
pub struct GhRepo {
    pub full_name: String,
    pub clone_url: String,
}

#[derive(Debug, Deserialize)]
pub struct BranchInfo {
    #[serde(default)]
    pub protected: bool,
    pub commit: CommitRef,
}

#[derive(Debug, Deserialize)]
pub struct CommitRef {
    pub sha: String,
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
            "PENDING" => Some(ReviewDecision::Pending),
            _ => None,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ActivityEvent {
    pub actor: Option<GhUser>,
    pub before: String,
    pub after: String,
    #[serde(default)]
    pub activity_type: String,
    #[serde(rename = "ref", default)]
    pub ref_name: String,
}

#[derive(Debug)]
pub enum ActivityError {
    Unreadable(String),
    Other(anyhow::Error),
}

#[derive(Debug, Deserialize)]
struct CompareResponse {
    merge_base_commit: CommitRef,
}

#[derive(Debug, Deserialize)]
struct PermissionResponse {
    permission: String,
}

#[derive(Debug, Deserialize)]
struct IssueComment {
    id: u64,
    body: String,
    user: Option<GhUser>,
    performed_via_github_app: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct PrCommit {
    sha: String,
}

#[derive(Debug, Serialize)]
struct StatusPayload<'a> {
    state: &'a str,
    context: &'a str,
    description: &'a str,
}

#[derive(Debug, Serialize)]
struct CommentPayload<'a> {
    body: &'a str,
}

#[derive(Debug, Serialize)]
struct ReviewRequestsPayload<'a> {
    reviewers: &'a [String],
}

struct HttpReply {
    status: u16,
    link: Option<String>,
    retry_after: Option<u64>,
    ratelimit_remaining: Option<String>,
    body: String,
}

impl GitHubClient {
    pub fn new(api_url: Option<String>, token: String) -> Self {
        let base = api_url
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_API_URL.to_string())
            .trim_end_matches('/')
            .to_string();
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .build();
        Self {
            api_url: base,
            token,
            agent: Agent::new_with_config(config),
        }
    }

    pub fn is_default_github(&self) -> bool {
        self.api_url == DEFAULT_API_URL
    }

    pub fn get_pr(&self, repo: &str, pr_number: u64) -> Result<PullRequest> {
        self.get_json(&format!("/repos/{repo}/pulls/{pr_number}"))
    }

    pub fn find_open_pr_for_commit(
        &self,
        base_repo: &str,
        head_repo: Option<&str>,
        head_branch: Option<&str>,
        head_sha: &str,
    ) -> Result<Option<PullRequest>> {
        if let (Some(h_repo), Some(h_branch)) = (head_repo, head_branch) {
            if let Some((owner, _)) = h_repo.split_once('/') {
                let head_param = format!("{}:{}", pct_encode(owner), pct_encode(h_branch));
                let prs: Vec<PullRequest> = self.get_paginated(&format!(
                    "/repos/{base_repo}/pulls?state=open&head={head_param}"
                ))?;
                if let Some(found) = prs.into_iter().find(|p| p.head.sha == head_sha) {
                    return Ok(Some(found));
                }
            }
        }
        let prs: Vec<PullRequest> =
            self.get_paginated(&format!("/repos/{base_repo}/pulls?state=open"))?;
        Ok(prs.into_iter().find(|p| p.head.sha == head_sha))
    }

    pub fn get_branch(&self, repo: &str, branch: &str) -> Result<BranchInfo> {
        self.get_json(&format!("/repos/{repo}/branches/{}", pct_encode(branch)))
    }

    pub fn compare_merge_base(&self, repo: &str, base: &str, head: &str) -> Result<Option<String>> {
        let url = format!("{}/repos/{repo}/compare/{base}...{head}", self.api_url);
        let reply = self.request_with_retry("GET", &url, None)?;
        if reply.status == 404 {
            return Ok(None);
        }
        if reply.status >= 400 {
            bail!("GitHub compare failed ({}): {}", reply.status, reply.body);
        }
        let resp: CompareResponse =
            serde_json::from_str(&reply.body).context("failed to parse compare response")?;
        Ok(Some(resp.merge_base_commit.sha))
    }

    pub fn list_reviews(&self, repo: &str, pr_number: u64) -> Result<Vec<GhReview>> {
        self.get_paginated(&format!("/repos/{repo}/pulls/{pr_number}/reviews"))
    }

    pub fn list_pr_commits(&self, repo: &str, pr_number: u64) -> Result<Vec<String>> {
        let commits: Vec<PrCommit> =
            self.get_paginated(&format!("/repos/{repo}/pulls/{pr_number}/commits"))?;
        Ok(commits.into_iter().map(|c| c.sha).collect())
    }

    pub fn list_branch_activity(
        &self,
        head_repo: &str,
        branch: &str,
    ) -> std::result::Result<Vec<ActivityEvent>, ActivityError> {
        let full_ref = format!("refs/heads/{branch}");
        let path = format!("/repos/{head_repo}/activity?ref={}", pct_encode(&full_ref));
        let mut items = Vec::new();
        let mut next_url = Some(self.with_per_page(&format!("{}{}", self.api_url, path)));

        while let Some(url) = next_url {
            let reply = self
                .request_with_retry("GET", &url, None)
                .map_err(ActivityError::Other)?;
            if reply.status == 403 || reply.status == 404 || reply.status == 422 {
                return Err(ActivityError::Unreadable(format!(
                    "HTTP {}: {}",
                    reply.status, reply.body
                )));
            }
            if reply.status >= 400 {
                return Err(ActivityError::Other(anyhow::anyhow!(
                    "GitHub activity API failed ({}): {}",
                    reply.status,
                    reply.body
                )));
            }
            let page: Vec<ActivityEvent> = serde_json::from_str(&reply.body)
                .context("failed to parse activity response")
                .map_err(ActivityError::Other)?;
            next_url = parse_next_link(reply.link.as_deref());
            items.extend(page);
        }
        Ok(items)
    }

    pub fn has_write_permission(&self, repo: &str, username: &str) -> Result<bool> {
        let url = format!(
            "{}/repos/{repo}/collaborators/{}/permission",
            self.api_url,
            pct_encode(username)
        );
        let reply = self.request_with_retry("GET", &url, None)?;
        if reply.status == 404 {
            return Ok(false);
        }
        if reply.status >= 400 {
            bail!(
                "failed to check permission for @{username} ({}): {}",
                reply.status,
                reply.body
            );
        }
        let resp: PermissionResponse =
            serde_json::from_str(&reply.body).context("failed to parse permission response")?;
        Ok(matches!(
            resp.permission.as_str(),
            "write" | "maintain" | "admin"
        ))
    }

    pub fn list_team_members(&self, org: &str, slug: &str) -> Result<Vec<String>> {
        let members: Vec<GhUser> = self
            .get_paginated(&format!(
                "/orgs/{}/teams/{}/members",
                pct_encode(org),
                pct_encode(slug)
            ))
            .with_context(|| format!("failed to list members of team @{org}/{slug}"))?;
        Ok(members.into_iter().map(|u| u.login).collect())
    }

    pub fn post_status(
        &self,
        repo: &str,
        sha: &str,
        state: &str,
        context: &str,
        description: &str,
    ) -> Result<()> {
        let url = format!("{}/repos/{repo}/statuses/{sha}", self.api_url);
        let body = serde_json::to_string(&StatusPayload {
            state,
            context,
            description,
        })?;
        let reply = self.request_with_retry("POST", &url, Some(&body))?;
        if reply.status >= 400 {
            bail!(
                "failed to post commit status ({}): {}",
                reply.status,
                reply.body
            );
        }
        Ok(())
    }

    pub fn upsert_comment(
        &self,
        repo: &str,
        pr_number: u64,
        marker: &str,
        body: &str,
    ) -> Result<()> {
        let token_login = self.get_current_user_login();
        let comments: Vec<IssueComment> =
            self.get_paginated(&format!("/repos/{repo}/issues/{pr_number}/comments"))?;

        // Identify our comment either by the token's `/user` login (PAT / user token) or, for
        // GitHub App installation tokens where `/user` is forbidden, by `performed_via_github_app`
        // plus verifying the PATCH succeeds.
        let mut candidates: Vec<&IssueComment> = comments
            .iter()
            .filter(|c| c.body.contains(marker))
            .filter(|c| match &token_login {
                Some(login) => c
                    .user
                    .as_ref()
                    .is_some_and(|u| u.login.eq_ignore_ascii_case(login)),
                None => c.performed_via_github_app.is_some(),
            })
            .collect();
        candidates.reverse();

        let payload = serde_json::to_string(&CommentPayload { body })?;
        for comment in candidates {
            let patch_url = format!(
                "{}/repos/{repo}/issues/comments/{}",
                self.api_url, comment.id
            );
            let reply = self.request_with_retry("PATCH", &patch_url, Some(&payload))?;
            if reply.status < 400 {
                return Ok(());
            }
            if reply.status != 403 && reply.status != 404 {
                bail!(
                    "failed to update PR comment ({}): {}",
                    reply.status,
                    reply.body
                );
            }
        }

        let post_url = format!("{}/repos/{repo}/issues/{pr_number}/comments", self.api_url);
        let reply = self.request_with_retry("POST", &post_url, Some(&payload))?;
        if reply.status >= 400 {
            bail!(
                "failed to create PR comment ({}): {}",
                reply.status,
                reply.body
            );
        }
        Ok(())
    }

    pub fn request_reviewers(
        &self,
        repo: &str,
        pr_number: u64,
        reviewers: &[String],
    ) -> Result<()> {
        if reviewers.is_empty() {
            return Ok(());
        }
        let url = format!(
            "{}/repos/{repo}/pulls/{pr_number}/requested_reviewers",
            self.api_url
        );
        let body = serde_json::to_string(&ReviewRequestsPayload { reviewers })?;
        let reply = self.request_with_retry("POST", &url, Some(&body))?;
        if reply.status >= 400 {
            bail!(
                "failed to request reviewers ({}): {}",
                reply.status,
                reply.body
            );
        }
        Ok(())
    }

    fn get_current_user_login(&self) -> Option<String> {
        let url = format!("{}/user", self.api_url);
        let reply = self.request_with_retry("GET", &url, None).ok()?;
        if reply.status >= 400 {
            return None;
        }
        serde_json::from_str::<GhUser>(&reply.body)
            .ok()
            .map(|u| u.login)
    }

    fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let url = format!("{}{}", self.api_url, path);
        let reply = self.request_with_retry("GET", &url, None)?;
        if reply.status >= 400 {
            bail!(
                "GitHub GET {path} failed ({}): {}",
                reply.status,
                reply.body
            );
        }
        serde_json::from_str(&reply.body)
            .with_context(|| format!("failed to parse JSON from {path}"))
    }

    fn get_paginated<T: DeserializeOwned>(&self, path: &str) -> Result<Vec<T>> {
        let mut items = Vec::new();
        let mut next_url = Some(self.with_per_page(&format!("{}{}", self.api_url, path)));

        while let Some(url) = next_url {
            let reply = self.request_with_retry("GET", &url, None)?;
            if reply.status >= 400 {
                bail!(
                    "GitHub GET {path} failed ({}): {}",
                    reply.status,
                    reply.body
                );
            }
            let page: Vec<T> = serde_json::from_str(&reply.body)
                .with_context(|| format!("failed to parse JSON array from {path}"))?;
            next_url = parse_next_link(reply.link.as_deref());
            items.extend(page);
        }
        Ok(items)
    }

    fn with_per_page(&self, url: &str) -> String {
        if url.contains("per_page=") {
            url.to_string()
        } else if url.contains('?') {
            format!("{url}&per_page=100")
        } else {
            format!("{url}?per_page=100")
        }
    }

    fn request_with_retry(
        &self,
        method: &str,
        url: &str,
        json_body: Option<&str>,
    ) -> Result<HttpReply> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let result = self.send_once(method, url, json_body);
            match result {
                Ok(reply) if should_retry(&reply) && attempt <= MAX_RETRIES => {
                    let wait = retry_delay(attempt, reply.retry_after);
                    thread::sleep(wait);
                }
                Ok(reply) => return Ok(reply),
                Err(err) if attempt <= MAX_RETRIES => {
                    let _ = err;
                    thread::sleep(retry_delay(attempt, None));
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn send_once(&self, method: &str, url: &str, json_body: Option<&str>) -> Result<HttpReply> {
        let add_common = |req: ureq::RequestBuilder<ureq::typestate::WithoutBody>| {
            let mut r = req
                .header("Accept", "application/vnd.github+json")
                .header("User-Agent", "codeowned")
                .header("X-GitHub-Api-Version", "2022-11-28");
            if !self.token.is_empty() {
                r = r.header("Authorization", &format!("Bearer {}", self.token));
            }
            r
        };

        let mut resp = match method {
            "GET" => add_common(self.agent.get(url)).call()?,
            "POST" => {
                let r = self
                    .agent
                    .post(url)
                    .header("Accept", "application/vnd.github+json")
                    .header("User-Agent", "codeowned")
                    .header("X-GitHub-Api-Version", "2022-11-28")
                    .header("Content-Type", "application/json");
                let r = if !self.token.is_empty() {
                    r.header("Authorization", &format!("Bearer {}", self.token))
                } else {
                    r
                };
                r.send(json_body.unwrap_or("{}"))?
            }
            "PATCH" => {
                let r = self
                    .agent
                    .patch(url)
                    .header("Accept", "application/vnd.github+json")
                    .header("User-Agent", "codeowned")
                    .header("X-GitHub-Api-Version", "2022-11-28")
                    .header("Content-Type", "application/json");
                let r = if !self.token.is_empty() {
                    r.header("Authorization", &format!("Bearer {}", self.token))
                } else {
                    r
                };
                r.send(json_body.unwrap_or("{}"))?
            }
            other => bail!("unsupported HTTP method {other}"),
        };

        let status = resp.status().as_u16();
        let link = resp
            .headers()
            .get("link")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        let ratelimit_remaining = resp
            .headers()
            .get("x-ratelimit-remaining")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body = resp.body_mut().read_to_string()?;
        Ok(HttpReply {
            status,
            link,
            retry_after,
            ratelimit_remaining,
            body,
        })
    }
}

fn should_retry(reply: &HttpReply) -> bool {
    if reply.status >= 500 || reply.status == 429 {
        return true;
    }
    if reply.status == 403 {
        let lower = reply.body.to_ascii_lowercase();
        if reply.retry_after.is_some()
            || reply.ratelimit_remaining.as_deref() == Some("0")
            || lower.contains("secondary rate limit")
        {
            return true;
        }
    }
    false
}

fn retry_delay(attempt: usize, retry_after: Option<u64>) -> Duration {
    if let Some(secs) = retry_after {
        return Duration::from_secs(secs.min(5));
    }
    Duration::from_millis(250 * (1u64 << (attempt - 1)))
}

fn parse_next_link(header: Option<&str>) -> Option<String> {
    let header = header?;
    for part in header.split(',') {
        let mut segments = part.split(';');
        let url_part = segments.next()?.trim();
        let is_next = segments.any(|s| s.trim() == r#"rel="next""#);
        if is_next {
            if let Some(url) = url_part.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
                return Some(url.to_string());
            }
        }
    }
    None
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}
