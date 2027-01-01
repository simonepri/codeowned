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

fn deserialize_lowercase<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    String::deserialize(d).map(|s| s.to_ascii_lowercase())
}

fn default_open_state() -> String {
    "open".into()
}

/// Blocking GitHub REST API client with retry and `Link` origin checks.
#[derive(Clone)]
pub struct GitHubClient {
    api_url: String,
    token: String,
    agent: Agent,
}

/// Minimal GitHub pull request payload returned by REST endpoints.
#[derive(Debug, Clone, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    #[serde(default = "default_open_state")]
    pub state: String,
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

/// GitHub user account with lowercased login.
#[derive(Debug, Clone, Deserialize)]
pub struct GhUser {
    #[serde(deserialize_with = "deserialize_lowercase")]
    pub login: String,
}

/// GitHub team reference with lowercased slug.
#[derive(Debug, Clone, Deserialize)]
pub struct GhTeam {
    #[serde(deserialize_with = "deserialize_lowercase")]
    pub slug: String,
}

/// Branch ref and head/base commit metadata on a [`PullRequest`].
#[derive(Debug, Clone, Deserialize)]
pub struct GitRef {
    #[serde(rename = "ref")]
    pub ref_name: String,
    pub sha: String,
    pub repo: Option<Value>,
}

impl PullRequest {
    pub fn targets_default_branch(&self) -> Result<bool> {
        let default_branch = self
            .base
            .repo
            .as_ref()
            .and_then(|repo| repo["default_branch"].as_str())
            .context("pull request has no default branch")?;
        Ok(self.base.ref_name == default_branch)
    }
}

/// GitHub pull request review entry.
#[derive(Debug, Deserialize)]
pub struct GhReview {
    pub user: Option<GhUser>,
    pub state: String,
    pub commit_id: Option<String>,
    pub submitted_at: Option<String>,
}

/// The moment a PR got a new base branch. Times are in UTC and compare as text.
#[derive(Debug)]
pub struct BaseChange {
    pub at: String,
    pub previous: String,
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
            .filter(|url| !url.trim().is_empty())
            .unwrap_or_else(|| "https://api.github.com".into());
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .build();
        Self {
            api_url: base.trim_end_matches('/').into(),
            token,
            agent: Agent::new_with_config(config),
        }
    }

    pub fn get_pr(&self, repo: &str, pr_number: u64) -> Result<PullRequest> {
        self.get(&format!("/repos/{repo}/pulls/{pr_number}"))
    }

    /// Lists open PRs whose head matches `owner:branch` and `sha`.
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
        prs.retain(|pr| pr.state == "open" && pr.head.sha == sha);
        Ok(prs)
    }

    /// Lists open PRs associated with commit `sha` via `/commits/{sha}/pulls`.
    /// Returns an empty list if GitHub returns 404 or 422 (e.g. fork commits).
    pub fn list_commit_prs(&self, repo: &str, sha: &str) -> Result<Vec<PullRequest>> {
        let path = format!("/repos/{repo}/commits/{sha}/pulls?per_page=100");
        let mut prs = Vec::new();
        let mut next = Some(path);
        while let Some(target) = next {
            let (status, link, body) = self.http("GET", &target, None)?;
            if matches!(status, 404 | 422) {
                return Ok(Vec::new());
            }
            check_status(status, &body, &target)?;
            prs.extend(serde_json::from_str::<Vec<PullRequest>>(&body)?);
            next = link;
        }
        prs.retain(|pr| pr.state == "open" && pr.head.sha == sha);
        Ok(prs)
    }

    /// Reads a file from the default branch, or returns `None` if it doesn't exist.
    pub fn read_default_branch_file(&self, repo: &str, path: &str) -> Result<Option<String>> {
        let (status, _, body) =
            self.http("GET", &format!("/repos/{repo}/contents/{path}"), None)?;
        if status == 404 {
            return Ok(None);
        }
        check_status(status, &body, path)?;
        Ok(Some(body))
    }

    pub fn get_branch(&self, repo: &str, branch: &str) -> Result<(bool, String)> {
        let payload: Value = self.get(&format!("/repos/{repo}/branches/{}", pct_encode(branch)))?;
        let sha = payload["commit"]["sha"]
            .as_str()
            .context("branch missing commit.sha")?
            .into();
        Ok((payload["protected"].as_bool().unwrap_or(false), sha))
    }

    /// Requests the merge base between `base` and `head` without downloading file diffs.
    pub fn compare_merge_base(&self, repo: &str, base: &str, head: &str) -> Result<Option<String>> {
        let path = format!("/repos/{repo}/compare/{base}...{head}?per_page=1&page=2");
        let (status, _, body) = self.http("GET", &path, None)?;
        if status == 404 {
            return Ok(None);
        }
        check_status(status, &body, "compare")?;
        let payload: Value = serde_json::from_str(&body)?;
        Ok(payload["merge_base_commit"]["sha"]
            .as_str()
            .map(str::to_string))
    }

    pub fn list_reviews(&self, repo: &str, pr_number: u64) -> Result<Vec<GhReview>> {
        self.get_all(&format!("/repos/{repo}/pulls/{pr_number}/reviews"))
    }

    /// Lists when the PR got a new base branch, oldest first.
    pub fn list_base_changes(&self, repo: &str, pr_number: u64) -> Result<Vec<BaseChange>> {
        let (owner, name) = repo.split_once('/').context("invalid repository name")?;
        let payload = json!({
            "query": include_str!("base_changes.graphql"),
            "variables": { "owner": owner, "name": name, "number": pr_number },
        });
        let (status, _, body) = self.http("POST", "/graphql", Some(&payload.to_string()))?;
        check_status(status, &body, "base branch changes")?;
        let response: Value = serde_json::from_str(&body)?;
        let timeline = &response["data"]["repository"]["pullRequest"]["timelineItems"];
        let events = timeline["nodes"]
            .as_array()
            .with_context(|| format!("could not read base branch changes: {body}"))?;
        if timeline["pageInfo"]["hasPreviousPage"] != false {
            bail!("the pull request changed its base branch too many times");
        }
        let changes = events.iter().map(|event| {
            let text = |key: &str| event[key].as_str().map(str::to_string);
            Some(BaseChange {
                at: text("at")?,
                previous: text("previousRefName").or_else(|| text("oldBase"))?,
            })
        });
        changes
            .collect::<Option<_>>()
            .with_context(|| format!("unexpected base branch change: {body}"))
    }

    /// Returns the commit `branch` pointed to just before `time`, even if it was deleted since.
    pub fn branch_commit_before(
        &self,
        repo: &str,
        branch: &str,
        time: &str,
    ) -> Result<Option<String>> {
        let full_ref = pct_encode(&format!("refs/heads/{branch}"));
        let mut next = Some(format!(
            "/repos/{repo}/activity?ref={full_ref}&per_page=100"
        ));
        while let Some(url) = next {
            let (status, link, body) = self.http("GET", &url, None)?;
            check_status(status, &body, "activity")?;
            // Newest first.
            for event in serde_json::from_str::<Vec<Value>>(&body)? {
                if event["timestamp"].as_str().is_some_and(|at| at < time) {
                    return Ok(event["after"].as_str().map(str::to_string));
                }
            }
            next = link;
        }
        Ok(None)
    }

    pub fn list_write_collaborators(&self, repo: &str) -> Result<HashSet<String>> {
        let users: Vec<GhUser> =
            self.get_all(&format!("/repos/{repo}/collaborators?permission=push"))?;
        Ok(users.into_iter().map(|user| user.login).collect())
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
        Ok(users.into_iter().map(|user| user.login).collect())
    }

    /// Reads push activity newest-first until `branch_creation`, retrying ~5 s on API lag.
    pub fn verify_branch_pushers(
        &self,
        head_repo: &str,
        branch: &str,
        head_sha: &str,
        pr_author: &str,
        config: &Config,
    ) -> Result<(bool, Option<String>)> {
        let delays_ms = [500u64, 1000, 1000, 1000, 1500];
        let full_ref = format!("refs/heads/{branch}");
        let start = format!(
            "/repos/{head_repo}/activity?ref={}&per_page=100",
            pct_encode(&full_ref)
        );
        for (attempt, delay) in delays_ms.iter().enumerate() {
            match self.fetch_activity_until_creation(&start)? {
                Err(reason) => return Ok((false, Some(reason))),
                Ok(events) => {
                    let head_matches =
                        events.first().and_then(|event| event["after"].as_str()) == Some(head_sha);
                    if head_matches || attempt + 1 == delays_ms.len() {
                        return Ok(check_push_events(&events, head_sha, pr_author, config));
                    }
                    thread::sleep(Duration::from_millis(*delay));
                }
            }
        }
        unreachable!()
    }

    fn fetch_activity_until_creation(
        &self,
        start_path: &str,
    ) -> Result<std::result::Result<Vec<Value>, String>> {
        let mut events = Vec::new();
        let mut next_url = Some(start_path.to_string());
        while let Some(url) = next_url {
            let (status, link, body) = self.http("GET", &url, None)?;
            if matches!(status, 403 | 404 | 422) {
                return Ok(Err(format!(
                    "could not read branch push activity (HTTP {status}: {body})"
                )));
            }
            check_status(status, &body, "activity")?;
            let page: Vec<Value> = serde_json::from_str(&body)?;
            let saw_creation = page
                .iter()
                .any(|event| event["activity_type"] == "branch_creation");
            next_url = if saw_creation { None } else { link };
            events.extend(page);
        }
        Ok(Ok(events))
    }

    pub fn post_status(
        &self,
        repo: &str,
        sha: &str,
        state: &str,
        context: &str,
        description: &str,
    ) -> Result<()> {
        let payload = json!({ "state": state, "context": context, "description": description });
        let (status, _, response) = self.http(
            "POST",
            &format!("/repos/{repo}/statuses/{sha}"),
            Some(&payload.to_string()),
        )?;
        check_status(status, &response, "post status")
    }

    pub fn upsert_comment(
        &self,
        repo: &str,
        pr_number: u64,
        marker: &str,
        body: &str,
    ) -> Result<()> {
        let token_login = self.get::<GhUser>("/user").ok().map(|user| user.login);
        let comments: Vec<Value> =
            self.get_all(&format!("/repos/{repo}/issues/{pr_number}/comments"))?;
        let payload = json!({ "body": body }).to_string();
        for comment in comments.iter().rev() {
            if !comment["body"]
                .as_str()
                .is_some_and(|text| text.contains(marker))
            {
                continue;
            }
            let is_ours = match &token_login {
                Some(login) => comment["user"]["login"]
                    .as_str()
                    .is_some_and(|author| author.eq_ignore_ascii_case(login)),
                None => !comment["performed_via_github_app"].is_null(),
            };
            if is_ours {
                if let Some(comment_id) = comment["id"].as_u64() {
                    let path = format!("/repos/{repo}/issues/comments/{comment_id}");
                    let (status, _, response) = self.http("PATCH", &path, Some(&payload))?;
                    if status < 400 {
                        return Ok(());
                    }
                    if !matches!(status, 403 | 404) {
                        bail!("update PR comment ({status}): {response}");
                    }
                }
            }
        }
        let path = format!("/repos/{repo}/issues/{pr_number}/comments");
        let (status, _, response) = self.http("POST", &path, Some(&payload))?;
        check_status(status, &response, "create comment")
    }

    pub fn request_reviewers(
        &self,
        repo: &str,
        pr_number: u64,
        users: &[String],
        teams: &[String],
    ) -> Result<()> {
        if users.is_empty() && teams.is_empty() {
            return Ok(());
        }
        let path = format!("/repos/{repo}/pulls/{pr_number}/requested_reviewers");
        let body = json!({ "reviewers": users, "team_reviewers": teams }).to_string();
        let (status, _, response) = self.http("POST", &path, Some(&body))?;
        check_status(status, &response, "request reviewers")
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let (status, _, body) = self.http("GET", path, None)?;
        check_status(status, &body, path)?;
        Ok(serde_json::from_str(&body)?)
    }

    fn get_all<T: DeserializeOwned>(&self, path: &str) -> Result<Vec<T>> {
        let separator = if path.contains('?') { '&' } else { '?' };
        let mut next = Some(format!("{path}{separator}per_page=100"));
        let mut items = Vec::new();
        while let Some(url) = next {
            let (status, link, body) = self.http("GET", &url, None)?;
            check_status(status, &body, path)?;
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
        let url = if target == "/graphql" {
            // GitHub Enterprise Server serves REST under /api/v3 and GraphQL under /api/graphql.
            format!("{}{target}", self.api_url.trim_end_matches("/v3"))
        } else if target.starts_with('/') {
            format!("{}{target}", self.api_url)
        } else {
            self.validate_link_url(target)?;
            target.to_string()
        };
        for attempt in 1..=4 {
            match self.send_once(method, &url, body)? {
                Ok(mut response) => {
                    let status = response.status().as_u16();
                    let next_link = parse_validated_link(
                        &self.api_url,
                        header_str(&response, "link").as_deref(),
                    )?;
                    let retry_after =
                        header_str(&response, "retry-after").and_then(|v| v.parse::<u64>().ok());
                    let rate_zero =
                        header_str(&response, "x-ratelimit-remaining").as_deref() == Some("0");
                    let text = response.body_mut().read_to_string()?;
                    let secondary = text.to_ascii_lowercase().contains("secondary rate limit");
                    let should_retry = status >= 500
                        || status == 429
                        || (status == 403 && (retry_after.is_some() || rate_zero || secondary));
                    if should_retry && attempt <= 3 {
                        let wait = retry_after
                            .map(|secs| Duration::from_secs(secs.min(5)))
                            .unwrap_or_else(|| Duration::from_millis(250 << (attempt - 1)));
                        thread::sleep(wait);
                        continue;
                    }
                    return Ok((status, next_link, text));
                }
                Err(_) if attempt <= 3 => {
                    thread::sleep(Duration::from_millis(250 << (attempt - 1)))
                }
                Err(err) => return Err(err.into()),
            }
        }
        unreachable!()
    }

    fn validate_link_url(&self, url: &str) -> Result<()> {
        let same_origin = url == self.api_url
            || url.starts_with(&format!("{}/", self.api_url))
            || url.starts_with(&format!("{}?", self.api_url));
        if !same_origin {
            bail!("refusing to follow Link URL outside API base: {url}");
        }
        Ok(())
    }

    fn send_once(
        &self,
        method: &str,
        url: &str,
        body: Option<&str>,
    ) -> Result<std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>> {
        let mut builder = ureq::http::Request::builder()
            .method(method)
            .uri(url)
            // JSON everywhere, except that file contents come as plain text.
            .header("Accept", "application/vnd.github.raw+json")
            .header("User-Agent", "codeowned")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if !self.token.is_empty() {
            builder = builder.header("Authorization", format!("Bearer {}", self.token));
        }
        Ok(if let Some(payload) = body {
            self.agent.run(
                builder
                    .header("Content-Type", "application/json")
                    .body(payload)?,
            )
        } else {
            self.agent.run(builder.body(())?)
        })
    }
}

fn check_push_events(
    events: &[Value],
    head_sha: &str,
    pr_author: &str,
    config: &Config,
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
    for event in events {
        let Some(actor) = event["actor"]["login"]
            .as_str()
            .map(str::to_ascii_lowercase)
        else {
            return (
                false,
                Some("a push to the PR branch has an unknown actor".into()),
            );
        };
        if actor != pr_author && !config.is_trusted_pusher(&actor) {
            return (
                false,
                Some(format!("another user ({actor}) pushed to the PR branch")),
            );
        }
        if event["activity_type"].as_str() == Some("branch_creation") {
            return (true, None);
        }
    }
    (
        false,
        Some("branch push activity did not reach branch creation".into()),
    )
}

fn header_str(response: &ureq::http::Response<ureq::Body>, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn check_status(status: u16, body: &str, what: &str) -> Result<()> {
    if status >= 400 {
        bail!("GitHub API {what} failed ({status}): {body}");
    }
    Ok(())
}

fn parse_validated_link(api_url: &str, header: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = header else {
        return Ok(None);
    };
    for part in raw.split(',') {
        let mut segments = part.split(';');
        let Some(url_token) = segments.next().map(str::trim) else {
            continue;
        };
        if segments.any(|seg| seg.trim() == r#"rel="next""#) {
            if let Some(url) = url_token
                .strip_prefix('<')
                .and_then(|s| s.strip_suffix('>'))
            {
                let allowed = url == api_url
                    || url.starts_with(&format!("{api_url}/"))
                    || url.starts_with(&format!("{api_url}?"));
                if !allowed {
                    bail!("refusing to follow Link URL outside API base: {url}");
                }
                return Ok(Some(url.to_string()));
            }
        }
    }
    Ok(None)
}

fn pct_encode(input: &str) -> String {
    let mut encoded = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}
